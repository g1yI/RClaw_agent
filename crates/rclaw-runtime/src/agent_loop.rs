//! Agent 主循环（路由器）。
//!
//! 旧模型是「单 turn 串行」：`pop inbound → handle_turn(msg).await → 下一条`，长 turn 期间
//! 无法处理新输入、无法中断正在执行的 skill / tool。
//!
//! 现在改成路由器：`pop inbound → TurnManager::route(message)`。真正的 LLM / tool 执行、
//! `/cancel` 中断、插队注入全部下沉到 [`crate::turn::TurnManager`]（每会话一个活动 turn 任务）。
//! 全局 loop 永远不被长 turn 卡住，可以持续处理 CLI / 微信 / cron / heartbeat 的新消息。
//!
//! 详见 [`crate::turn`] 模块注释。
//!
//! 流程要点（落在 [`crate::turn`] 模块）：
//! pop inbound → `TurnManager::route(msg)`：
//!   - `/cancel`：取消当前会话 running turn，或回送「无任务」提示；
//!   - 已有活动 turn：把新输入作为插队事件投递（下一个协议安全点处理）；
//!   - 无活动 turn：为该会话启动新 turn 任务（ReAct：调 LLM → 必要时执行工具 → 最终回复）。

use std::sync::Arc;

use tokio::sync::mpsc;

use rclaw_core::BusMessage;
use rclaw_llm::Provider;
use rclaw_store::fs::Layout;
use rclaw_store::memory::MemoryStore;
use rclaw_store::session::SessionStore;
use rclaw_tools::ToolRegistry;

use crate::options::AgentOptions;
use crate::slash::SlashRegistry;
use crate::turn::{
    CleanupGuard, ForkChatOutcome, MergeGuard, SyncControl, TurnManager, TurnObserver,
};

/// agent 主循环：持有 [`TurnManager`]，循环把 inbound 消息路由出去。
pub struct AgentLoop {
    turn_mgr: Arc<TurnManager>,
    inbound_rx: mpsc::Receiver<BusMessage>,
}

impl AgentLoop {
    /// 构造主循环。参数集合与改造前完全一致，便于 `main.rs` 无感替换；
    /// 内部把它们组装成一个共享的 [`TurnManager`]。
    /// `bots` / `bot_router` 为 Bot Mode 组件（ADR-0006），由 bootstrap 装配后传入。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn Provider>,
        review_provider: Option<Arc<dyn Provider>>,
        session: SessionStore,
        memory: MemoryStore,
        layout: Layout,
        tools: Arc<ToolRegistry>,
        opts: AgentOptions,
        inbound_rx: mpsc::Receiver<BusMessage>,
        outbound_tx: mpsc::Sender<BusMessage>,
        slash: Option<Arc<SlashRegistry>>,
        channels: rclaw_core::RuntimeChannelInfo,
        bots: Arc<crate::bots::BotRegistry>,
        bot_router: Option<Arc<crate::bots::BotRouter>>,
    ) -> Self {
        let turn_mgr = Arc::new(TurnManager::new(
            provider,
            review_provider,
            session,
            memory,
            layout,
            tools,
            opts,
            outbound_tx,
            slash,
            channels,
            bots,
            bot_router,
        ));
        AgentLoop {
            turn_mgr,
            inbound_rx,
        }
    }

    /// 会话生命周期句柄（在 `run()` 之前取走、可跨任务持有）：宿主在 agent loop 之外
    /// 直接删库里的会话后，用它把该会话的运行期状态一并清掉。
    pub fn session_lifecycle(&self) -> SessionLifecycle {
        SessionLifecycle {
            turn_mgr: self.turn_mgr.clone(),
        }
    }

    /// 分叉句柄（在 `run()` 之前取走、可跨任务持有）：宿主桌面命令直连统一的分叉
    /// 入口（复制历史 + 自动文件回滚 + 子会话告知行），与 `/fork` 斜杠命令同一实现。
    pub fn fork_handle(&self) -> ForkHandle {
        ForkHandle {
            turn_mgr: self.turn_mgr.clone(),
        }
    }

    /// 安装 turn 生命周期观察者（在 `run()` 之前调用；见 [`TurnObserver`]）。
    /// 每个 loop 只接受一次，重复安装返回 false。
    pub fn set_turn_observer(&self, observer: Arc<dyn TurnObserver>) -> bool {
        self.turn_mgr.set_turn_observer(observer)
    }

    /// 装入多端同步的控制入口（在 `run()` 之前调用；见 [`SyncControl`]）：`/sync`、带范围
    /// 的 `/clear`、turn 结束时的发布通知都经它。每个 loop 只接受一次，重复安装返回 false。
    pub fn set_sync_control(&self, sync: Arc<dyn SyncControl>) -> bool {
        self.turn_mgr.set_sync_control(sync)
    }

    /// 运行主循环：收到一条 inbound 就交给 [`TurnManager::route`]，直到 inbound 关闭。
    ///
    /// `route` 自身不阻塞在长 turn 上（turn 在独立任务里跑），因此 loop 能持续路由新消息。
    pub async fn run(mut self) {
        tracing::info!("Agent loop 已启动（路由模式）");
        while let Some(msg) = self.inbound_rx.recv().await {
            self.turn_mgr.route(msg).await;
        }
        tracing::info!("Agent loop 退出");
    }
}

