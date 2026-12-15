//! 多端同步与 turn 的接缝（`docs/multi-device-sync.md` §7.3、§7.5、§7.8）。
//!
//! runtime 不依赖同步引擎，两边只在这里碰面：
//! - 引擎经 [`crate::SessionLifecycle`] 占住一个会话做合入（合入登记）；撞上合入的新消息
//!   稍后重投，不回「请稍后重试」；
//! - runtime 经宿主装进来的 [`SyncControl`] 执行 `/sync`、带范围的 `/clear`，并在 turn
//!   结束时告诉引擎「可以发布了」。
//!
//! 没装 [`SyncControl`]、也没有人调合入登记时，这里的代码一行都不会改变既有行为。

use std::sync::MutexGuard;
use std::time::{Duration, Instant};

use super::*;

/// 启动不了 turn 的消息（撞上合入，或者静默门被生命周期操作拿着）多久重投一次、每条最多
/// 等多久。合入是毫秒级的，拿着静默门的操作（同步装技能、分叉、技能整理）多半也很短：
/// 等过上限才回复忙。
const MERGE_RETRY_STEP: Duration = Duration::from_millis(50);
const MERGE_RETRY_MAX: Duration = Duration::from_secs(2);
/// cron 轮次的重投上限（无论被合入、静默门还是批量清理登记拦住）：一次性任务在
/// 投递给路由前已被调度器移除，丢弃就没有下次了；而批量清理登记的单条持有可能
/// 超过用户消息的两秒上限（如已封段大型会话的回收站导出）。仍超时才按忙拒绝。
const CRON_RETRY_MAX: Duration = Duration::from_secs(30);
/// 过限消息拒绝回执的在途键数全局上限：每个有过限用户消息的会话至多一个等待任务
/// （等空闲→发一条会话级回执）。正常一次批量清理只涉及本机全部会话，远达不到；
/// 通往病理路径（出站长期停滞 + 大量会话同时过限）时按上限放弃，被拒提交的忙碌
/// 态可由用户按停止恢复。
const REJECT_INFLIGHT_MAX: usize = 64;

/// 行域删除进度三元组：(channel, chat_id, 被删行主键)。
pub type DeleteProgressKey = (String, String, Option<i64>);
/// 行域删除进度的结果（[`SyncControl::delete_published_sessions_keys`]）：
/// 成功回传全部已删键；错误携带【已提交删除的部分进度】+ 文案。
pub type DeleteProgressResult = Result<Vec<DeleteProgressKey>, (Vec<DeleteProgressKey>, String)>;
/// mark 的原子返回值：(登记前行值, 登记前未绑定门, 新操作版本)。
pub type MarkSnapshot = (Option<Option<i64>>, bool, u64);

/// 超限兜底提示（intermediate）的在途标志：全局至多一个等待/发送中的提示任务，
/// 防止出站长期满载时每个超限批次都堆一个发送任务。提示是尽力而为的——真正的
/// 忙碌恢复出路是用户按「停止」。
/// 一个会话最多停这么多条等着重投的消息（与插队队列的容量一致），再多就丢弃并告警。
const PARKED_MAX: usize = 32;
/// `/clear confirm local` 最多等同步引擎这么久去退出同步空间。等的时候路由任务拿着静默门：
/// 别的会话的消息都排着，所以不能没有上限。
const LEAVE_WAIT: Duration = Duration::from_secs(5);

/// 取两条提交标识中「提交代序」较大的那条（client_ref 形如 `<chat_id>#<发送序号>`，
/// 序号是桌面 sendTo 的每会话单调递增计数；解析失败按无序号处理、另一条优先）。
fn newest_client_ref(a: Option<String>, b: Option<String>) -> Option<String> {
    let seq = |r: &Option<String>| -> u64 {
        r.as_deref()
            .and_then(|text| text.rsplit('#').next())
            .and_then(|tail| tail.parse::<u64>().ok())
            .unwrap_or(0)
    };
    if seq(&b) > seq(&a) {
        b
    } else {
        a
    }
}

/// 一个会话的待结算过限消息状态（[`TurnManager::reject_inflight`] 的值）：
/// `count` = 尚未随回执发出的用户消息条数；`latest_ref` = 其中最新一条的提交
/// 关联标识（拒绝回执带上它，桌面端据此结算到当前提交）。
/// `/clear` 同步侧准备失败的结算信息（r43 P1-1）：错误文案 + 已在同步空间
/// 物理提交删除的键集合 + 任务异常时的进度未知标记。
///
/// - `deleted_keys` 非空：这些键的删除【已提交】（同步出去了、无回退），行域
///   登记必须保留；其余键按登记前快照恢复。
/// - `progress_unknown`：任务异常（panic / join 失败）时无法确证删行进度，
///   调用方保守保留全部登记（防重建优先）。
pub(super) struct ClearPrepareError {
    pub message: String,
    /// 已物理删除的进度：(键, 被删行主键)——行主键供 /clear 的补登记写
    /// `Some(被删行)`（绑定其它行不受拦，r51 P1-1）。
    pub deleted_keys: Vec<(String, String, Option<i64>)>,
    pub progress_unknown: bool,
}

/// 一个会话的待结算过限消息状态（[`TurnManager::reject_inflight`] 的值）：
/// `count` = 尚未随回执发出的用户消息条数；`latest_ref` = 其中最新一条的提交
/// 关联标识（拒绝回执带上它，桌面端据此结算到当前提交）。
#[derive(Default)]
pub(super) struct PendingReject {
    count: usize,
    latest_ref: Option<String>,
}

/// 超限兜底提示的在途标志（每会话一个；见 `REJECT_INFLIGHT_MAX` 分支的使用处）。
/// Drop 释放：发送任务 panic / 被取消也不会把会话的提示名额卡住。
struct HintInFlight {
    manager: Arc<TurnManager>,
    chat: (String, String),
}

impl Drop for HintInFlight {
    fn drop(&mut self) {
        self.manager
            .overflow_hints
            .lock()
            .expect("overflow_hints 锁未被毒化")
            .remove(&self.chat);
    }
}

/// 合入登记，以及等着重投的消息。
///
/// 加锁顺序：先 `active` 后本结构，反过来的路径不存在。「确认没有活动 turn → 登记合入」
/// 与「确认没有合入登记 → 登记 turn」各自在同一次 `active` 持锁里完成，所以两边不可能
/// 同时通过检查。只碰本结构的操作（注销、排队、重投）不需要 `active` 锁。
#[derive(Default)]
pub(super) struct MergeState {
    /// 正在被合入的会话 `(channel, chat_id)`。批量清理守卫（[`TurnManager::begin_cleanup`]）
    /// 也登记在这里——同一套「挡住会改历史的 turn」语义。
    held: HashSet<(String, String)>,
    /// 有批量清理登记的会话：登记期间连不碰历史的 cron 轮次也不放行（会话可能马上
    /// 要被归档/删除，任何轮次都别再启动）。与 `held` 同锁序、同守卫生命周期。
    /// 【计数】语义：`/clear` 的占位守卫（`register_clear_cleanup`）与桌面批清
    /// 的 `CleanupGuard` 可同键嵌套——计数保证先注销的一方不会带走另一方
    /// 的占位，键在最后一个占位注销时才移除。
    cleanups: HashMap<(String, String), usize>,
    /// 占位释放后待重试的开门申请（r55 P1-2）：revive 被清理占位拦下时
    /// 登记（无论有无行身份）——守卫把该键的最后一个占位注销时自动重试：
    /// 该键仍有存活行 → 开门（新身份语义）；行不在 → 作废；读失败 / 再次
    /// 撞占位 / 期间登记状态推进 → 保留条目等下一次占位释放（r57 P1-3：
    /// 取出不再即删，瞬时错误不丢申请）。
    deferred_revives: HashSet<(String, String)>,
    /// 占位释放后无条件开门的延迟申请（出厂重置删掉私聊行后正需要这种：不要求
    /// 该键仍有存活行，只把被删除关上的未绑定首发门重新打开）。占位释放时自动消费；
    /// 新删除登记会作废它（避免旧申请把新删除的门重新打开）。
    deferred_free_revives: HashSet<(String, String)>,
    /// 每键未绑定门的「代」（r57 P1-4）：门从关变开时递增。Parked 记录入队
    /// 时的代；重投比对不符的无绑定条目是【旧一代】输入，按源拒绝，不跨代
    /// 投递（布尔快照会漏「门开时入队 → 门关再开」的条目）。
    gate_generations: HashMap<(String, String), u64>,
    /// 每键清理占位的「轮次」（r60 P1-2）：占位计数从无到有记一轮——
    /// 归档守卫等不推进登记版本的占位也会开新轮；延迟开门申请的消费
    /// 复核据此识别「旧结论」不得消费新轮收到的申请。
    cleanup_cycles: HashMap<(String, String), u64>,
    /// 启动不了 turn 的消息（撞上合入的、撞上静默门的），按到达顺序。有条目 = 有一个重投
    /// 任务在替这个会话等。
    parked: HashMap<(String, String), VecDeque<Parked>>,
    /// 已确认删除的【行】登记：键 = (channel, chat_id)，值 = 被删行的主键（删除
    /// 时读不到行则为 None——绑定任何行的消息都无法证明不是旧行，按拦处理）。
    /// 只治理【带行绑定】的消息；删除事务落地后由
    /// [`TurnManager::forget_session_deleted`] 登记（含批量级联换代分支——旧行
    /// 身份照样入账，不影响新记录）。
    deleted_rows: HashMap<(String, String), Option<i64>>,
    /// 未绑定消息的首发门：删除（全路径）时关闭——未绑定的首发会重建已删
    /// 会话；同键新身份入口（[`TurnManager::revive_session`]）与「未知被删行」
    /// 的普通合入清除它（合入意味着该键有活行）。
    unbound_blocked: HashSet<(String, String)>,
    /// 行域登记的操作版本：登记 / revive 各递增一次——失败回滚（快照恢复）
    /// 只在版本一致时生效，并行 revive 的开门不会被旧快照覆盖回去。
    deleted_mark_ops: HashMap<(String, String), u64>,
}

/// 一条等着重投的消息。
struct Parked {
    msg: BusMessage,
    /// 它是什么时候停下来的：每条消息各算各的等待上限。
    since: Instant,
    /// 入队时的未绑定门「代」（r57 P1-4）：门从关变开时递增——重投比对不符
    /// 的条目是【旧一代】输入（含「门开时入队 → 门关再开」的盲区），按源拒绝，
    /// 不交给换代行。绑定条目不受影响（行身份凭据由实际行核读判定）。
    gate_generation: u64,
}

