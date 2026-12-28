//! 应用共享状态：数据目录 + 运行中 agent 的句柄。
//!
//! 前端经 command 只能拿到句柄的克隆（sender / cron 快照接口），永远拿不到
//! 核心组件本身——「前端只经 command/event 说话」的边界由类型保证。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use rclaw_core::{BusMessage, RuntimeChannelInfo};
use rclaw_runtime::{AgentOptions, AgentToolRuntime, BotRegistry, BotRouter, SessionLifecycle};
use rclaw_store::fs::Layout;
use rclaw_store::memory::MemoryStore;
use rclaw_store::session::SessionStore;
use rclaw_tools::{CronController, ToolRegistry, WebSearchControl};
use tokio::sync::mpsc;

/// agent 启动后可用的进程句柄。
pub struct RunningAgent {
    /// inbound 总线发送端（对话消息 / 斜杠命令都从这里进 agent loop）。
    pub inbound_tx: mpsc::Sender<BusMessage>,
    /// 斜杠命令注册表：`/llmodel`、搜索开关与思考强度选择器共用同一把配置
    /// mutation 锁（跨窗口/跨会话的读改写不会被互相覆盖）。
    pub slash: Arc<rclaw_runtime::SlashRegistry>,
    /// cron 任务表（定时任务面板直接读它，不经模型）。
    pub cron: Arc<CronController>,
    /// 会话存储（多会话列表 / 历史 / 归档直接读它）。
    pub session: SessionStore,
    /// 会话生命周期句柄：删会话时同步清掉 agent loop 里该会话的运行期状态
    /// （usage 锚点、压缩防抖 / 冷却），库与内存一起归零。
    pub session_lifecycle: SessionLifecycle,
    /// 统一分叉入口句柄：桌面「分叉」按钮直连 runtime 的 fork_chat（复制历史 +
    /// 自动文件回滚 + 子会话告知行），与 `/fork` 斜杠命令同一实现。
    pub fork: rclaw_runtime::ForkHandle,
    /// 多 agent 工具运行时（Agent 状态面板读后台执行快照）。
    pub agent_runtime: AgentToolRuntime,
    /// 工具注册表（工具面板的列表与禁能开关）。
    pub tools: Arc<ToolRegistry>,
    /// 存储布局（自进化面板读记忆文件 / 技能目录）。
    pub layout: Layout,
    /// 记忆存储克隆（状态面板的上下文占用估算读 MEMORY.md / USER.md）。
    pub memory: MemoryStore,
    /// agent 选项克隆（上下文窗口 / 历史裁剪参数与运行期压缩同源）。
    pub opts: AgentOptions,
    /// 通道能力克隆（动态上下文注入需要，与 agent loop 一致）。
    pub channels: RuntimeChannelInfo,
    /// web_search 控制克隆（system prompt 重建需要；未配置为 None）。
    pub web_search: Option<Arc<WebSearchControl>>,
    /// 选中的 provider 名。
    pub provider_name: String,
    /// 选中的模型名。
    pub model: Option<String>,
    /// Bot Mode：bot 注册表（花名册 / persona / 编辑后热重载）。
    pub bots: Arc<BotRegistry>,
    /// Bot Mode：交接路由（群聊编排投成员轮）。
    pub bot_router: Arc<BotRouter>,
    /// 可选 provider 名列表（bot 编辑器固定模型用）。
    pub llm_providers: Vec<String>,
    /// 多端同步引擎的句柄（同步没开时是空句柄：没有线程、不碰磁盘）。「多端同步」面板、
    /// 会话的删除 / 改名 / 导入导出、发送前的拉取都经它。
    pub sync: rclaw_sync::SyncEngine,
}

/// 桌面「发送」命令的待投递登记：`send_message` 在 presend（同步预拉取，最多 1.5s）之前
/// 登记一次；用户点「停止」（`cancel` 命令）把该会话当前所有在途发送标记取消。presend
/// 结束后复核：已取消就不把内容交给 runtime——否则 /cancel 早于内容入队时会被「没有正在
/// 运行的任务」吃掉，原消息随后照常发出。
///
/// 用 `(chat_id, token)` 双键：同一会话可能连续发多条，取消只作用于登记时已在途的那些，
/// 之后的新发送不受影响。
/// 单条待投递发送的阶段。取消与提交在同一把锁里争用这一个状态：
/// 取消先赢 → `try_commit` 返回 false；提交先赢 → 取消不再影响本次投递。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingPhase {
    /// 正在准备（presend / 附件落盘 / 落库），可被取消。
    Submitting,
    /// 已决定投递给 runtime：不允许再取消（否则会出现「回执说取消、消息已发出」）。
    Committed,
    /// 已被取消：不会再投递。
    Cancelled,
}