/// 会话生命周期句柄：对 [`TurnManager`] 的薄封装，只暴露宿主删会话时需要的那两个入口，
/// 不把核心组件本身交给前端 / 宿主层。
#[derive(Clone)]
pub struct SessionLifecycle {
    turn_mgr: Arc<TurnManager>,
}

/// 分叉句柄：对 [`TurnManager`] 的薄封装，只暴露宿主桌面命令需要的统一分叉入口，
/// 不把核心组件本身交给前端 / 宿主层（与 [`SessionLifecycle`] 同一模式）。
#[derive(Clone)]
pub struct ForkHandle {
    turn_mgr: Arc<TurnManager>,
}

impl ForkHandle {
    /// 统一分叉入口：复制可见历史前缀到新会话 + 自动回滚锚点之后的 checkpointed
    /// 文件写入 + 往子会话写「分叉告知」行。持静默门：任务运行中 / 后台 review 时拒绝。
    pub async fn fork_chat(
        &self,
        channel: &str,
        chat_id: &str,
        anchor_message_id: i64,
    ) -> Result<ForkChatOutcome, String> {
        self.turn_mgr
            .fork_chat(channel, chat_id, anchor_message_id)
            .await
    }
}

impl SessionLifecycle {
    #[cfg(test)]
    pub(crate) fn for_tests(turn_mgr: Arc<TurnManager>) -> Self {
        Self { turn_mgr }
    }

    /// 某会话此刻是否还有活动 turn（见 [`TurnManager::is_session_busy`]）：宿主删会话前
    /// 先问一句，正在跑的会话拒绝删除，让用户先 `/cancel` 或等它结束。
    pub fn is_session_busy(&self, channel: &str, chat_id: &str) -> bool {
        self.turn_mgr.is_session_busy(channel, chat_id)
    }

    /// Web 持久提交的准入询问（P0-1，见 [`TurnManager::web_commit_admissible`]）：
    /// 按提交的实际行绑定判定删除登记，命中即不得建行/落正文。
    pub fn web_commit_admissible(&self, channel: &str, chat_id: &str, bound: Option<i64>) -> bool {
        self.turn_mgr.web_commit_admissible(channel, chat_id, bound)
    }

    /// 清掉某会话的运行期状态（见 [`TurnManager::forget_session`]）。
    pub fn forget_session(&self, channel: &str, chat_id: &str) {
        self.turn_mgr.forget_session(channel, chat_id);
    }

    /// 同键新身份入口打开未绑定首发门（并清除「未知被删行」登记，见
    /// [`TurnManager::revive_session`]）。返回是否真的开门（清理占位中的
    /// 键返回 false）。
    pub fn revive_session(&self, channel: &str, chat_id: &str) -> bool {
        self.turn_mgr.revive_session(channel, chat_id)
    }

    /// 同 [`Self::revive_session`]，清理占位中时登记延迟重开（不要求行存活；
    /// 出厂重置删掉私聊行后允许新交接开启空白私聊）。
    pub fn revive_session_or_defer(&self, channel: &str, chat_id: &str) -> bool {
        self.turn_mgr.revive_session_or_defer(channel, chat_id)
    }

    /// 桌面 revive（三段式行身份核验，见
    /// [`TurnManager::revive_session_desktop`]）。
    pub async fn revive_session_desktop(
        &self,
        channel: &str,
        chat_id: &str,
        expected_row: Option<i64>,
    ) -> bool {
        self.turn_mgr
            .revive_session_desktop(channel, chat_id, expected_row)
            .await
    }

    /// 会话确认删除：运行期缓存 + 行域登记 + 未绑定首发门（见
    /// [`TurnManager::forget_session_deleted`]）。仅确认删除的调用点使用；
    /// 普通合入的缓存失效走 [`Self::forget_session`]。
    pub fn forget_session_deleted(
        &self,
        channel: &str,
        chat_id: &str,
        deleted_row: Option<i64>,
    ) -> (Option<Option<i64>>, bool, u64) {
        self.turn_mgr
            .forget_session_deleted(channel, chat_id, deleted_row, true)
    }

    /// 只登记行域删除（不动缓存、不关首发门）：批量级联发现同键换代时用——
    /// 旧行身份照样入账拦住绑定旧行的消息，但换代新记录的运行期缓存保留。
    pub fn mark_session_deleted(
        &self,
        channel: &str,
        chat_id: &str,
        deleted_row: Option<i64>,
        block_unbound: bool,
    ) {
        self.turn_mgr
            .mark_session_deleted(channel, chat_id, deleted_row, block_unbound);
    }