impl Parked {
    fn new(msg: BusMessage, gate_generation: u64) -> Parked {
        Parked {
            msg,
            since: Instant::now(),
            gate_generation,
        }
    }
}

/// 合入登记的守卫：Drop 时注销登记并释放静默门槽位。
pub struct MergeGuard {
    manager: Arc<TurnManager>,
    chat: (String, String),
}

impl Drop for MergeGuard {
    fn drop(&mut self) {
        self.manager.merges().held.remove(&self.chat);
        self.manager.gate.end_turn();
    }
}

/// 批量清理登记的守卫：Drop 时注销登记（含合入集合里自己占的位）并释放静默门槽位。
pub struct CleanupGuard {
    manager: Arc<TurnManager>,
    chat: (String, String),
}

/// `/clear`（持全局静默门）期间对已登记键的清理占位守卫：Drop 只注销
/// `cleanups`，不占门、不动 `held`（区别于 [`CleanupGuard`]——后者由
/// `begin_cleanup` 占门+登记，用于桌面批量清理逐条管线）。作用：清空进行
/// 中的键，`revive` 不得开门（r45 P1-2）。
pub struct ClearCleanupGuard {
    manager: Arc<TurnManager>,
    chat: (String, String),
}

impl Drop for ClearCleanupGuard {
    fn drop(&mut self) {
        let (freed, chat) = {
            let mut merges = self.manager.merges();
            let mut freed = false;
            if let Some(count) = merges.cleanups.get_mut(&self.chat) {
                *count -= 1;
                if *count == 0 {
                    merges.cleanups.remove(&self.chat);
                    freed = true;
                }
            }
            (freed, self.chat.clone())
        };
        // 最后一个占位注销：处理该键的延迟开门申请（r55 P1-2）。
        if freed {
            self.manager.process_deferred_revive(&chat);
            self.manager.process_deferred_free_revive(&chat);
        }
    }
}

/// mark 的登记突变（调用方持有 merges 锁；r47 P1-1/P1-3 的原子合成用）。
fn mark_in_state(
    merges: &mut MergeState,
    chat: &(String, String),
    deleted_row: Option<i64>,
    block_unbound: bool,
) -> (Option<Option<i64>>, bool, u64) {
    let prior = (
        merges.deleted_rows.get(chat).copied(),
        merges.unbound_blocked.contains(chat),
        merges.deleted_mark_ops.get(chat).copied().unwrap_or(0),
    );
    merges.deleted_rows.insert(chat.clone(), deleted_row);
    if block_unbound {
        merges.unbound_blocked.insert(chat.clone());
    }
    // 【未知行】删除（拦一切）作废该键待重试的开门申请；已知行删除保留——
    // 同键可能有别的存活行（r57 P1-1：补登记 / 二次枚举的 mark 不得清掉
    // 换代行的有效申请），重试按「行是否仍存在」判定。
    if deleted_row.is_none() {
        merges.deferred_revives.remove(chat);
    }
    // 新的删除/换代登记作废「无条件重新开门」的旧申请：旧申请不能把新删除关上的
    // 未绑定门重新打开。
    merges.deferred_free_revives.remove(chat);
    let op = merges
        .deleted_mark_ops
        .entry(chat.clone())
        .and_modify(|v| *v += 1)
        .or_insert(1);
    (prior.0, prior.1, *op)
}

/// 占位计数递增；从无到有记一轮（r60 P1-2）：延迟开门申请的消费复核
/// 用「轮次未变」识别旧结论——归档守卫等不推进登记版本的占位也占轮。
fn bump_cleanup_cycle_if_new(merges: &mut MergeState, chat: &(String, String)) {
    let count = merges.cleanups.entry(chat.clone()).or_insert(0);
    *count += 1;
    if *count == 1 {
        *merges.cleanup_cycles.entry(chat.clone()).or_insert(0) += 1;
    }
}

/// revive 的登记突变（调用方必须已确认无清理占位并持 merges 锁）。
fn revive_mutations(merges: &mut MergeState, chat: &(String, String)) {
    if merges.unbound_blocked.remove(chat) {
        // 门从关变开：递增该键的门代（r57 P1-4）——队列里记录旧代的
        // 无绑定条目由重投任务按源拒绝，不跨代投递。
        *merges.gate_generations.entry(chat.clone()).or_insert(0) += 1;
    }
    if let Some(dead) = merges.deleted_rows.get(chat) {
        if dead.is_none() {
            // 未知被删行（远端删除）的登记无法与任何绑定行区分：合入证明
            // 该键有活行，登记随之清除。
            merges.deleted_rows.remove(chat);
        }
    }
    // revive 也是一次登记状态操作：递增版本，让 /clear 失败回滚的旧快照
    // 不覆盖本次开门。
    merges
        .deleted_mark_ops
        .entry(chat.clone())
        .and_modify(|v| *v += 1)
        .or_insert(1);
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        {
            let mut freed = false;
            {
                let mut merges = self.manager.merges();
                if let Some(count) = merges.cleanups.get_mut(&self.chat) {
                    *count -= 1;
                    if *count == 0 {
                        merges.cleanups.remove(&self.chat);
                        freed = true;
                    }
                }
                merges.held.remove(&self.chat);
            }
            // 最后一个占位注销：处理该键的延迟开门申请（r55 P1-2）。
            if freed {
                self.manager.process_deferred_revive(&self.chat);
                self.manager.process_deferred_free_revive(&self.chat);
            }
        }
        self.manager.gate.end_turn();
    }
}

/// 多端同步的控制入口。宿主把同步引擎包成它，用
/// [`crate::AgentLoop::set_sync_control`] 装进来；实现里的阻塞方法由 runtime 放到阻塞线程
/// 上调用。
#[async_trait::async_trait]
pub trait SyncControl: Send + Sync {
    /// 这台设备（这个数据目录）是否在一个同步空间里：创建或加入过，还没有退出。同步此刻
    /// 关着、或者由用同一个数据目录的另一个进程在做，也算在——清空本机时同样要问范围。
    /// **阻塞**（可能要读一次磁盘上的配对状态）。
    fn in_space(&self) -> Result<bool, String>;

    /// `/sync status` 的正文。**阻塞**（读库）。
    fn status_text(&self) -> String;

    /// 立即同步一轮，做完才返回。
    async fn sync_now(&self) -> Result<(), String>;

    /// 暂停 / 恢复同步。
    async fn set_paused(&self, paused: bool) -> Result<(), String>;

    /// 一条待处理事项的详情（`/sync show <编号>`）；`item` 是状态里列出的编号。**阻塞**。
    fn pending_text(&self, item: &str) -> Result<String, String>;

    /// 处理一条待处理事项（`/sync accept|reject|retry|discard|dismiss <编号>`）：等本机确认
    /// 的人格 / 技能 / bot 改动、被隔离的会话、看过的提示。成功返回给用户的一句结果。
    async fn resolve_pending(&self, item: &str, action: &str) -> Result<String, String>;

    /// 退出同步空间（`/clear confirm local`）。其他设备上的数据不动。
    async fn leave_space(&self) -> Result<(), String>;

    /// `/clear confirm all` 的会话部分：把参与同步的会话逐个按「删除」处理——本机回收站
    /// 留一份，删除传到其他设备。返回登记删除的会话数。**阻塞**。调用方持静默门：期间
    /// 没有 turn 在跑，也不会有合入，实现不要再去占会话。
    fn delete_published_sessions(&self) -> Result<usize, String>;

    /// 同上，但回传实际物理删除的 (channel, chat_id) 键集合——/clear all 的
    /// 行域登记按实际提交结算。**阻塞**。错误携带【已提交删除的进度】
    /// （部分成功时已删键保留登记、未删键按快照恢复）。
    fn delete_published_sessions_keys(&self) -> DeleteProgressResult;

    /// `/clear confirm all` 的记忆部分前一步：把本机 `MEMORY.md` 现有的条目留一份副本，
    /// 并登记「正在清理」的意图，返回条目标识与这次登记的操作标识（提交时要带上它）。
    /// **没有任何可发布的副作用**，意图先耐久落库；删除的登记由调用方在本地清空成功后
    /// 经 [`SyncControl::commit_memory_clear`] 提交。**阻塞**。
    fn stash_memory_for_clear(&self) -> Result<(Vec<String>, String), String>;

    /// `/clear confirm all` 的记忆部分后一步：本地清空已成功，把清空登记成发给所有设备
    /// 的删除。`ids` / `op` 是 [`SyncControl::stash_memory_for_clear`] 返回的那些。
    /// 记忆范围关着时没有可发布的删除，只结束这次清理的意图。**阻塞**。
    fn commit_memory_clear(&self, ids: &[String], op: &str) -> Result<usize, String>;

    /// 本机数据变了，尽快发布：`turn_ended` 为真是一个 turn 刚结束（它写下的消息可以发了），
    /// 为假是别的改动（清空等）。不能阻塞。
    fn local_changed(&self, turn_ended: bool);
}

/// 这台设备在同步空间里时 `/clear confirm` 的范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClearScope {
    /// 只清本机，并退出同步空间。
    Local,
    /// 清本机，并把会话删除与记忆清空传到所有设备。
    All,
}

/// `/clear confirm <范围>` 的第三个词。
pub(super) fn clear_scope(content: &str) -> Option<ClearScope> {
    let word = content.split_whitespace().nth(2)?.to_ascii_lowercase();
    match word.as_str() {
        "local" => Some(ClearScope::Local),
        "all" => Some(ClearScope::All),
        _ => None,
    }
}

/// 这台设备在同步空间里时，确认 `/clear` 的两种写法。
pub(super) const CLEAR_SCOPE_HINT: &str = "这台设备在一个多端同步空间里，确认时要指明范围：\n\
     - /clear confirm local：只清空这台设备，并让它退出同步空间；其他设备上的会话与记忆不受影响\n\
     - /clear confirm all：清空这台设备，并把参与同步的会话与记忆（MEMORY.md）的删除同步出去。\
     各设备按自己的回收站保留设置保存副本。每日笔记（memory/daily/）只同步追加、不同步\
     删除：其他设备上的每日笔记不会被清掉，要清请到那台设备上再执行一次";