/// 一条待投递发送：阶段 + 取消信号（排队等总线容量时也要能被停止唤醒，A01）。
struct PendingEntry {
    phase: PendingPhase,
    cancel: tokio_util::sync::CancellationToken,
}

#[derive(Default)]
pub struct PendingSends {
    entries: Mutex<HashMap<(String, u64), PendingEntry>>,
    next: AtomicU64,
}

impl PendingSends {
    /// 登记一条待投递发送，返回 token 与取消令牌。
    pub fn begin(&self, chat_id: &str) -> (u64, tokio_util::sync::CancellationToken) {
        let token = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = tokio_util::sync::CancellationToken::new();
        self.entries
            .lock()
            .expect("PendingSends.entries 锁未被毒化")
            .insert(
                (chat_id.to_string(), token),
                PendingEntry {
                    phase: PendingPhase::Submitting,
                    cancel: cancel.clone(),
                },
            );
        (token, cancel)
    }

    /// 取消该会话当前所有**尚未提交**的发送（已提交的不再可取消）。
    pub fn cancel(&self, chat_id: &str) {
        let mut entries = self
            .entries
            .lock()
            .expect("PendingSends.entries 锁未被毒化");
        for ((chat, _), entry) in entries.iter_mut() {
            if chat == chat_id && entry.phase == PendingPhase::Submitting {
                entry.phase = PendingPhase::Cancelled;
                entry.cancel.cancel();
            }
        }
    }

    /// 该 token 是否仍处于可投递阶段（未被取消）。
    pub fn still_wanted(&self, chat_id: &str, token: u64) -> bool {
        !matches!(
            self.entries
                .lock()
                .expect("PendingSends.entries 锁未被毒化")
                .get(&(chat_id.to_string(), token))
                .map(|entry| entry.phase),
            Some(PendingPhase::Cancelled)
        )
    }

    /// 提交点：把 `Submitting` 原子地推进到 `Committed`。返回 false 表示取消已先赢，
    /// 调用方必须放弃投递（A01 的提交/取消互斥）。
    pub fn try_commit(&self, chat_id: &str, token: u64) -> bool {
        let mut entries = self
            .entries
            .lock()
            .expect("PendingSends.entries 锁未被毒化");
        match entries.get_mut(&(chat_id.to_string(), token)) {
            Some(entry) if entry.phase == PendingPhase::Submitting => {
                entry.phase = PendingPhase::Committed;
                true
            }
            _ => false,
        }
    }

    /// 测试用：登记表为空（没有残留 token）。
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries
            .lock()
            .expect("PendingSends.entries 锁未被毒化")
            .is_empty()
    }

    /// 投递结束（成功 / 失败 / 取消）后清理登记，避免无限增长。
    pub fn end(&self, chat_id: &str, token: u64) {
        self.entries
            .lock()
            .expect("PendingSends.entries 锁未被毒化")
            .remove(&(chat_id.to_string(), token));
    }
}

/// Tauri managed state。
/// 排队/即时发送在「点击时」签发的身份票据：出队只消费它，不再按当时状态重签。
#[derive(Debug, Clone)]
pub struct SendTicket {
    pub chat_id: String,
    pub record_id: Option<i64>,
    pub provider: String,
    pub model: String,
    pub revision: u64,
    /// Web 路由的凭据代际；付费为 None。
    pub generation: Option<u64>,
    /// 点击时冻结的完整路由标签（含付费端点摘要）：投递只认这一份。
    pub route_tag: Option<String>,
    /// 点击时冻结的稳定账号指纹（Web 路由）：跨进程重启后用它证明仍是同一账号。
    pub account_fingerprint: Option<String>,
    /// 点击时冻结的客户端 send_id（B06）：预览/确认/提交共用，独立改写即拒绝。
    pub send_id: Option<String>,
    /// 点击时冻结的有序媒体描述（§8.19，R15 P1-09）：path/name/MIME/size/sha256
    /// 的规范 JSON。提交时按实际落盘副本重算并比较，任一项不符即拒绝。
    pub media: Option<String>,
    /// 签票时冻结的提交代次（P0-1）：`web_commit_epoch/{channel}/{chat_id}` 的
    /// 当前值。批删/清空的删除事务会推进它；`create_web_send` 在落库事务内
    /// 核对票面代次仍相等才写入——准入查询与落库之间的删除插窗由此闭合。
    pub commit_epoch: i64,
    pub created_at: i64,
}