    /// 确证同键换代后推进无绑定门代（见
    /// [`TurnManager::bump_unbound_gate_generation`]）：门全程未关的换代
    /// 没有「关→开」转换，靠它让旧停放的未绑定条目在重投比对中失效。
    pub fn bump_unbound_gate_generation(&self, channel: &str, chat_id: &str) {
        self.turn_mgr.bump_unbound_gate_generation(channel, chat_id);
    }

    /// 单删预登记的失败可撤销变体（见
    /// [`TurnManager::mark_session_deleted_undoable`]）：返回
    /// (mark 原子返回值, 本次是否作废过延迟申请, 本次是否移除了无条件延迟开门申请)。
    pub fn mark_session_deleted_undoable(
        &self,
        channel: &str,
        chat_id: &str,
        deleted_row: Option<i64>,
        block_unbound: bool,
    ) -> ((Option<Option<i64>>, bool, u64), bool, bool) {
        self.turn_mgr
            .mark_session_deleted_undoable(channel, chat_id, deleted_row, block_unbound)
    }

    /// 按快照恢复登记状态并撤销一次已作废的延迟申请（见
    /// [`TurnManager::restore_deleted_mark_with_deferred`]）。
    pub fn restore_deleted_mark_with_deferred(
        &self,
        channel: &str,
        chat_id: &str,
        snapshot: (Option<Option<i64>>, bool, u64),
        revoked_deferred: bool,
        revoked_deferred_free: bool,
    ) -> bool {
        self.turn_mgr.restore_deleted_mark_with_deferred(
            channel,
            chat_id,
            snapshot,
            revoked_deferred,
            revoked_deferred_free,
        )
    }

    /// 撤销一次删除登记（删除事务失败回滚用，见
    /// [`TurnManager::clear_session_deleted`]）。
    pub fn clear_session_deleted(&self, channel: &str, chat_id: &str) {
        self.turn_mgr.clear_session_deleted(channel, chat_id);
    }

    /// 登记前快照（见 [`TurnManager::deleted_mark_snapshot`]）。
    pub fn deleted_mark_snapshot(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> (Option<Option<i64>>, bool, u64) {
        self.turn_mgr.deleted_mark_snapshot(channel, chat_id)
    }

    /// 按快照恢复登记状态（见 [`TurnManager::restore_deleted_mark`]）。
    pub fn restore_deleted_mark(
        &self,
        channel: &str,
        chat_id: &str,
        snapshot: (Option<Option<i64>>, bool, u64),
    ) {
        self.turn_mgr
            .restore_deleted_mark(channel, chat_id, snapshot);
    }

    /// 删除会话（含同步远端删除）时一并失效会话级模型缓存。
    pub fn invalidate_model_selection(&self, channel: &str, chat: &str) {
        self.turn_mgr.invalidate_model_selection(channel, chat);
    }

    pub fn forget_session_model(&self, channel: &str, chat_id: &str) {
        self.turn_mgr.forget_session_model(channel, chat_id);
    }

    // ---- 多端同步用的入口（docs/multi-device-sync.md §7.3）----

    /// 占住一个会话做合入（见 [`TurnManager::begin_merge`]）：会话上没有会改历史的活动
    /// turn 时登记并返回守卫，守卫释放即注销；登记期间这个会话上不会启动会改历史的 turn。
    pub fn begin_merge(&self, channel: &str, chat_id: &str) -> Option<MergeGuard> {
        self.turn_mgr.begin_merge(channel, chat_id)
    }

    /// 批量清理占住一个会话（见 [`TurnManager::begin_cleanup`]）：与合入同一套登记，
    /// 但任意活动 turn（含 cron）都算忙，登记期间连 cron 也不放行。
    pub fn begin_cleanup(&self, channel: &str, chat_id: &str) -> Option<CleanupGuard> {
        self.turn_mgr.begin_cleanup(channel, chat_id)
    }

    /// 会话上是否有会改历史的活动 turn（见 [`TurnManager::is_history_busy`]）。与
    /// [`Self::is_session_busy`] 的区别：定时任务的轮次不读写会话历史，不算。
    pub fn is_history_busy(&self, channel: &str, chat_id: &str) -> bool {
        self.turn_mgr.is_history_busy(channel, chat_id)
    }

    /// turn 已经运行了至少 `at_least` 的会话（见 [`TurnManager::long_running_sessions`]）。
    pub fn long_running_sessions(&self, at_least: std::time::Duration) -> Vec<(String, String)> {
        self.turn_mgr.long_running_sessions(at_least)
    }

    /// 在没有任何 turn、后台 review 运行时执行 `f`（见 [`TurnManager::when_quiet`]）；现在
    /// 不空闲就不执行，返回 false。
    pub fn when_quiet(&self, f: &mut dyn FnMut()) -> bool {
        self.turn_mgr.when_quiet(f)
    }
}