const SYNC_USAGE: &str =
    "用法：/sync [status|now|pause|resume|show <编号>|accept <编号>|reject <编号>]\n\
     - status：查看多端同步的状态与待处理事项（默认）\n\
     - now：立即同步一轮\n\
     - pause / resume：暂停 / 恢复同步\n\
     - show <编号>：查看一条待处理事项的详情\n\
     - accept / reject <编号>：接受 / 拒绝一项等本机确认的改动；retry、discard、dismiss 同理\
     （状态里写明了每一项能用的操作）\n\
     \n配对与存储设置不走命令：在设置面板的「多端同步」里操作，命令行版用启动参数 \
     rclaw --sync-join 加入同步空间。";

/// `/sync <操作> <编号>` 里处理待处理事项的操作。
const PENDING_ACTIONS: &[&str] = &["accept", "reject", "retry", "discard", "dismiss"];

/// 用户把配对码发进对话时的回复。
const PAIRING_CODE_NOTICE: &str =
    "⚠️ 这条消息里有多端同步的配对码，没有处理：没有保存到会话，也没有交给模型。\n\
     配对码等同于全部同步数据的钥匙，请不要发到对话里。要加入同步空间：在设置面板的「多端同步」\
     里粘贴或扫码；命令行版运行 rclaw --sync-join。\n\
     如果这条消息是经聊天软件（微信、QQ 等）发过来的，配对码已经经过了它们的服务器：建议在一台\
     已加入的设备上重置同步空间，换一个新的配对码。";

async fn status_text(sync: Arc<dyn SyncControl>) -> String {
    tokio::task::spawn_blocking(move || sync.status_text())
        .await
        .unwrap_or_else(|error| format!("读取同步状态失败：{error}"))
}

impl TurnManager {
    fn merges(&self) -> MutexGuard<'_, MergeState> {
        // 临界区里只有集合的增删，panic 留不下半截状态：中毒也照常用。
        self.merges
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    // ---- 合入登记（§7.3）----

    /// 同步引擎占住一个会话做合入，办法同 `/compact`：先占一个静默门槽位，再在 active 锁内
    /// 确认这个会话上没有会改历史的活动 turn，然后登记。登记期间 [`Self::spawn_turn`] 不在
    /// 这个会话上启动会改历史的 turn，撞上的消息稍后重投。守卫释放即注销。
    ///
    /// 返回 `None` 的情况：静默门被生命周期操作持有；会话上有会改历史的活动 turn（含
    /// `/compact`）；已经有一个合入登记；有消息正等着合入结束（让它们先走，合入下一轮再来）。
    /// 与 `/compact` 不同，登记不进 active map：`/cancel`、宿主的忙碌显示都看不到它。
    pub fn begin_merge(self: &Arc<Self>, channel: &str, chat_id: &str) -> Option<MergeGuard> {
        if !self.gate.try_begin_turn() {
            return None;
        }
        let chat = (channel.to_string(), chat_id.to_string());
        let registered = {
            let active = self.active.lock().expect("active map 锁未被毒化");
            let busy = active.iter().any(|(key, turn)| {
                key.channel == channel
                    && key.chat_id == chat_id
                    && turn.touches_history
                    && !turn.event_tx.is_closed()
            });
            let mut merges = self.merges();
            !busy && !merges.parked.contains_key(&chat) && merges.held.insert(chat.clone())
        };
        if !registered {
            self.gate.end_turn();
            return None;
        }
        Some(MergeGuard {
            manager: self.clone(),
            chat,
        })
    }

    /// 同步：这个会话上是否有合入登记。[`Self::spawn_turn`] 在持 active 锁时调用。
    /// 当前未绑定门代（单锁即时快照）：spawn_turn 的 [`Spawned::GateHeld`]
    /// 拒绝点用它读挡停代的同锁快照（r60 P1-3）。
    pub(super) fn gate_generation_at(&self, channel: &str, chat_id: &str) -> u64 {
        let merges = self.merges();
        *merges
            .gate_generations
            .get(&(channel.to_string(), chat_id.to_string()))
            .unwrap_or(&0)
    }

    /// 返回 (是否登记, 该锁下的未绑定门代)——spawn_turn 的挡停代随同一
    /// 锁读出（r60 P1-3：挡停与 park 入队共用代次）。
    pub(super) fn merge_registered(&self, channel: &str, chat_id: &str) -> (bool, u64) {
        let key = (channel.to_string(), chat_id.to_string());
        let merges = self.merges();
        let hit = !merges.held.is_empty() && merges.held.contains(&key);
        let gate_generation = *merges.gate_generations.get(&key).unwrap_or(&0);
        (hit, gate_generation)
    }

    /// 批量清理占住一个会话（一键清空/归档全部会话逐条写入用）：与合入同一套登记
    /// （`held`）与锁序，但 busy 判定覆盖【任意】活动 turn——含不碰历史的 cron 轮次
    /// （会话马上要被归档/删除，所有轮次都别再启动）；登记期间
    /// [`Self::spawn_turn`] 对该会话连 cron 也不放行（见 [`Self::cleanup_registered`]），
    /// 堵住「忙碌检查之后、写入之前刚好启动」的窗口。守卫释放即注销。
    /// 返回 None 的情形同 [`Self::begin_merge`]。
    pub fn begin_cleanup(self: &Arc<Self>, channel: &str, chat_id: &str) -> Option<CleanupGuard> {
        if !self.gate.try_begin_turn() {
            return None;
        }
        let chat = (channel.to_string(), chat_id.to_string());
        let registered = {
            let active = self.active.lock().expect("active map 锁未被毒化");
            let busy = active.iter().any(|(key, turn)| {
                key.channel == channel && key.chat_id == chat_id && !turn.event_tx.is_closed()
            });
            let mut merges = self.merges();
            let ok = !busy
                && !merges.parked.contains_key(&chat)
                // cleanups 计数检查先于 held.insert：/clear 的占位不占 held，
                // 若 held 先插入成功而 cleanups 检查失败，held 会无人注销。
                && !merges.cleanups.contains_key(&chat)
                && merges.held.insert(chat.clone());
            if ok {
                // 计数登记：`/clear` 的占位守卫与批清守卫可同键嵌套——计数
                // 保证先注销的一方不会带走另一方的占位。登记与计数在同一锁
                // 作用域内完成，与 register_clear_cleanup 不会交错错账。
                bump_cleanup_cycle_if_new(&mut merges, &chat);
            }
            ok
        };
        if !registered {
            self.gate.end_turn();
            return None;
        }
        Some(CleanupGuard {
            manager: self.clone(),
            chat,
        })
    }

    /// 同 [`Self::mark_session_deleted`]，但【与清理占位登记合成单锁操作】：
    /// mark 与 cleanups 计数递增在同一次 merges 持锁内完成——`/clear` 的
    /// 首轮登记用它（r47 P1-3），revive 的占位检查因此不存在锁间窗口。
    /// 返回 (mark 原子返回值, 占位守卫)。
    pub fn mark_session_deleted_with_cleanup(
        self: &Arc<Self>,
        channel: &str,
        chat_id: &str,
        deleted_row: Option<i64>,
        block_unbound: bool,
    ) -> ((Option<Option<i64>>, bool, u64), ClearCleanupGuard) {
        let chat = (channel.to_string(), chat_id.to_string());
        let marked = {
            let mut merges = self.merges();
            let marked = mark_in_state(&mut merges, &chat, deleted_row, block_unbound);
            bump_cleanup_cycle_if_new(&mut merges, &chat);
            marked
        };
        (
            marked,
            ClearCleanupGuard {
                manager: self.clone(),
                chat,
            },
        )
    }

    /// 行感知变体（r47 P1-1）：仅当该键当前【没有】以同一行主键登记时才
    /// 登记——比对【活登记】的行值（不是 cleared_marks 里保存的登记前旧
    /// 值）；同键同行已登记 → None（不推进版本、不重复占位）。mark 与
    /// 占位单锁合成。`/clear` 二次枚举用。
    pub fn mark_session_deleted_row_aware_with_cleanup(
        self: &Arc<Self>,
        channel: &str,
        chat_id: &str,
        deleted_row: i64,
        block_unbound: bool,
    ) -> Option<(MarkSnapshot, ClearCleanupGuard)> {
        let chat = (channel.to_string(), chat_id.to_string());
        let marked = {
            let mut merges = self.merges();
            if merges.deleted_rows.get(&chat).copied() == Some(Some(deleted_row)) {
                return None;
            }
            let marked = mark_in_state(&mut merges, &chat, Some(deleted_row), block_unbound);
            bump_cleanup_cycle_if_new(&mut merges, &chat);
            marked
        };
        Some((
            marked,
            ClearCleanupGuard {
                manager: self.clone(),
                chat,
            },
        ))
    }

    /// 同步：这个会话上是否有批量清理登记。[`Self::spawn_turn`] 在持 active 锁时调用；
    /// 与合入登记不同，不碰历史的 cron 轮次也拦下。
    /// 返回 (是否登记, 该锁下的未绑定门代)——spawn_turn 的挡停代随同一
    /// 锁读出（r60 P1-3：挡停与 park 入队共用代次）。
    pub(super) fn cleanup_registered(&self, channel: &str, chat_id: &str) -> (bool, u64) {
        let key = (channel.to_string(), chat_id.to_string());
        let merges = self.merges();
        let hit = !merges.cleanups.is_empty() && merges.cleanups.contains_key(&key);
        let gate_generation = *merges.gate_generations.get(&key).unwrap_or(&0);
        (hit, gate_generation)
    }

    /// 记录确认删除：登记【行域】删除标记（`deleted_row` = 被删行的主键；读不到
    /// 行则为 None）。绑定该行（或未绑定）的消息在准入处被丢弃；绑定其他行
    /// （同键换代后的新记录）不受影响。由 [`TurnManager::forget_session_deleted`]
    /// 与批量级联换代分支调用。
    pub fn mark_session_deleted(
        &self,
        channel: &str,
        chat_id: &str,
        deleted_row: Option<i64>,
        block_unbound: bool,
    ) -> (Option<Option<i64>>, bool, u64) {
        let chat = (channel.to_string(), chat_id.to_string());
        let mut merges = self.merges();
        // 与带占位的两个入口【共享同一套登记突变】（r59 P1-1）：未知行
        // 删除（拦一切）同锁作废待重试的开门申请——同步接收端与桌面
        // 无主键单删走本方法，失效边界不得缺位。
        let marked = mark_in_state(&mut merges, &chat, deleted_row, block_unbound);
        // 【不】在这里冲洗停放队列：已接受的发送需要终止回执结算忙碌态，而
        // 本方法是同步入口。重投任务带着队列里的消息逐条过准入，命中标记时
        // 由 route / 重投循环发回执后弹出——冲洗会让已接受的发送悬挂。
        marked
    }

