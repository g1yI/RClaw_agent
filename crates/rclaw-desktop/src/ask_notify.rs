//! ask_user 安卓通知（docs/ask-user-design.md v3 §6）：
//! - 登记 Pending 事件 → 前台门闸（`app_foreground`）过滤后发通知；
//! - Settled 事件 → 撤销对应通知；
//! - 退后台（`nativeSetForeground(false)`）→ 补发所有仍 pending 的通知；
//! - runtime 装配（桥启动）→ 清理进程死亡残留。
//!
//! 桌面（非安卓）平台全链 no-op（Windows 通知不在本期范围）。
//! 通知正文为通用文案，不回显题面（锁屏不泄露）。

#[cfg(target_os = "android")]
use std::collections::HashMap;
#[cfg(target_os = "android")]
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

/// 待通知登记表：question_id → (title, body)。退后台补发时用。
/// 惰性初始化（P1-15：`Mutex<Option<_>>` 从未写入 Some 会让所有路径静默早退）。
/// R3-P0-01：默认散列器的 `HashMap::new()` 不能在 static 初始化器里求值
/// （安卓目标 E0015），必须套 LazyLock；Windows 目标因 cfg 裁掉本行暴露不出该错。
#[cfg(target_os = "android")]
static PENDING_NOTIFY: LazyLock<Mutex<HashMap<String, (String, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 桥启动时调用：清理进程死亡残留的 ask_user 通知，并**清空登记表**
/// （codex r2 P2-03：runtime 被替换后旧 question_id 留表会让退后台补发
/// 复活已不存在的问题、且永远等不到 Settled 撤销）。
pub fn cancel_all() {
    #[cfg(target_os = "android")]
    {
        let mut pending = match PENDING_NOTIFY.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        pending.clear();
        if let Err(error) = rclaw_android::cancel_all_ask_user_notifications() {
            tracing::debug!("ask_user 通知残留清理失败: {error:#}");
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        // 桌面无通知面。
    }
}

/// 事件流丢包（broadcast Lagged）后的对账：以 pending_list 快照重建登记表——
/// 快照之外的条目（已收口/丢失事件）撤通知、快照之内的补登记（codex r2 P2-03）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn resync(items: &[Value]) {
    #[cfg(target_os = "android")]
    {
        let mut pending = match PENDING_NOTIFY.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        let mut fresh: HashMap<String, (String, String)> = HashMap::new();
        for item in items {
            let Some(question_id) = item.get("question_id").and_then(Value::as_str) else {
                continue;
            };
            let chat_id = item
                .get("chat_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            fresh.insert(
                question_id.to_string(),
                (
                    "RClaw 会话等待你的确认".to_string(),
                    format!("会话 {chat_id} 有一项提问待应答，请打开应用查看"),
                ),
            );
        }
        // 已从表里消失（快照外）的问题：撤销残留通知。
        for question_id in pending.keys() {
            if !fresh.contains_key(question_id) {
                if let Err(error) = rclaw_android::cancel_ask_user_notification(question_id) {
                    tracing::debug!("ask_user 对账撤销失败: {error:#}");
                }
            }
        }
        *pending = fresh;
        // 前台不打扰；退后台由 on_foreground 按表补发。
        // R3-P1-01：整个对账共用上面这一次加锁——表已在临界区内被替换成 fresh，
        // 直接迭代 `pending` 即可；再取一次锁会同 Mutex 重入死锁，卡死事件桥。
        if !rclaw_android::app_foreground() {
            for (question_id, (title, body)) in pending.iter() {
                if let Err(error) = rclaw_android::notify_ask_user(question_id, title, body) {
                    tracing::debug!("ask_user 对账补发失败: {error:#}");
                }
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = items;
    }
}

/// 处理一条 ask_user 事件（ask_events 广播 → 桥转发前调用）。
pub fn handle_event(payload: &Value) {
    #[cfg(target_os = "android")]
    {
        let kind = payload.get("kind").and_then(Value::as_str);
        match kind {
            Some("pending") => {
                let Some(question_id) = payload.get("question_id").and_then(Value::as_str) else {
                    return;
                };
                let chat_id = payload
                    .get("chat_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let title = "RClaw 会话等待你的确认";
                let body = format!("会话 {chat_id} 有一项提问待应答，请打开应用查看");
                let mut pending = match PENDING_NOTIFY.lock() {
                    Ok(guard) => guard,
                    Err(poison) => poison.into_inner(),
                };
                // 登记后才按前台门闸发（登记表同时承担退后台补发的数据源）。
                let already_notified = pending.contains_key(question_id);
                pending.insert(question_id.to_string(), (title.to_string(), body.clone()));
                if !already_notified && !rclaw_android::app_foreground() {
                    if let Err(error) = rclaw_android::notify_ask_user(question_id, title, &body) {
                        tracing::debug!("ask_user 通知发送失败: {error:#}");
                    }
                }
            }
            Some("settled") => {
                let Some(question_id) = payload.get("question_id").and_then(Value::as_str) else {
                    return;
                };
                {
                    let mut pending = match PENDING_NOTIFY.lock() {
                        Ok(guard) => guard,
                        Err(poison) => poison.into_inner(),
                    };
                    pending.remove(question_id);
                }
                if let Err(error) = rclaw_android::cancel_ask_user_notification(question_id) {
                    tracing::debug!("ask_user 通知撤销失败: {error:#}");
                }
            }
            _ => {}
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = payload;
    }
}

/// 前后台切换（`nativeSetForeground`）：离开前台时补发所有仍 pending 的通知；
/// 回到前台不撤（通知由 Settled 撤销，autoCancel 由点开消化）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn on_foreground(foreground: bool) {
    #[cfg(target_os = "android")]
    {
        if foreground {
            return;
        }
        let pending = match PENDING_NOTIFY.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        for (question_id, (title, body)) in pending.iter() {
            if let Err(error) = rclaw_android::notify_ask_user(question_id, title, body) {
                tracing::debug!("ask_user 退后台补发失败: {error:#}");
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = foreground;
    }
}
