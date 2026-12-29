//! busy 结算的权威事件源（r10 P1 家族的架构收口）。
//!
//! 桌面端的会话忙碌态此前靠解析 outbound 文本（终态文案/代次过滤）结算——
//! 插队合并、取消、本地命令、状态行误判都会造成悬挂或误结算。运行时的
//! [`TurnObserver::turn_ended`] 覆盖全部退出路径（正常/取消/panic/早退），
//! 这里把它作为权威「turn 已结束」事件推给前端：前端按 client_ref 精确结算
//! busy 归属，文本解析退为展示层。
//!
//! 回调在运行时任务内同步触发（与 [`android_status::TurnStatusObserver`] 同
//! 约束）：只做 emit，不做任何可能阻塞/panic 的工作。

use std::sync::OnceLock;

use tauri::{AppHandle, Emitter, Manager};

use rclaw_runtime::turn::TurnObserver;

static APP: OnceLock<AppHandle> = OnceLock::new();

/// GUI 装配期调用一次；无头期（app 为 None）不装，事件自然缺席。
pub fn attach(app: AppHandle) {
    let _ = APP.set(app);
}

/// 供 [`CompositeObserver`] 组合的观察者：turn_ended → `turn_ended` 事件。
pub struct BusySettleObserver;

impl TurnObserver for BusySettleObserver {
    fn turn_begun(&self, msg: &rclaw_core::BusMessage) {
        if let Some(app) = APP.get() {
            let _ = app.emit(
                "turn_begun",
                serde_json::json!({
                    "channel": msg.channel,
                    "chat_id": msg.chat_id,
                    "client_ref": msg.client_ref(),
                    "is_cron": msg.is_cron_task(),
                }),
            );
        }
    }

    fn session_created(&self, msg: &rclaw_core::BusMessage, record_id: i64) {
        if msg.channel != crate::agent::CHANNEL_DESKTOP {
            return;
        }
        if let (Some(app), Some(client_ref)) = (APP.get(), msg.client_ref()) {
            // 安卓后台可能漏收事件。让下一次包含该行的列表回读也能确认首发。
            let state = app.state::<crate::state::AppState>();
            if let Ok(mut created) = state.created_sessions.lock() {
                created.insert(record_id, client_ref.to_owned());
            }
            let _ = app.emit(
                "turn_session_created",
                serde_json::json!({
                    "chat_id": msg.chat_id,
                    "client_ref": client_ref,
                    "record_id": record_id,
                }),
            );
        }
    }

    fn turn_terminal(
        &self,
        _msg: &rclaw_core::BusMessage,
        _reply: &str,
        _saved: Option<(i64, i64)>,
    ) {
    }

    // 不参与工具事件组装过滤（r11 P2）：让 Composite 沿用 ToolEventObserver 的
    // 通道/GUI 就绪判断。
    fn wants_tool_events(&self, _msg: &rclaw_core::BusMessage) -> bool {
        false
    }

    fn turn_ended(&self, msg: &rclaw_core::BusMessage) {
        if let Some(app) = APP.get() {
            let _ = app.emit(
                "turn_ended",
                serde_json::json!({
                    "channel": msg.channel,
                    "chat_id": msg.chat_id,
                    "client_ref": msg.client_ref(),
                    "is_cron": msg.is_cron_task(),
                }),
            );
        }
    }
}