    /// 单删预登记的失败可撤销变体（r60 P1-1）：`deleted_row=None`（未知
    /// 行，拦一切）会作废该键待重试的开门申请——预登记若因删除事务
    /// 失败而回滚，作废也要随之撤销。返回 (mark 原子返回值, 本次是否
    /// 作废过延迟重试申请, 本次是否移除了无条件延迟开门申请)；回滚用
    /// [`Self::restore_deleted_mark_with_deferred`]（沿用版本守卫保护并发的新申请）。
    pub fn mark_session_deleted_undoable(
        &self,
        channel: &str,
        chat_id: &str,
        deleted_row: Option<i64>,
        block_unbound: bool,
    ) -> ((Option<Option<i64>>, bool, u64), bool, bool) {
        let chat = (channel.to_string(), chat_id.to_string());
        let mut merges = self.merges();
        let had_deferred = merges.deferred_revives.contains(&chat);
        let had_deferred_free = merges.deferred_free_revives.contains(&chat);
        let marked = mark_in_state(&mut merges, &chat, deleted_row, block_unbound);
        (
            marked,
            had_deferred && deleted_row.is_none(),
            had_deferred_free,
        )
    }

    /// 确证同键换代（旧行已删、读到新存活行）后推进该键无绑定门代
    /// （r59 P1-4）：这类换代门全程未关，没有「关→开」转换——停放在
    /// 队列里的旧输入（入队于旧行时代）会靠代次比对失配在重投时按源
    /// 拒绝，不跨行投递。
    pub fn bump_unbound_gate_generation(&self, channel: &str, chat_id: &str) {
        let chat = (channel.to_string(), chat_id.to_string());
        let mut merges = self.merges();
        *merges.gate_generations.entry(chat).or_insert(0) += 1;
    }

    /// 同键新身份入口（导入 / 回收站恢复 /「与智能体对话」重开）：打开未绑定
    /// 首发门（新的首发是用户的新身份意图，presend 快照对兜底其重建风险）；
    /// 已知被删行的登记【保留】——绑定旧行的迟到消息继续被拦（新行绑定与旧行
    /// 不同，判定天然放行；新行自身的库核验由 route 预检承担）。
    /// 同键新身份入口（导入 / 回收站恢复 /「与智能体对话」重开）：打开未绑定
    /// 首发门（新的首发是用户的新身份意图，presend 快照对兜底其重建风险）；
    /// 已知被删行的登记【保留】——绑定旧行的迟到消息继续被拦（新行绑定与旧行
    /// 不同，判定天然放行；新行自身的库核验由 route 预检承担）。
    /// 返回是否真的开门：清理占位中的键返回 false（r47 P1-3——占位检查与
    /// 开门突变在【同一持锁】内完成；桌面带行核验走三段式
    /// [`Self::revive_session_desktop`]）。
    pub fn revive_session(&self, channel: &str, chat_id: &str) -> bool {
        let chat = (channel.to_string(), chat_id.to_string());
        let mut merges = self.merges();
        if !merges.cleanups.is_empty() && merges.cleanups.contains_key(&chat) {
            tracing::debug!("会话 {channel}/{chat_id} 清理占位中，revive 暂不开门");
            return false;
        }
        revive_mutations(&mut merges, &chat);
        true
    }

    /// 同 [`Self::revive_session`]，但清理占位中时登记延迟重开（占位释放后无条件
    /// 打开未绑定首发门，不要求该键仍有存活行）。出厂重置删掉私聊行后用它允许
    /// 新的队友交接消息开启空白私聊。
    pub fn revive_session_or_defer(&self, channel: &str, chat_id: &str) -> bool {
        let chat = (channel.to_string(), chat_id.to_string());
        let mut merges = self.merges();
        if !merges.cleanups.is_empty() && merges.cleanups.contains_key(&chat) {
            tracing::debug!("会话 {channel}/{chat_id} 清理占位中，revive 延迟重开");
            merges.deferred_free_revives.insert(chat);
            return false;
        }
        revive_mutations(&mut merges, &chat);
        true
    }

    /// 占位全部释放后处理无条件延迟开门申请（行不要求存活）。
    pub(super) fn process_deferred_free_revive(&self, chat: &(String, String)) {
        let mut merges = self.merges();
        if !merges.cleanups.is_empty() && merges.cleanups.contains_key(chat) {
            return;
        }
        if merges.deferred_free_revives.remove(chat) {
            revive_mutations(&mut merges, chat);
        }
    }

    /// 桌面 revive 入口（r47 P1-3/P1-5）：占位检查、开门与行身份核验对清空
    /// 操作有确定先后——先持 merges 锁查占位并快照登记版本，再在阻塞池读
    /// 行（不持运行时锁），最后重新持锁复核（占位未出现 && 版本未推进）
    /// 后才应用 revive 突变。清空若夹在读取期间完成登记 / 删除 / 开门，
    /// 复核必失败（幂等返回 false）。`expected_row=None` 走单锁快路径
    /// （无行可核验）。
    pub async fn revive_session_desktop(
        self: &Arc<Self>,
        channel: &str,
        chat_id: &str,
        expected_row: Option<i64>,
    ) -> bool {
        if expected_row.is_none() {
            return self.revive_session(channel, chat_id);
        }
        let chat = (channel.to_string(), chat_id.to_string());
        let op_before = {
            let mut merges = self.merges();
            if !merges.cleanups.is_empty() && merges.cleanups.contains_key(&chat) {
                tracing::debug!("会话 {channel}/{chat_id} 清理占位中，revive 暂缓");
                // 登记延迟重试（r55 P1-2）：占位释放时自动重开（该键仍有
                // 存活行才开，见 process_deferred_revive）。无行身份的申请
                // 同样登记（r57 P1-1：行集合不区分申请来源）。
                merges.deferred_revives.insert(chat);
                return false;
            }
            merges.deleted_mark_ops.get(&chat).copied().unwrap_or(0)
        };
        let session = self.session.clone();
        let channel = channel.to_string();
        let chat_id = chat_id.to_string();
        let current =
            tokio::task::spawn_blocking(move || session.session_row_id(&channel, &chat_id)).await;
        let current = match current {
            Ok(Ok(current)) => current,
            _ => {
                // 读库失败：无法核验身份，保守不开门（调用方可重试）。
                return false;
            }
        };
        if current != expected_row {
            // 行不在（可能已被清空整表删除）或行主键换代：迟到的身份信号，
            // 忽略本次 revive。
            return false;
        }
        // 复核 + 开门（同一锁）：占位未出现、版本未推进（读取期间没有并发
        // 登记 / 撤销 / revive），才开门。
        let mut merges = self.merges();
        if !merges.cleanups.is_empty() && merges.cleanups.contains_key(&chat) {
            // 复核仍撞占位：登记延迟重试（r55 P1-2 / r57 P1-1）。
            merges.deferred_revives.insert(chat);
            return false;
        }
        if merges.deleted_mark_ops.get(&chat).copied().unwrap_or(0) != op_before {
            return false;
        }
        revive_mutations(&mut merges, &chat);
        true
    }

    /// 占位全部释放后处理该键的延迟开门申请（r55 P1-2 / r57 P1-1~P1-3）：
    /// 该键仍有存活行 → 开门（新身份语义）；行不在 → 作废；读失败 / 再次撞
    /// 占位 / 期间登记状态推进（op 变）→ **保留条目**（不取出即删，瞬时错误
    /// 不丢申请——r57 P1-3），等下一次占位释放再触发。
    pub(super) fn process_deferred_revive(self: &Arc<Self>, chat: &(String, String)) {
        // 先查不取出：结论（开门 / 确认缺行）才移除；其余情形保留条目。
        // 申请 / 占位 / 版本 / 轮次在【同一次持锁】内取完（r62 P1-1）：两次
        // 加锁之间可插入下一轮清理（开轮 + 预登记）——旧触发借用新轮的快照
        // 会在删行后开门。无申请或占位仍占 → 保守 return（不启动重试，等它
        // 自己的释放触发重新评估）。
        let (has_request, occupied, op_at_take, cycle_at_take) = {
            let merges = self.merges();
            (
                merges.deferred_revives.contains(chat),
                !merges.cleanups.is_empty() && merges.cleanups.contains_key(chat),
                merges.deleted_mark_ops.get(chat).copied().unwrap_or(0),
                merges.cleanup_cycles.get(chat).copied().unwrap_or(0),
            )
        };
        if !has_request {
            return;
        }
        if occupied {
            return;
        }
        let manager = self.clone();
        let chat = chat.clone();
        tokio::spawn(async move {
            // 行存在性核验（阻塞池）。三分支（r59 P1-2/P1-3）：读到存活行 →
            // 复核后开门；确认缺行 → 复核后作废；读失败 / join 异常 → 条目
            // 保留直接返回（结论未取得，不消费，下一次占位释放再试）。
            let session = manager.session.clone();
            let (read_channel, read_chat_id) = (chat.0.clone(), chat.1.clone());
            let current = tokio::task::spawn_blocking(move || {
                session.session_row_id(&read_channel, &read_chat_id)
            })
            .await;
            let current = match current {
                Ok(Ok(current)) => current,
                // 存储错误 / join 异常：保留条目（r59 P1-3）。
                _ => return,
            };
            let mut merges = manager.merges();
            // 消费复核（r59 P1-2）：缺行 / 开门都按【当下】的占位与版本核验
            // ——读行期间登记状态被推进（新清理登记 / revive），旧结论不得
            // 消费下一次清理收到的申请；复核失败保留条目。
            if !merges.cleanups.is_empty() && merges.cleanups.contains_key(&chat) {
                // 再次撞占位（并发新清理）：保留条目，等下一次占位释放。
                return;
            }
            if merges.deleted_mark_ops.get(&chat).copied().unwrap_or(0) != op_at_take {
                // 版本已推进（mark / revive）：保留条目，下一次占位释放重新核验。
                return;
            }
            if merges.cleanup_cycles.get(&chat).copied().unwrap_or(0) != cycle_at_take {
                // 占位轮次已换（r60 P1-2）：归档守卫等不推进登记版本的占位
                // 也占轮——旧结论不得消费新轮收到的申请。
                return;
            }
            // 结论成立：确认本任务确实消费到申请（remove 返回真）才开门 /
            // 作废（r63 P2-1）——同轮并发的另一个重试可能已把申请消费掉
            // （缺行作废不推进版本 / 轮次，终检拦不住），未消费到就不动登记
            // 状态（旧读结果不得覆盖后来的合法登记与导入的复活）。
            if merges.deferred_revives.remove(&chat) && current.is_some() {
                revive_mutations(&mut merges, &chat);
            }
        });
    }