pub struct AppState {
    /// 用户数据目录（rclaw.toml + agent/ 都在这里）。
    pub home: PathBuf,
    pub agent: RwLock<Option<RunningAgent>>,
    /// 最近一次 agent 启动失败的错误文案（get_status 暴露给前端，作为事件
    /// 丢失时的兜底——启动失败的 error 事件若被前端错过，界面会永远停在
    /// 「启动中」；轮询状态查询时据此转入错误态）。
    pub start_error: RwLock<Option<String>>,
    /// Bot Mode：进行中的群聊编排登记（group_id → 取消令牌）。
    pub group_runs: crate::groups::GroupRuns,
    /// 桌面发送命令的待投递登记（见 [`PendingSends`]）。
    pub pending_sends: std::sync::Arc<PendingSends>,
    /// 全自动登录窗口（厂商 → 独立 CDP 会话）。
    pub web_login: Arc<crate::web_login::WebLoginSessions>,
    /// 多会话总结与分组删除、同步互斥。
    pub multi_runs: crate::multi_chat::MultiRuns,
    /// Z.ai 人机验证窗口。
    pub web_captcha: crate::web_login::WebCaptchaWindows,
    /// 发送身份票据（点击时签发，出队/提交时消费）。
    pub send_tickets: Mutex<std::collections::HashMap<String, SendTicket>>,
    /// 首发已建行但 chat_list 尚未回读的凭据（session.id → client_ref）。
    pub created_sessions: Mutex<std::collections::HashMap<i64, String>>,
    /// 登录/验证码共用的宿主启动槽（同一时刻只允许一个外部登录窗口）。
    pub web_auth_owner: Mutex<Option<String>>,
}

impl AppState {
    pub fn new(home: PathBuf) -> Self {
        AppState {
            home,
            agent: RwLock::new(None),
            start_error: RwLock::new(None),
            group_runs: crate::groups::GroupRuns::new(),
            pending_sends: std::sync::Arc::new(PendingSends::default()),
            web_login: Arc::new(crate::web_login::WebLoginSessions::default()),
            multi_runs: crate::multi_chat::MultiRuns::default(),
            web_captcha: crate::web_login::WebCaptchaWindows::default(),
            send_tickets: Mutex::new(std::collections::HashMap::new()),
            created_sessions: Mutex::default(),
            web_auth_owner: Mutex::new(None),
        }
    }

    /// 原子占用外部登录槽；已有主人时返回 false。
    pub fn try_claim_web_auth(&self, owner: &str) -> bool {
        let Ok(mut guard) = self.web_auth_owner.lock() else {
            return false;
        };
        if guard.is_some() {
            return false;
        }
        *guard = Some(owner.to_string());
        true
    }

    /// 释放外部登录槽（只释放自己的占用）。
    pub fn release_web_auth(&self, owner: &str) {
        if let Ok(mut guard) = self.web_auth_owner.lock() {
            if guard.as_deref() == Some(owner) {
                *guard = None;
            }
        }
    }

    /// 记录启动失败文案（成功启动时清空）。
    pub fn set_start_error(&self, error: Option<String>) {
        *self
            .start_error
            .write()
            .expect("AppState.start_error 锁未被毒化") = error;
    }