    /// 结算点存活行统一处理（r51 P1-1/P1-2）：该键的行在结算点确认存活——
    /// 清除指向该行自身的墓碑与行未知登记（登记的行其实活着 / 无法再指认），
    /// 保留指向【已删旧行】的墓碑（拦绑定旧行），并打开未绑定首发门；同时
    /// 弹出该键停放的【无绑定】旧消息（门开后它们会写入换代行——旧提交跨代
    /// 写入违背删除准入语义；有来源，按源拒绝回执。绑定消息保留：重投的行
    /// 判定会放行给换代行）。返回弹出的无绑定消息，调用方在锁外逐条按源
    /// 拒绝。与 [`Self::revive_session`] 的区别——不查清理占位（结算路径
    /// 自己持有占位守卫）。
    pub(super) fn settle_live_row_tombstone(&self, channel: &str, chat_id: &str, live_row: i64) {
        let chat = (channel.to_string(), chat_id.to_string());
        let mut merges = self.merges();
        match merges.deleted_rows.get(&chat).copied() {
            Some(Some(row)) if row == live_row => {
                // 登记的行其实活着：登记作废。
                merges.deleted_rows.remove(&chat);
            }
            Some(None) => {
                // 行未知登记 + 确认有活行：改判清除。
                merges.deleted_rows.remove(&chat);
            }
            _ => {} // 墓碑指向已删旧行：保留（拦绑定旧行）。
        }
        // 【不】开未绑定首发门、【不】触碰停放队列（r53 P1-3/P1-4 实测：
        // 结算点自动开门会放行已入站的旧无绑定消息；第二个队列消费者会
        // 破坏重投的队首所有权、误拒正常会话的已接受来信）——门的打开
        // 交给显式新身份入口（导入 / 回收站恢复 / Bot 重开 / 与智能体对话
        // 的 revive）；门保持关闭期间，停放的旧无绑定消息由既有重投任务
        // 按删除准入拒绝并给终止回执。只推进版本（一次登记状态操作）。
        merges
            .deleted_mark_ops
            .entry(chat)
            .and_modify(|v| *v += 1)
            .or_insert(1);
    }

    /// 撤销一次删除登记（删除事务失败回滚用）：清行域登记与未绑定首发门——
    /// 假墓碑会封禁仍然存在的会话。
    pub fn clear_session_deleted(&self, channel: &str, chat_id: &str) {
        let chat = (channel.to_string(), chat_id.to_string());
        let mut merges = self.merges();
        merges.deleted_rows.remove(&chat);
        merges.unbound_blocked.remove(&chat);
    }

    /// 登记前快照：(行域登记值, 未绑定首发门, 登记操作版本)。外层 None = 该键
    /// 无登记。操作版本在 revive / 后续登记时递增——回滚只在版本一致时生效
    /// （并行 revive 的开门不会被旧快照覆盖）。
    pub fn deleted_mark_snapshot(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> (Option<Option<i64>>, bool, u64) {
        let merges = self.merges();
        let key = (channel.to_string(), chat_id.to_string());
        (
            merges.deleted_rows.get(&key).copied(),
            merges.unbound_blocked.contains(&key),
            merges.deleted_mark_ops.get(&key).copied().unwrap_or(0),
        )
    }

    /// 按快照恢复登记状态；`snapshot.2` 为登记时返回的操作版本——期间发生过
    /// revive / 新登记（版本已推进）则【不覆盖】（见 [`Self::revive_session`]）。
    /// 返回是否真正应用（版本守卫通过）——失败结算据此决定是否联动开门。
    pub fn restore_deleted_mark(
        &self,
        channel: &str,
        chat_id: &str,
        snapshot: (Option<Option<i64>>, bool, u64),
    ) -> bool {
        let mut merges = self.merges();
        let key = (channel.to_string(), chat_id.to_string());
        let current_op = merges.deleted_mark_ops.get(&key).copied().unwrap_or(0);
        if current_op != snapshot.2 {
            return false; // 期间已被 revive / 其他操作改写：不覆盖。
        }
        match snapshot.0 {
            Some(row) => {
                merges.deleted_rows.insert(key.clone(), row);
            }
            None => {
                merges.deleted_rows.remove(&key);
            }
        }
        if snapshot.1 {
            merges.unbound_blocked.insert(key.clone());
        } else {
            merges.unbound_blocked.remove(&key);
        }
        true
    }

    /// 按快照恢复登记状态，并撤销一次已作废的延迟申请（r60 P1-1）：预登记
    /// 失败回滚时，本次 [`Self::mark_session_deleted_undoable`] 作废的申请
    /// 随之恢复。版本守卫与 [`Self::restore_deleted_mark`] 一致——期间发生
    /// 过 revive / 新登记（版本已推进）则【不覆盖、不恢复】（并发的新操作
    /// 自理，其自己的申请由它自己结算）。
    pub fn restore_deleted_mark_with_deferred(
        &self,
        channel: &str,
        chat_id: &str,
        snapshot: (Option<Option<i64>>, bool, u64),
        revoked_deferred: bool,
        revoked_deferred_free: bool,
    ) -> bool {
        let mut merges = self.merges();
        let key = (channel.to_string(), chat_id.to_string());
        let current_op = merges.deleted_mark_ops.get(&key).copied().unwrap_or(0);
        if current_op != snapshot.2 {
            return false; // 期间已被 revive / 其他操作改写：不覆盖、不恢复。
        }
        match snapshot.0 {
            Some(row) => {
                merges.deleted_rows.insert(key.clone(), row);
            }
            None => {
                merges.deleted_rows.remove(&key);
            }
        }
        if snapshot.1 {
            merges.unbound_blocked.insert(key.clone());
        } else {
            merges.unbound_blocked.remove(&key);
        }
        if revoked_deferred {
            merges.deferred_revives.insert(key.clone());
        }
        if revoked_deferred_free {
            merges.deferred_free_revives.insert(key);
        }
        true
    }

    /// 同步：该键的删除状态是否拦下消息。绑定 `Some(b)` 查行域登记（被删行
    /// 未知或与绑定一致 → 拦；不同 → 放行，那是换代后的新记录）；未绑定查
    /// 首发门。[`Self::spawn_turn`] 在持 active 锁时调用——纯内存判定，
    /// 不持锁读库。
    /// Web 持久提交的准入询问（桌面 `create_web_send` 前调用，P0-1）：按提交的
    /// 实际行绑定判定删除登记——绑定行（票据/二读行）被墓碑登记、行未知墓碑、
    /// 无绑定门（仅无绑定提交）或批量清理占位任一命中都返回 false。持久层
    /// 先建行、运行时再拒绝会留下幽灵会话（批量清空后「重建刚删的会话」）。
    /// 这只是提交点的即时快照：真正的运行时准入仍由消息入站后的行核验把关；
    /// 已知行墓碑 + 门开放的形态不拦**全新**的绑定行提交（与运行时准入口径
    /// 一致：换代确证后无绑定首发可开新会话）。
    pub fn web_commit_admissible(&self, channel: &str, chat_id: &str, bound: Option<i64>) -> bool {
        // 无绑定提交（bound=None）额外要求无合入进行中（P0-1 r5）：远端删除的
        // `held` 登记在删除事务之前设置，是「删除已开始」唯一可观测的运行时信号；
        // 同步合入还会往会话写消息——无绑定 Web 建行与它交错会顶掉合并内容。
        // 绑定提交的行核验在 create 事务里兜底，不因正常 merge 误拒。
        let merge_free = bound.is_some() || !self.merge_registered(channel, chat_id).0;
        merge_free
            && !self.deleted_blocks(channel, chat_id, bound)
            && !self.cleanup_registered(channel, chat_id).0
    }

    pub(super) fn deleted_blocks(&self, channel: &str, chat_id: &str, bound: Option<i64>) -> bool {
        let merges = self.merges();
        let key = (channel.to_string(), chat_id.to_string());
        match bound {
            Some(b) => match merges.deleted_rows.get(&key) {
                None => false,
                Some(dead) => dead.is_none() || *dead == Some(b),
            },
            None => merges.unbound_blocked.contains(&key),
        }
    }

    /// 同步：这个会话有消息在等着重投时，把 `msg` 排到它们后面（后到的不能抢先），返回
    /// 真。只管会改历史的消息——定时任务的轮次不读写会话历史，不受合入影响，照常去试
    /// （静默门关着的话它自己也会停下来排队）。
    pub(super) fn queue_behind_parked(self: &Arc<Self>, msg: &BusMessage) -> bool {
        if msg.is_cron_task() {
            return false;
        }
        let mut merges = self.merges();
        if merges.parked.is_empty() {
            return false;
        }
        let chat = (msg.channel.clone(), msg.chat_id.clone());
        let gate_generation = *merges.gate_generations.get(&chat).unwrap_or(&0);
        let Some(queue) = merges.parked.get_mut(&chat) else {
            return false;
        };
        if !push_parked(queue, msg.clone(), gate_generation) {
            // 队列上限丢弃：带 Web 票据的发送在这里收口（R3 P1-04），用户提交
            // 走过限结算同一套登记（P1-2）：等会话空闲后发按提交合并的拒绝回执
            // ——不会提前结算重投刚启动的 turn，也不会被拥塞上限丢掉终态。
            drop(merges);
            self.reject_pending_web_ticket(msg);
            self.settle_expired_detached(
                (msg.channel.clone(), msg.chat_id.clone()),
                vec![msg.clone()],
            );
        }
        true
    }

    /// 把现在启动不了 turn 的消息（撞上合入、静默门关着）停下来，由重投任务稍后再交
    /// （每个会话至多一个任务）。不占路由循环。
    /// `gate_generation` = 挡停时刻的未绑定门代（r60 P1-3）：挡停（offer
    /// 拒绝）与入队（本方法拿 merges 锁）之间门代推进，不得把旧输入标成
    /// 新代——两处共用同一代次。
    pub(super) fn park(self: &Arc<Self>, msg: BusMessage, gate_generation: u64) {
        let chat = (msg.channel.clone(), msg.chat_id.clone());
        {
            let mut merges = self.merges();
            if let Some(queue) = merges.parked.get_mut(&chat) {
                // 另一条路由路径（turn 外壳的残留重路由）先一步停下了消息：排在后面。
                // 队列满意味着这条消息被丢弃——按票据收口后再返回。
                let pushed = push_parked(queue, msg.clone(), gate_generation);
                drop(merges);
                if !pushed {
                    self.reject_pending_web_ticket(&msg);
                    // 同上：过限结算同一套登记（等会话空闲、按提交合并）。
                    self.settle_expired_detached(
                        (msg.channel.clone(), msg.chat_id.clone()),
                        vec![msg.clone()],
                    );
                }
                return;
            }
            merges.parked.insert(
                chat.clone(),
                VecDeque::from([Parked::new(msg, gate_generation)]),
            );
        }
        let manager = self.clone();
        tokio::spawn(async move { manager.redeliver_parked(chat).await });
    }

    /// 重投任务：每隔 [`MERGE_RETRY_STEP`] 先把队列里过了自己上限的条目结算掉，再按
    /// 到达顺序交付能启动的。上限按消息类型预绑定（[`CRON_RETRY_MAX`] /
    /// [`MERGE_RETRY_MAX`]），与拦截原因解耦——拦截原因（合入 / 静默门 / 批量清理
    /// 登记）来自 spawn 准入的临界区，事后另读一次会与拒绝判定脱节（守卫可能在
    /// 两次读之间释放，把本可交付的消息按旧上限丢掉）；而按类型定死就不需要再读。
    /// 每条按【自己的】上限结算，所以队首 cron 的长预算不挡后续用户消息的超时；
    /// 交付仍严格按到达顺序，只有「过期拒绝」允许越过仍在等的队首。
    ///
    /// 每条消息在真正 offer 前用它【自己的】 `since` 再复核一次期限——扫描与投递
    /// 之间时间在走，队列里的等待也在走，不复核就会把刚过限的消息照常投进可能刚
    /// 被清空的会话。`parked_front` 返回 None = 空队列条目已被本任务移除：所有权
    /// 交还给将来 `park()` 新起的任务，本任务立即退出（含待发提示发完后）——继续
    /// 访问这个键会与接管的新任务同时消费同一队列，造成重复投递/漏投。
    async fn redeliver_parked(self: Arc<Self>, chat: (String, String)) {
        loop {
            tokio::time::sleep(MERGE_RETRY_STEP).await;
            // 周期开始：锁内出队已过限条目；结算异步进行（等会话空闲/出站背压可能
            // 远超一个周期），不阻塞重投任务的扫描、期限复核与投递。
            let mut expired = self.park_take_expired(&chat);
            // 交付：按到达顺序逐条。每条在 offer 前用它自己的 since 复核期限
            // （front → 期限 → pop 之间无 await；出队只发生在本任务，队首不会变）。
            // 复核时刚过限的同样出队，并入本周期结算。
            let mut newly_expired: Vec<BusMessage> = Vec::new();
            loop {
                let Some((msg, since, gate_generation_at_enqueue, gate_generation_now)) =
                    self.parked_front(&chat)
                else {
                    // 队列消费到空：空条目已被本任务移除，所有权交还给将来
                    // park() 新起的任务。本任务不再访问这个键——否则旧任务会与
                    // 新任务同时消费同一队列（重复投递/漏投）。
                    expired.append(&mut newly_expired);
                    // 本任务就此退出：clone 传给结算任务，外层循环不再使用。
                    self.settle_expired_detached(chat.clone(), expired);
                    return;
                };
                let limit = if msg.is_cron_task() {
                    CRON_RETRY_MAX
                } else {
                    MERGE_RETRY_MAX
                };
                if since.elapsed() >= limit {
                    self.parked_pop(&chat);
                    newly_expired.push(msg);
                    continue;
                }
                // 门代比对（r57 P1-4）：入队之后发生过「门从关变开」（显式
                // revive）——该条目是【旧一代】的无绑定输入，不得当正常首发
                // 交给换代行。按来源拒绝后弹出（与 Discarded 同口径）；在既有
                // 重投所有权内完成，无第二个队列消费者。绑定条目保留：行身份
                // 凭据由 route 的实际行核读判定。
                //
                // 残余（归立项口径 (a)）：比对与 offer 之间已出队的单条消息、
                // 显式开门时点之前已入站未路由的主入站消息——评审采纳意见原文
                // 已把「已取出的消息」划入同一屏障（入站身份凭据立项）。
                if msg.expected_record_id().is_none()
                    && gate_generation_at_enqueue != gate_generation_now
                {
                    self.reject_deleted_detached(&msg);
                    self.parked_pop(&chat);
                    continue;
                }
                match self.offer(&TurnKey::from_msg(&msg), &msg) {
                    Spawned::Yes | Spawned::Dropped => {
                        self.parked_pop(&chat);
                    }
                    Spawned::Discarded => {
                        // 会话已确认删除 / 行身份失配：按来源结算（回执经 spawn
                        // 投出）后丢弃，继续扫描后面的——回执等待不阻塞本队列
                        // 后面合法消息的两秒重投预算。
                        self.reject_deleted_detached(&msg);
                        self.parked_pop(&chat);
                    }
                    Spawned::Merging(_) | Spawned::GateHeld(_) => break,
                }
            }
            expired.append(&mut newly_expired);
            // 外层循环继续服务该队列：clone 给结算任务，chat 留在重投任务里。
            self.settle_expired_detached(chat.clone(), expired);
        }
    }

    /// 本周期过限消息的结算（独立任务，不阻塞重投任务的扫描、期限复核与投递）：
    /// 非用户来源写丢弃日志并按失败通知等待方（交接消息）；用户来源等该会话没有
    /// 活动 turn 后发一条会话级拒绝回执——【非 intermediate】的普通消息：桌面端
    /// 需要它解除被拒提交占住的忙碌态、放行本地排队输入（等空闲再发，保证不会
    /// 结算仍在运行的工具）。同一会话同一时刻只保留一个在途结算
    /// （`reject_inflight`）：登记与合并在生成任务【之前】同步完成——等待期间
    /// 后续周期的过限批把条数与【自己的】提交标识累加进同一份待结算状态；标识的
    /// 合并按【提交代序】（client_ref 内嵌的发送序号）取最大，而不是按入站到达
    /// 先后——桌面端的「当前提交」以点击发送的先后为准，两者可能不同（A 先点
    /// 发送、因 presend 复核晚于 B 入站）。全局在途键数设上限
    /// `REJECT_INFLIGHT_MAX`，超限时至少给用户一条可送达的 intermediate 提示
    /// （可能因拥塞丢弃；忙碌态由用户按「停止」恢复），并保留日志。
    fn settle_expired_detached(self: &Arc<Self>, chat: (String, String), expired: Vec<BusMessage>) {
        if expired.is_empty() {
            return;
        }
        // 汇总本批：用户消息条数 + 用户消息中提交代序最大的关联标识。
        let mut user_count = 0usize;
        let mut latest_ref: Option<String> = None;
        for msg in &expired {
            // C2：丢弃即收口——带 Web 票据的发送在过限丢弃点关闭票据
            //（pending-only），不把票留给 TTL/重启（设计 §4.1 交接处收尾）。
            self.reject_pending_web_ticket(msg);
            if msg.source() == MessageSource::User {
                user_count += 1;
                let prev = latest_ref.clone();
                latest_ref = newest_client_ref(prev, msg.client_ref().map(str::to_string));
                continue;
            }
            tracing::warn!(
            "等过上限仍启动不了 turn（静默门被生命周期操作持有，或同步合入/批量清理登记没结束），\
             非用户来源的消息被丢弃 ({}:{})",
            msg.channel,
            msg.chat_id
        );
            // 被丢弃的交接消息：按失败通知等待方，而不是挂到超时。
            if let Some(router) = &self.bot_router {
                router.notify(
                    &msg.channel,
                    &msg.chat_id,
                    msg.handoff_id(),
                    crate::bots::HandoffOutcome::Failed(
                        "系统正在执行清理 / 维护操作，交接未投递".into(),
                    ),
                );
            }
        }
        if user_count == 0 {
            // 只有非用户来源的丢弃：日志与交接失败通知已在上面完成，不登记、不建任务。
            return;
        }
        // 登记或合并（锁内只登记名额与计数，生成任务在离开临界区之后）：已有在途
        // 结算时累加条数、按提交代序合并标识（它的下一条回执会一并覆盖）；新键超
        // 上限时不再起等待任务，至少发一条 intermediate 提示（用户可见，不占会话
        // 收尾语义；可能因拥塞丢弃——忙碌态由用户按「停止」恢复），并保留日志。
        // 登记（双叶锁的单一临界区；两把锁都是叶子锁，无其他路径同时取两把）：
        // ① 正式回执表未满 → 正式结算（等空闲 → 非 intermediate 回执，解除忙碌）；
        // ② 正式表已满 → intermediate 提示表未满 → 兜底提示（不占收尾语义，用户按
        //    「停止」恢复）；
        // ③ 两表都满 → 放弃并记日志（忙碌态由用户按「停止」恢复）。每键去重：已有
        // 正式结算在途时只累加计数与最新提交标识、已有提示在途时不另起任务。两表
        // 同锁内检查容量与插入，不会出现「正式表释放了名额、新键却被分流进提示表」
        // 的交错。
        enum RejectPlan {
            /// 正式表登记成功：离开临界区后起 settle_expired 任务。
            Settle,
            /// 提示表登记成功：离开临界区后携带守卫发 intermediate 提示。
            Hint { text: String },
            /// 合并进已有在途 / 提示已在途（去重）/ 两表都满放弃。
            None,
        }
        let plan = {
            let mut inflight = self
                .reject_inflight
                .lock()
                .expect("reject_inflight 锁未被毒化");
            let mut hints = self
                .overflow_hints
                .lock()
                .expect("overflow_hints 锁未被毒化");
            if let Some(pending) = inflight.get_mut(&chat) {
                pending.count += user_count;
                pending.latest_ref = newest_client_ref(pending.latest_ref.clone(), latest_ref);
                RejectPlan::None
            } else if inflight.len() < REJECT_INFLIGHT_MAX {
                inflight.insert(
                    chat.clone(),
                    PendingReject {
                        count: user_count,
                        latest_ref: latest_ref.clone(),
                    },
                );
                RejectPlan::Settle
            } else if hints.contains(&chat) {
                // 该会话已有一条兜底提示在途（每会话去重）：不重复登记，也不另起任务。
                RejectPlan::None
            } else if hints.len() < REJECT_INFLIGHT_MAX {
                // 超正式上限 → 兜底提示（intermediate，每会话至多一个在途，与正式表
                // 同为 64 上界）。这里只登记名额：守卫与发送任务留到离开临界区之后
                // ——运行时关停时 tokio::spawn 会在当前线程同步丢弃新 future，守卫
                // 的 Drop 若仍在本锁内执行会反过来请求这把未释放的锁、卡住 worker
                // 关停（锁内登记、锁外 spawn，首次 poll 前被取消/丢弃仍走 Drop
                // 释放名额，责任不变）。
                hints.insert(chat.clone());
                let text = if user_count == 1 {
                    "⏳ 系统正在执行清理 / 维护操作，这条消息没能投递，请稍后重试。\
                 若会话一直显示忙碌，可点会话的「停止」按钮恢复。"
                        .to_string()
                } else {
                    format!(
                        "⏳ 系统正在执行清理 / 维护操作，{user_count} 条消息没能投递，请稍后重试。\
                 若会话一直显示忙碌，可点会话的「停止」按钮恢复。"
                    )
                };
                RejectPlan::Hint { text }
            } else {
                // 两表都满：放弃并记日志（忙碌态由用户按「停止」恢复）。
                tracing::warn!(
                    "过限消息的拒绝回执与提示均已达全局上限（{REJECT_INFLIGHT_MAX}），\
                 本会话 ({}:{}) 的提示放弃；忙碌态可由用户按「停止」恢复",
                    chat.0,
                    chat.1
                );
                RejectPlan::None
            }
        };
        match plan {
            RejectPlan::Settle => {
                let manager = self.clone();
                tokio::spawn(async move { manager.settle_expired(chat).await });
            }
            RejectPlan::Hint { text } => {
                let manager = self.clone();
                let chat2 = chat.clone();
                let guard = HintInFlight {
                    manager: manager.clone(),
                    chat: chat2.clone(),
                };
                tokio::spawn(async move {
                    let _guard = guard;
                    let _ = manager
                        .outbound_tx
                        .send(BusMessage::new(chat2.0, chat2.1, text).with_intermediate())
                        .await;
                });
            }
            RejectPlan::None => {}
        }
    }

    async fn settle_expired(self: Arc<Self>, chat: (String, String)) {
        // 等会话空闲：拒绝回执是非 intermediate 的普通消息，落在活动 turn 的工具
        // 事件之间会被桌面端当成收尾、把运行中的工具结算成中断。空闲后取走【全部】
        // 待回执状态（等待期间后续周期累加进来的也在内，标识取其中提交代序最新的）
        // 一并发送；发送后若又有新累加，回到空闲等待继续，直到没有待回执条数才移除
        // 在途标记收工。
        //
        // P1-2（先等空闲 → 再预约 → active 锁内复核 → 失败释放许可重等）：许可不在
        // 忙碌等待期间持有——结算任务占满出站容量会把活动 turn 的终局 send 卡死
        //（终局等容量、容量等 turn 退出、结算又等 turn）。拿到许可后最后一次空闲
        // 复核在 active 锁（turn 登记的同一把锁）内完成，复核失败释放许可回到空闲
        // 等待——重投在复核后启动 turn 的窗口被堵死且不占容量。
        loop {
            while self.is_session_busy(&chat.0, &chat.1) {
                tokio::time::sleep(MERGE_RETRY_STEP).await;
            }
            let permit = match self.outbound_tx.reserve().await {
                Ok(permit) => permit,
                Err(_) => return, // outbound 已关闭
            };
            let (count, client_ref) = {
                let mut inflight = self
                    .reject_inflight
                    .lock()
                    .expect("reject_inflight 锁未被毒化");
                let pending = inflight.get_mut(&chat).expect("在途标记应仍存在");
                let taken = core::mem::take(pending);
                (taken.count, taken.latest_ref)
            };
            if count == 0 {
                // 等待期间被并发取走（不应发生：标记独占本会话）；同锁内移除空键，
                // 让并发的登记者明确拥有新任务，而不是被这里的删除吞掉计数。
                let mut inflight = self
                    .reject_inflight
                    .lock()
                    .expect("reject_inflight 锁未被毒化");
                inflight.remove(&chat);
                break;
            }
            let text = if count == 1 {
                "⏳ 系统正在执行清理 / 维护操作，这条消息没能投递，请稍后重试。".to_string()
            } else {
                format!("⏳ 系统正在执行清理 / 维护操作，{count} 条消息没能投递，请稍后重试。")
            };
            let mut reply = BusMessage::new(chat.0.clone(), chat.1.clone(), text);
            if let Some(reference) = client_ref.clone() {
                reply = reply.with_client_ref(reference);
            }
            // active 锁内最后一次空闲复核（permit 已预约，send 不等待）：锁内发现
            // 又有 turn 登记 → 释放许可（drop），状态合并回去，回到空闲等待。复核
            // 口径与外层 `is_session_busy` 完全一致（任何未僵死的 turn 都算，含
            // cron——终态回执落在 cron 工具事件之间同样会被桌面端误结算）。
            {
                let active = self.active.lock().expect("active map 锁未被毒化");
                let busy = active.iter().any(|(key, turn)| {
                    key.channel == chat.0 && key.chat_id == chat.1 && !turn.event_tx.is_closed()
                });
                if busy {
                    drop(permit);
                    drop(active);
                    let mut inflight = self
                        .reject_inflight
                        .lock()
                        .expect("reject_inflight 锁未被毒化");
                    let pending = inflight.entry(chat.clone()).or_default();
                    pending.count += count;
                    pending.latest_ref = newest_client_ref(pending.latest_ref.clone(), client_ref);
                    continue;
                }
                permit.send(reply);
            }
            // 发送后检查是否有等待期间新累加的条数：有就回到空闲等待继续；没有
            // 则移除在途标记收工。
            let remaining = {
                let mut inflight = self
                    .reject_inflight
                    .lock()
                    .expect("reject_inflight 锁未被毒化");
                let pending = inflight.get_mut(&chat).expect("在途标记应仍存在");
                let remaining = pending.count;
                if remaining == 0 {
                    inflight.remove(&chat);
                }
                remaining
            };
            if remaining == 0 {
                break;
            }
        }
    }

    /// 取出队列里已过自己重投上限的条目（其余条目保持到达顺序）。上限按消息类型：
    /// cron [`CRON_RETRY_MAX`]，其余 [`MERGE_RETRY_MAX`]。
    fn park_take_expired(self: &Arc<Self>, chat: &(String, String)) -> Vec<BusMessage> {
        let mut merges = self.merges();
        let Some(queue) = merges.parked.get_mut(chat) else {
            return Vec::new();
        };
        let now = Instant::now();
        let mut expired = Vec::new();
        queue.retain(|parked| {
            let limit = if parked.msg.is_cron_task() {
                CRON_RETRY_MAX
            } else {
                MERGE_RETRY_MAX
            };
            if now.duration_since(parked.since) >= limit {
                expired.push(parked.msg.clone());
                false
            } else {
                true
            }
        });
        expired
    }

    /// 同步：排在最前面的消息（克隆）和它停下来的时刻。队列空了就把条目移除并返回
    /// `None`——这一步与 [`Self::queue_behind_parked`] 在同一把锁下，不会有消息排进一个
    /// 没人管的队列。
    /// 返回 (消息, 入队时刻, 入队时门代, 当前门代)。当前代在同一把锁内读取
    /// （r57 P1-4 的失效比对用）。
    fn parked_front(&self, chat: &(String, String)) -> Option<(BusMessage, Instant, u64, u64)> {
        let mut merges = self.merges();
        let gate_generation_now = *merges.gate_generations.get(chat).unwrap_or(&0);
        let front = merges
            .parked
            .get(chat)
            .and_then(|queue| queue.front())
            .map(|parked| {
                (
                    parked.msg.clone(),
                    parked.since,
                    parked.gate_generation,
                    gate_generation_now,
                )
            });
        if front.is_none() {
            merges.parked.remove(chat);
        }
        front
    }

    fn parked_pop(&self, chat: &(String, String)) {
        if let Some(queue) = self.merges().parked.get_mut(chat) {
            queue.pop_front();
        }
    }

    // ---- 同步引擎要问的几件事 ----

    /// 同步：该会话上是否有会改历史的活动 turn（含 `/compact`；cron 轮次与僵尸条目不算，
    /// 口径同 [`Self::has_other_active_turn`]）。正忙的会话不发布、不合入。
    pub fn is_history_busy(&self, channel: &str, chat_id: &str) -> bool {
        self.active
            .lock()
            .expect("active map 锁未被毒化")
            .iter()
            .any(|(key, turn)| {
                key.channel == channel
                    && key.chat_id == chat_id
                    && turn.touches_history
                    && !turn.event_tx.is_closed()
            })
    }

    /// 同步：会改历史的活动 turn 已经运行了至少 `at_least` 的会话（去重）。同步把它们写进
    /// 运行提示，别的设备打开同一会话时提醒用户。
    pub fn long_running_sessions(&self, at_least: Duration) -> Vec<(String, String)> {
        let mut sessions: Vec<(String, String)> = self
            .active
            .lock()
            .expect("active map 锁未被毒化")
            .iter()
            .filter(|(_, turn)| {
                turn.touches_history
                    && !turn.event_tx.is_closed()
                    && turn.started.elapsed() >= at_least
            })
            .map(|(key, _)| (key.channel.clone(), key.chat_id.clone()))
            .collect();
        sessions.sort();
        sessions.dedup();
        sessions
    }

    /// 在没有任何 turn、后台 review 运行时执行 `f`：持静默门，执行期间也不会有新的启动
    /// （与 skill 生命周期操作同一道门）。现在不空闲就不执行，返回 false。`f` 里只做很快
    /// 的本地操作。
    pub fn when_quiet(&self, f: &mut dyn FnMut()) -> bool {
        let Some(_quiescent) = self.gate.try_acquire() else {
            return false;
        };
        f();
        true
    }

    // ---- SyncControl ----

    /// 装入多端同步的控制入口。每实例只接受一次，重复安装被忽略并返回 false。
    pub fn set_sync_control(&self, sync: Arc<dyn SyncControl>) -> bool {
        self.sync.set(sync).is_ok()
    }

    pub(super) fn sync_control(&self) -> Option<Arc<dyn SyncControl>> {
        self.sync.get().cloned()
    }

    /// 告诉同步引擎本机数据变了。引擎是宿主插件：它的 panic 不能打断 turn 的收尾。
    pub(super) fn notify_sync(&self, turn_ended: bool) {
        let Some(sync) = self.sync.get() else {
            return;
        };
        let notified = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sync.local_changed(turn_ended)
        }));
        if notified.is_err() {
            tracing::error!("多端同步的 local_changed 回调 panic，已忽略");
        }
    }

    /// 消息里带着多端同步的配对码时把它拦下来（§11.2）：配对码等同于全部同步数据的钥匙，
    /// 不进日志、会话和模型。返回 `None` = 这条消息到此为止。[`Self::route`] 一进来就调它，
    /// 在记「用户原始输入」那条日志之前；同步开没开都拦——配对码在别的设备上照样管用。
    ///
    /// 用户发来的整条不处理，回一句该到哪里输入。系统内部来源的（定时任务、心跳、工作流
    /// 通知、bot 交接）只把配对码遮掉、照常处理：整条丢掉的话，等它结果的那一方会一直等
    /// 下去。
    pub(super) async fn intercept_pairing_code(&self, mut msg: BusMessage) -> Option<BusMessage> {
        use rclaw_store::redact::{
            contains_pairing_code_in_chat_text, contains_pairing_code_in_filename,
            redact_pairing_codes_in_summary,
        };
        // R6 P0-03：文件名式候选（前缀内部含空白、紧邻字母）藏在附件提示行/摘要
        // 包装里时聊天正文规则可能漏检，两个口径一起判。
        let found = [&msg.content, &msg.display_content, &msg.model_content]
            .into_iter()
            .any(|text| {
                contains_pairing_code_in_chat_text(text) || contains_pairing_code_in_filename(text)
            });
        if !found {
            return Some(msg);
        }
        if msg.source() != MessageSource::User {
            tracing::warn!(
                channel = %msg.channel,
                chat_id = %msg.chat_id,
                source = ?msg.source(),
                "内部消息里带着多端同步的配对码，已遮掉"
            );
            // R6 P0-03：检测用哪个口径，遮盖就用配套的实现（摘要口径含嵌入候选）。
            // 遮完仍命中（极端残片）就整段移除材料，但不丢弃内部消息的收尾语义。
            for text in [
                &mut msg.content,
                &mut msg.display_content,
                &mut msg.model_content,
            ] {
                let masked = redact_pairing_codes_in_summary(text).into_owned();
                if contains_pairing_code_in_chat_text(&masked)
                    || contains_pairing_code_in_filename(&masked)
                {
                    tracing::warn!(
                        channel = %msg.channel,
                        chat_id = %msg.chat_id,
                        "内部消息的配对码遮盖后仍命中，已整段移除该内容"
                    );
                    *text = "[含多端同步配对码的内容已移除]".to_string();
                } else {
                    *text = masked;
                }
            }
            return Some(msg);
        }
        tracing::warn!(
            channel = %msg.channel,
            chat_id = %msg.chat_id,
            "用户消息里带着多端同步的配对码：没有保存，也没有交给模型"
        );
        // C2：消息在这里被丢弃——带 Web 票据的发送必须同步收口（pending-only），
        // 否则票据会一直等到 TTL/重启（设计 §4.1 交接处收尾）。
        self.reject_pending_web_ticket(&msg);
        let _ = self
            .outbound_tx
            .send(BusMessage::new(
                msg.channel,
                msg.chat_id,
                PAIRING_CODE_NOTICE,
            ))
            .await;
        None
    }

    /// `/sync`：查看状态、立即同步、暂停、恢复，以及处理待处理事项（没有设置面板的宿主靠
    /// 它做「本机确认」；命令只认真实用户在特权会话里发的，模型和定时任务发不出来）。配对
    /// 与存储设置不走命令——配对码不能出现在会话文本里。
    pub(super) async fn handle_sync(&self, content: &str) -> String {
        let Some(sync) = self.sync_control() else {
            return "当前运行环境没有接入多端同步。".to_string();
        };
        let mut words = content.split_whitespace().skip(1);
        let sub = words
            .next()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let item = words.next().unwrap_or_default().to_string();
        match sub.as_str() {
            "" | "status" => status_text(sync).await,
            "show" if !item.is_empty() => {
                tokio::task::spawn_blocking(move || sync.pending_text(&item))
                    .await
                    .unwrap_or_else(|error| Err(format!("读取失败：{error}")))
                    .unwrap_or_else(|error| format!("⚠️ {error}"))
            }
            action if PENDING_ACTIONS.contains(&action) && !item.is_empty() => {
                match sync.resolve_pending(&item, action).await {
                    Ok(done) => format!("✅ {done}"),
                    Err(error) => format!("⚠️ {error}"),
                }
            }
            "now" => match sync.sync_now().await {
                Ok(()) => format!("✅ 已同步一轮。\n\n{}", status_text(sync).await),
                Err(error) => format!("⚠️ 同步没有完成：{error}"),
            },
            "pause" => match sync.set_paused(true).await {
                Ok(()) => "⏸ 多端同步已暂停。恢复请输入：/sync resume".to_string(),
                Err(error) => format!("⚠️ 暂停失败：{error}"),
            },
            "resume" => match sync.set_paused(false).await {
                Ok(()) => "▶️ 多端同步已恢复。".to_string(),
                Err(error) => format!("⚠️ 恢复失败：{error}"),
            },
            _ => SYNC_USAGE.to_string(),
        }
    }

    /// `/clear confirm local|all` 在清空本机之前要做的同步侧动作（§7.5）。调用方持静默门，
    /// 并且已经先过了本地安全预检（记忆目录安全闸）。成功返回附在清空摘要后面的一段说明
    /// 和记忆清空意图（`all` 才有：条目标识与这次登记的操作标识）；失败返回给用户的整条
    /// 回复，调用方不再清空。
    pub(super) async fn prepare_clear(
        &self,
        sync: Arc<dyn SyncControl>,
        scope: ClearScope,
    ) -> Result<
        (
            String,
            Option<(Vec<String>, String)>,
            Vec<(String, String, Option<i64>)>,
        ),
        ClearPrepareError,
    > {
        match scope {
            ClearScope::Local => {
                // 同步引擎在两轮同步之间才办这件事。一轮跑得久（首次同步、网络卡住）时，
                // 路由任务不能拿着静默门一直等：到点就放弃，引擎排到它时看到没人等了就
                // 不退（恰好已经在退的话，重试时本机已不在空间里，直接清空）。
                match tokio::time::timeout(LEAVE_WAIT, sync.leave_space()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        return Err(ClearPrepareError {
                            message: format!(
                                "⚠️ 退出同步空间失败，没有清空任何内容：{error}\n\n\
                                 可以重试：/clear confirm local"
                            ),
                            deleted_keys: Vec::new(),
                            progress_unknown: false,
                        });
                    }
                    Err(_) => {
                        return Err(ClearPrepareError {
                            message: format!(
                                "⏳ 多端同步正忙（一轮同步还没跑完），{} 秒内没能退出同步空间，\
                                 没有清空任何内容。\n\n请稍后重试：/clear confirm local",
                                LEAVE_WAIT.as_secs()
                            ),
                            deleted_keys: Vec::new(),
                            progress_unknown: false,
                        });
                    }
                }
                Ok((
                    "\n\n多端同步：这台设备已退出同步空间；其他设备上的会话与记忆没有动。"
                        .to_string(),
                    None,
                    Vec::new(),
                ))
            }
            ClearScope::All => {
                // 阻塞调用进阻塞池（r43 P2-1）：枚举 SQLite + 逐条删除事务 +
                // 回收站文件暂存都会占线程，不能直接跑在 Tokio 工作线程上。
                let sessions = sync.clone();
                let (deleted, deleted_keys) = {
                    let attempt = tokio::task::spawn_blocking(move || {
                        sessions.delete_published_sessions_keys()
                    })
                    .await;
                    match attempt {
                        Ok(Ok(keys)) => (keys.len(), keys),
                        Ok(Err((partial, error))) => {
                            return Err(ClearPrepareError {
                                message: format!(
                                    "⚠️ 把会话删除同步给其他设备时出错，/clear 已中止：{error}\n\n\
                                     已提交删除的会话仍会同步给其他设备、没有回退。\
                                     可以重试：/clear confirm all"
                                ),
                                deleted_keys: partial,
                                progress_unknown: false,
                            });
                        }
                        Err(error) => {
                            return Err(ClearPrepareError {
                                message: format!("⚠️ 清空任务执行异常: {error}"),
                                deleted_keys: Vec::new(),
                                // 任务异常时无法确证删行进度：调用方保守保留全部登记。
                                progress_unknown: true,
                            });
                        }
                    }
                };
                // 记忆的条目先留副本并登记清理意图（意图耐久落库之后调用方才删本机文件；
                // 还没有任何可发布的副作用）。本地清空成功后才提交，提交时复核这次登记的
                // 操作标识。
                let intent = {
                    tokio::task::spawn_blocking(move || sync.stash_memory_for_clear())
                        .await
                        .map_err(|error| ClearPrepareError {
                            message: format!("⚠️ 清空任务执行异常: {error}"),
                            deleted_keys: deleted_keys.clone(),
                            progress_unknown: false,
                        })?
                        .map_err(|error| ClearPrepareError {
                            message: format!(
                                "⚠️ 清空之前给记忆留副本时出错，/clear 已中止：{error}\n\n\
                                 已提交删除的会话仍会同步给其他设备、没有回退。\
                                 可以重试：/clear confirm all"
                            ),
                            deleted_keys: deleted_keys.clone(),
                            progress_unknown: false,
                        })?
                };
                Ok((
                    format!(
                        "\n\n多端同步已把 {deleted} 个已发布会话的删除传给其他设备。\
                         记忆的删除等本机清空成功后再登记。\n\
                         每日笔记只同步追加、不同步删除：这次只清了这台设备上的，其他设备上的还在\
                         （以后新加入的设备也会收到）。要清掉它们，请到每台设备上各执行一次 \
                         /clear confirm all；要让它们从同步空间里也消失，各端清空之后在多端同步的\
                         设置里重置同步空间。"
                    ),
                    Some(intent),
                    deleted_keys,
                ))
            }
        }
    }
}

/// 把一条消息放进重投队列；满了就丢弃并告警。队列条目在合并注销 / 守卫释放时
/// 逐条重投（见 `redeliver_parked`），按到达顺序保留。返回 false = 队列已满、
/// 这条消息被丢弃（调用方负责按票据收口）。
fn push_parked(queue: &mut VecDeque<Parked>, msg: BusMessage, gate_generation: u64) -> bool {
    if queue.len() >= PARKED_MAX {
        tracing::warn!(
            "等着重投的消息太多，丢弃新到的一条 ({}:{})",
            msg.channel,
            msg.chat_id
        );
        return false;
    }
    queue.push_back(Parked::new(msg, gate_generation));
    true
}

#[cfg(test)]
mod tests;