    /// 取 inbound 发送端克隆；agent 未启动时返回错误文案。
    pub fn inbound(&self) -> Result<mpsc::Sender<BusMessage>, String> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| a.inbound_tx.clone())
            .ok_or_else(|| "agent 尚未启动（首运行请先完成配置向导）".to_string())
    }

    /// cron 句柄克隆。
    pub fn cron(&self) -> Option<Arc<CronController>> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| a.cron.clone())
    }

    /// 会话存储克隆。
    pub fn session(&self) -> Option<SessionStore> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| a.session.clone())
    }

    /// 会话生命周期句柄克隆。
    pub fn session_lifecycle(&self) -> Option<SessionLifecycle> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| a.session_lifecycle.clone())
    }

    /// 统一分叉入口句柄克隆。
    pub fn fork(&self) -> Option<rclaw_runtime::ForkHandle> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| a.fork.clone())
    }

    /// 多 agent 运行时句柄克隆。
    pub fn agent_runtime(&self) -> Option<AgentToolRuntime> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| a.agent_runtime.clone())
    }

    /// 工具注册表克隆。
    pub fn tools(&self) -> Option<Arc<ToolRegistry>> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| a.tools.clone())
    }

    /// 存储布局克隆。
    pub fn layout(&self) -> Option<Layout> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| a.layout.clone())
    }

    /// 上下文占用估算所需的输入克隆（memory / opts / channels / web_search）。
    pub fn usage_inputs(
        &self,
    ) -> Option<(
        MemoryStore,
        AgentOptions,
        RuntimeChannelInfo,
        Option<Arc<WebSearchControl>>,
    )> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| {
                (
                    a.memory.clone(),
                    a.opts.clone(),
                    a.channels.clone(),
                    a.web_search.clone(),
                )
            })
    }

    /// (provider 名, 模型名)。读 live 配置而不是启动快照：`/llmodel` 跨 provider
    /// 切换后，状态条与思考强度选择器必须立即看到新身份。
    pub fn provider_summary(&self) -> Option<(String, Option<String>)> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|agent| match agent.slash.live_provider_summary() {
                Some((provider, model)) => (provider, Some(model)),
                None => (agent.provider_name.clone(), agent.model.clone()),
            })
    }

    /// 共享的斜杠命令/配置事务句柄（思考强度选择器与 `/llmodel` 共用锁）。
    pub fn slash(&self) -> Option<Arc<rclaw_runtime::SlashRegistry>> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|agent| agent.slash.clone())
    }

    /// Bot Mode：bot 注册表 + 交接路由 + provider 名列表。
    pub fn bot_components(&self) -> Option<(Arc<BotRegistry>, Arc<BotRouter>, Vec<String>)> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| {
                (
                    a.bots.clone(),
                    a.bot_router.clone(),
                    a.llm_providers.clone(),
                )
            })
    }

    /// web_search 控制克隆（bot 注册表热重载重建提示用）。
    pub fn web_search(&self) -> Option<Arc<WebSearchControl>> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .and_then(|a| a.web_search.clone())
    }

    /// 多端同步引擎句柄克隆；agent 未启动时为 `None`。
    pub fn sync(&self) -> Option<rclaw_sync::SyncEngine> {
        self.agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .as_ref()
            .map(|a| a.sync.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::PendingSends;

    #[test]
    fn pending_sends_cancel_is_per_chat_and_new_sends_survive() {
        let pending = PendingSends::default();
        let (a, _token_a) = pending.begin("c1");
        let (b, _token_b) = pending.begin("c1");
        let (other, _token_other) = pending.begin("c2");
        assert!(pending.still_wanted("c1", a));
        assert!(pending.still_wanted("c1", b));

        pending.cancel("c1");
        assert!(!pending.still_wanted("c1", a));
        assert!(!pending.still_wanted("c1", b));
        assert!(pending.still_wanted("c2", other), "其它会话不受影响");

        // 取消之后的新发送不受影响（token 单调，不复用旧条目）。
        let (c, _token_c) = pending.begin("c1");
        assert!(pending.still_wanted("c1", c));

        pending.end("c1", a);
        pending.end("c1", b);
        pending.end("c1", c);
        pending.end("c2", other);
        assert!(pending.is_empty(), "end 必须同时清 active 与 cancelled");
        // 清理后再登记同名会话：不会被旧取消状态误伤。
        let (d, _token_d) = pending.begin("c1");
        assert!(pending.still_wanted("c1", d));
        pending.end("c1", d);
        assert!(pending.is_empty());
    }
}
