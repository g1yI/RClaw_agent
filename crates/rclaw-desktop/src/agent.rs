//! agent loop 装配与前端事件桥。
//!
//! 桌面版是一个「虚拟通道」（channel="desktop"）：inbound 由 Tauri command 写入
//! 总线，outbound 经 Tauri 事件推给 Webview。流式安全语义与 CLI 一致——SSE 片段
//! 在完成闸门通过前不外发，GUI 只展示 outbound 已有的状态消息（工作中 / 工具
//! 调用进度），不暴露未过闸门的原始片段。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use serde::Serialize;
use tauri::{Emitter, Manager};
use tokio::sync::mpsc;

use rclaw_core::{BusMessage, ChannelCaps, RuntimeChannelInfo, ToolAccess};
use rclaw_runtime::{AgentLoop, CronService, Heartbeat};

#[cfg(not(all(target_os = "android", feature = "apk-host")))]
use crate::home;
use crate::state::{AppState, RunningAgent};

/// 桌面虚拟通道名（非 CHANNEL_CLI：保证最终回复走 outbound 而非 stdout）。
pub const CHANNEL_DESKTOP: &str = "desktop";

/// 前端事件载荷（`bus` 事件）。
#[derive(Debug, Clone, Serialize)]
pub struct BusPayload {
    pub channel: String,
    pub chat_id: String,
    pub content: String,
    /// 中间过程消息（工具轮 text / 思考流式增量）：前端据此不解除会话忙碌态、
    /// 思考块做流式合并。
    pub intermediate: bool,
    /// 提交关联标识（可能为 None）：拒绝回执据此由前端结算到对应提交。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ref: Option<String>,
    /// 消息未能落库（「未保存」标记）与幂等重试键/角色（user/assistant）。
    #[serde(default)]
    pub persist_failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persist_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persist_role: Option<String>,
}

/// 前端事件载荷（`agent` 生命周期事件）。
#[derive(Debug, Clone, Serialize)]
pub struct AgentEvent {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 启动装配串行化：并发 `start_agent` 只允许一轮真正装配（第二路等锁后看到
/// 已就绪直接返回），避免双开 gbrain 引擎或失败方 release 掉成功方的句柄。
static START_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 装配并启动完整 agent loop；完成事件经 `agent` 事件通知前端。
///
/// 每进程只调用一次（启动时配置存在，或向导完成后）。
pub async fn start_agent(app: tauri::AppHandle, home: PathBuf) -> Result<(), String> {
    let _start_guard = START_LOCK.lock().await;
    {
        let started = app
            .state::<AppState>()
            .agent
            .read()
            .expect("AppState.agent 锁未被毒化")
            .is_some();
        if started {
            return Ok(());
        }
    }

    let _ = app.emit(
        "agent",
        AgentEvent {
            state: "starting".into(),
            error: None,
        },
    );

    let result = start_agent_inner(&app, home).await;
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    if let Err(error) = &result {
        crate::android_boot_log(&format!("start_agent 失败: {error}"));
    }
    // 启动结果同步进 AppState：前端轮询 get_status 时兜底（事件可能在
    // 监听器就绪前发出而被错过，轮询是唯一可靠的恢复通道）。
    app.state::<AppState>()
        .set_start_error(result.as_ref().err().cloned());
    match result {
        Ok(()) => {
            // 子 agent 执行直播桥（桌面与 APK 共用；APK 的 GUI 采用共享运行时同样从这里
            // 接上）。本函数对已启动的 agent 早返回，所以每进程只起一次。
            if let Some(runtime) = app.state::<AppState>().agent_runtime() {
                tauri::async_runtime::spawn(crate::exec_events::run_bridge(app.clone(), runtime));
            }
            let _ = app.emit(
                "agent",
                AgentEvent {
                    state: "ready".into(),
                    error: None,
                },
            );
            Ok(())
        }
        Err(e) => {
            tracing::error!("agent 启动失败: {e}");
            let _ = app.emit(
                "agent",
                AgentEvent {
                    state: "error".into(),
                    error: Some(e.clone()),
                },
            );
            Err(e)
        }
    }
}

/// ask_user 事件桥（docs/ask-user-design.md v3 §3）：runtime 广播 → Webview
/// `ask-user` 事件；安卓端在同一事件流上按前台门闸发/撤通知（ask_notify 按平台门控）。
/// 桥随装配启动一次（每个 runtime 恰好一个消费者：桌面 start_agent_inner 或
/// APK GUI 接管路径）；启动前先清理进程死亡残留的通知。
///
/// 全平台编译：桌面与 APK 宿主两处装配都调用它（P0-01：不得按目标裁剪）。
fn spawn_ask_event_bridge(app: &tauri::AppHandle, runtime: &rclaw_runtime::AgentToolRuntime) {
    crate::ask_notify::cancel_all();
    let mut rx = runtime.subscribe_ask_events();
    let ask_runtime = runtime.clone();
    let ask_app = app.clone();
    tauri::async_runtime::spawn(async move {
        // R3-P2-02：订阅完成后先推一次完整快照——runtime 新装配/接管时 UI 可能
        // 常驻前台且不会重拉（此前只有挂载/回前台两个拉取时机），由此补齐装配
        // 期已存在的 pending；通知登记表按同一份快照对账（桌面 no-op）。
        // R4-P2-02：记录本次对账的 seq——此后「seq ≤ 对账 seq」的事件已被快照
        // 体现（注册表侧表变更与序号同锁对齐），不得再驱动原生通知：否则丢包
        // 后滞后入队的旧事件会为空快照补发/撤销一轮通知。
        let mut reconciled_seq = emit_ask_snapshot(&ask_app, &ask_runtime);
        loop {
            match rx.recv().await {
                Ok(event) => {
                    // R4-P2-02：对账前的旧事件只推 UI（UI 有快照序号门自行拦截），
                    // 不驱动通知。
                    let fresh = event_seq(&event) > reconciled_seq;
                    if fresh {
                        crate::ask_notify::handle_event(
                            &serde_json::to_value(&event).unwrap_or_default(),
                        );
                    }
                    let payload = serde_json::to_value(&event).unwrap_or_default();
                    if let Err(error) = ask_app.emit("ask-user", payload) {
                        tracing::debug!("ask_user 事件推送失败: {error}");
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    // R3-P2-02：丢包对账——完整快照连同 seq 直接推给 UI（替换式
                    // 合并重建卡片与徽标；常驻前台不再错过提问），通知登记表按
                    // 同一份快照对账（codex r2 P2-03：丢掉的 Settled 若不撤通知，
                    // 退后台补发会复活已收口的问题）。对账 seq 推进后，滞后入队
                    // 的旧事件不再驱动通知（R4-P2-02）。
                    tracing::warn!("ask_user 事件接收落后 {n} 条，推快照对账");
                    reconciled_seq = emit_ask_snapshot(&ask_app, &ask_runtime);
                }
                Err(_) => break, // 发送端已 drop（runtime 退出）
            }
        }
    });
}

/// 事件携带的注册表序号（Pending/Settled 都有；桥对账门用）。
fn event_seq(event: &rclaw_runtime::agent_tools::AskUserEvent) -> u64 {
    match event {
        rclaw_runtime::agent_tools::AskUserEvent::Pending { seq, .. }
        | rclaw_runtime::agent_tools::AskUserEvent::Settled { seq, .. } => *seq,
    }
}

/// 拉一次 pending 快照：通知登记表对账 + 把 `{kind:"snapshot", seq, items}`
/// 推给 Webview（UI 按 mergeAskSnapshot 替换式合并；R3-P2-02）。返回对账
/// seq（R4-P2-02：桥用它做通知侧的事故门）。
fn emit_ask_snapshot(app: &tauri::AppHandle, runtime: &rclaw_runtime::AgentToolRuntime) -> u64 {
    let snapshot = runtime.ask_pending_list();
    let empty = Vec::new();
    let items = snapshot
        .get("items")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or(empty);
    crate::ask_notify::resync(&items);
    let seq = snapshot
        .get("seq")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let payload = serde_json::json!({
        "kind": "snapshot",
        "seq": seq,
        "items": items,
    });
    if let Err(error) = app.emit("ask-user", payload) {
        tracing::debug!("ask_user 快照推送失败: {error}");
    }
    seq
}

// 桌面（非 APK 宿主）的启动装配。APK 宿主的同名函数在
// `assemble_apk_agent` 一侧（P0-01：该 cfg 必须回到本函数——插入桥定义时
// 曾被抢走，导致 android+apk-host 目标下两个 start_agent_inner 同时编译）。
#[cfg(not(all(target_os = "android", feature = "apk-host")))]
async fn start_agent_inner(app: &tauri::AppHandle, home: PathBuf) -> Result<(), String> {
    // 工具工作区外访问的弹窗确认钩子（进程级只装一次；完全访问模式下消息直接
    // 带 Unrestricted，不会走到该钩子）。
    install_permission_hook(app.clone());
    install_command_confirm_hook(app.clone());
    install_session_access_hook(app.clone());

    // 配置：从用户数据目录加载；agent 存储固定在数据目录下（与 CWD 解耦）。
    // 启动装配入口：迁移 CAS 写盘前先做与装配期一致的 web_search 语义校验。
    let mut cfg = rclaw_cli::config::Config::load_from_dir_for_startup(&home)
        .map_err(|e| format!("加载配置失败: {e}"))?;
    cfg.agent.base_dir = home.join("agent").to_string_lossy().to_string();

    let layout =
        rclaw_cli::bootstrap::prepare_storage(&cfg).map_err(|e| format!("初始化存储失败: {e}"))?;
    // tracing 全局订阅者每进程只能设置一次；启动路径（配置存在）与向导路径互斥，
    // 恰好各调用一次。再次调用返回 Err 但不影响已初始化的订阅者。
    let _ = rclaw_cli::logging::init_tracing(&cfg.log, &layout.logs_dir);

    // 进程内 gbrain（Windows 与 APK 同语义）：配置了 [mcp.servers.gbrain] 就直连
    // 内嵌引擎，不 spawn 外部进程；成功时该条目从 MCP 表摘除。
    #[cfg(windows)]
    let gbrain = match crate::gbrain_host::prepare(&mut cfg, &home, &layout.base) {
        Ok(gbrain) => gbrain,
        Err(e) => {
            // 可选增强：锁中毒等异常只告警跳过，不阻断聊天与其它 MCP；
            // 顺手释放可能残留的旧句柄与注入环境，与装配失败路径一致。
            tracing::error!("gbrain 准备失败，已跳过: {e}");
            crate::gbrain_host::release();
            None
        }
    };

    // 桌面虚拟通道能力：working_status / intermediate_output 让「工作中 / 工具调用
    // 进度」状态消息出站；media 打开媒体 marker 通路（附件经 media_message 注入）。
    let media_dir = layout.base.join("media");
    let channel_info = RuntimeChannelInfo {
        media_dir: Some(media_dir.to_string_lossy().replace('\\', "/")),
        channels: vec![ChannelCaps {
            name: CHANNEL_DESKTOP.into(),
            media: true,
            working_status: true,
            intermediate_output: true,
            reasoning_stream: true,
        }],
    };

    // 核心组件与 CLI 同一装配路径；/llmodel 持久化写回数据目录的 rclaw.toml。
    // CDP 浏览器（桌面）：拟人化 browser_* 工具面（协议与安卓共用，见
    // rclaw_tools::cdp_browser；CLI/Termux 不注册，无浏览器工具）。截图落工作区 browser/。
    // transport 经 commands::browser_transport_or_init 单源获取：装配重试时
    // 命令层（「打开浏览器」）与工具注册始终同一实例。
    let browser_transport = crate::commands::browser_transport_or_init(layout.base.join("browser"));
    let core_result = rclaw_cli::bootstrap::assemble_core_with(
        &cfg,
        &layout,
        &channel_info,
        false,
        home::config_path(&home),
        |tools| {
            #[cfg(windows)]
            if let Some(gbrain) = gbrain.as_ref() {
                let added = gbrain
                    .tools
                    .extend_registry_with_timeout(tools, gbrain.call_timeout);
                tracing::info!(added, "桌面已注册进程内 gbrain 工具");
            }
            rclaw_tools::cdp_browser::register(tools, browser_transport);
        },
    )
    .await;
    let core = match core_result {
        Ok(core) => core,
        Err(e) => {
            crate::android_boot_log(&format!("stage7 assemble_core 失败: {e}"));
            // 装配失败可能发生在 gbrain 打开之后：先放开调用方句柄，再释放槽与环境
            // （槽里的 Arc 只是少一个引用时引擎仍活，此时清环境会与其运行期读取冲突）。
            #[cfg(windows)]
            {
                drop(gbrain);
                crate::gbrain_host::release();
            }
            return Err(format!("装配核心组件失败: {e}"));
        }
    };

    // 应用用户禁用工具偏好（桌面工具面板开关的持久化）。
    for name in read_disabled_tools(&home) {
        core.tools.set_enabled(&name, false);
    }
    // 会话的自定义标题现在存在库里（跟着会话同步）：旧版本存在偏好文件里的搬一次。
    migrate_chat_titles(&home, &core.session).await;

    let (inbound_tx, inbound_rx) = mpsc::channel::<BusMessage>(64);
    let (outbound_tx, outbound_rx) = mpsc::channel::<BusMessage>(64);

    // Bot Mode（ADR-0006）：inbound 总线就绪后装配 BotRouter，回填给 message_agent 工具。
    let bot_router = Arc::new(rclaw_runtime::BotRouter::new(
        inbound_tx.clone(),
        core.bots.clone(),
    ));
    let _ = core.bot_router_slot.set(bot_router.clone());
    // 后台完成通知的批量唤醒（ZCode 移植 · Layer 4）：inbound 总线就绪后接线，
    // 与 CLI main.rs 同一装配点；不接线则桌面端父 turn 结束后无人驱动收集轮次。
    core.agent_runtime
        .background_wake()
        .attach(inbound_tx.clone());
    // ask_user（docs/ask-user-design.md）：桌面 GUI 是交互宿主（门控放行）；
    // 广播事件桥 → Webview `ask-user` 事件 + 安卓通知（ask_notify 按平台门控）。
    core.agent_runtime.set_interactive(true);
    spawn_ask_event_bridge(app, &core.agent_runtime);

    // 会话存储克隆一份给状态层（多会话列表 / 历史 / 归档），本体进 agent loop。
    let session_for_state = core.session.clone();
    // 工具注册表与布局克隆给状态层（工具面板 / 自进化面板）。
    let tools_for_state = core.tools.clone();
    let layout_for_state = layout.clone();
    // 上下文占用估算输入（状态面板）：move 进 AgentLoop 前克隆。
    let memory_for_state = core.memory.clone();
    let opts_for_state = core.opts.clone();
    let channels_for_state = channel_info.clone();
    let web_search_for_state = core.web_search_control.clone();
    // 斜杠命令注册表克隆给状态层（思考强度选择器与 /llmodel 共用同一把锁）。
    let slash_for_state = core.slash.clone();
    // 网页模型事件转发（目录更新/凭据变化）。
    install_web_event_sink(app, &slash_for_state);
    let agent = AgentLoop::new(
        core.provider.clone(),
        core.review_provider.clone(),
        core.session,
        core.memory,
        layout.clone(),
        core.tools,
        core.opts,
        inbound_rx,
        outbound_tx,
        Some(core.slash),
        channel_info,
        core.bots.clone(),
        Some(bot_router.clone()),
    );
    // 删会话时清运行期状态用的句柄：必须在 agent 被 move 进任务前取走。
    let session_lifecycle = agent.session_lifecycle();
    // 统一分叉入口句柄：同样必须在 agent 被 move 进任务前取走。
    let fork_handle = agent.fork_handle();
    // 会话面板「工具 / Skill 调用可展开观察」的直播通道：运行时在工具批次开始 /
    // 结束的权威点回调，观察者编成控制消息交回运行时、由运行时按序投进 outbound 队列
    // （与最终回复同档，不丢），再由下方的桥转成 `tool_calls` Webview 事件（历史由库
    // 回放）。
    crate::tool_events::attach_app();
    // busy 结算权威事件源（r10）：turn_ended 覆盖全部退出路径，前端按 client_ref
    // 精确结算忙碌归属，不再依赖出站文本解析。
    crate::busy_settle::attach(app.clone());
    agent.set_turn_observer(Arc::new(crate::tool_events::CompositeObserver(vec![
        Arc::new(crate::android_status::TurnStatusObserver),
        Arc::new(crate::tool_events::ToolEventObserver::new()),
        Arc::new(crate::busy_settle::BusySettleObserver),
    ])));
    // 多端同步：引擎接到 agent 上（必须在 run 之前），事件推给这个窗口。同步没开时只是
    // 一个空句柄——不起线程、不建同步表、不碰磁盘。
    crate::sync_host::bind_app(app);
    let sync = crate::sync_host::attach(core.sync, &agent);
    tauri::async_runtime::spawn(agent.run());

    // cron + heartbeat 后台服务（与 CLI 相同语义）。
    tauri::async_runtime::spawn(
        CronService::new(
            core.cron.clone(),
            inbound_tx.clone(),
            cfg.cron.check_interval_sec,
        )
        .run(),
    );
    tauri::async_runtime::spawn(
        Heartbeat::new(layout, inbound_tx.clone(), cfg.heartbeat.interval_sec).run(),
    );

    // outbound → Webview 事件桥。
    tauri::async_runtime::spawn(outbound_bridge(app.clone(), outbound_rx));

    let model = cfg
        .llm
        .providers
        .iter()
        .find(|p| p.name == cfg.llm.provider)
        .and_then(|p| p.model.clone());
    let llm_providers: Vec<String> = cfg.llm.providers.iter().map(|p| p.name.clone()).collect();
    let running = RunningAgent {
        inbound_tx,
        slash: slash_for_state,
        cron: core.cron,
        session: session_for_state,
        session_lifecycle,
        fork: fork_handle,
        agent_runtime: core.agent_runtime,
        tools: tools_for_state,
        layout: layout_for_state,
        // 上下文占用估算输入：与 agent loop 同源的克隆（move 前取走）。
        memory: memory_for_state,
        opts: opts_for_state,
        channels: channels_for_state,
        web_search: web_search_for_state,
        provider_name: cfg.llm.provider.clone(),
        model,
        bots: core.bots,
        bot_router,
        llm_providers,
        sync,
    };
    *app.state::<AppState>()
        .agent
        .write()
        .expect("AppState.agent 锁未被毒化") = Some(running);
    tracing::info!("RClaw 桌面版 agent 已就绪");
    // 总线已就绪：把启动前落库但未投递的发送按原 send_id 重投（A02）。
    replay_recovered_pending(app).await;
    Ok(())
}

/// 重投可用的最小载荷：正文从数据库行取回、附件取自同一行。
struct RecoveredPayload {
    chat_id: String,
    send_id: String,
    text: String,
    attachments: Vec<rclaw_core::ContentBlock>,
    /// 从持久票面合法厂商 + canonical 生成的提交路由标签（`web:<vendor>:<model>`）。
    /// 没有它，replayed 消息在运行时会被 A1 的「不可升级」守卫误拒（R15 P0-01）。
    route_tag: String,
}

/// 桌面与 APK **共用**的重投校验（A02）：只放行「跨重启见证全部吻合」的票据。
///
/// 校验项（任一失败即返回拒绝原因，调用方按 `send_id` 收尾）：
/// 1. 桌面通道；
/// 2. 账号指纹非空且等于当前账号；
/// 3. 附件摘要等于消息行重算值（`None` = 旧票，拒绝）；
/// 4. 正文摘要等于消息行重算值（`None` = 旧票，拒绝）；
/// 5. 凭据发布身份等于当前凭据（轮换/换号即拒绝）；
/// 6. 正文或附件至少其一非空。
fn validate_recovered_pending(
    session: &rclaw_store::SessionStore,
    web: Option<&std::sync::Arc<rclaw_runtime::web_models::WebModels>>,
    item: &rclaw_store::web_store::RecoveredPendingTurn,
) -> Result<RecoveredPayload, String> {
    if item.channel != CHANNEL_DESKTOP {
        return Err("非桌面通道票据".to_string());
    }
    let Some(vendor) =
        rclaw_llm::web::catalog::parse_canonical(&item.model_id).map(|(vendor, _)| vendor)
    else {
        return Err("模型 id 无法解析".to_string());
    };
    // 账号指纹：非空且等于当前账号。游客发送指纹（glm-guest: 前缀）跨进程
    // 无稳定身份——重启恢复一律拒绝（r1-P0-3：游客不具备可重投的账号见证）。
    if item.account_fingerprint.starts_with("glm-guest:") {
        return Err("游客发送票据不支持重启恢复，请重新发送".to_string());
    }
    let live_fingerprint = web.as_ref().and_then(|web| web.account_fingerprint(vendor));
    if item.account_fingerprint.is_empty()
        || live_fingerprint.as_deref() != Some(item.account_fingerprint.as_str())
    {
        return Err("账号身份无法证明".to_string());
    }
    // 凭据发布身份：当前凭据的确定性哈希（轮换/换号即不同）。
    let live_publish_id = web
        .as_ref()
        .and_then(|web| web.credential_snapshot(vendor))
        .map(|(credential, _)| {
            rclaw_runtime::web_models::credential_publish_id(vendor, &credential)
        });
    if item.credential_publish_id.is_none()
        || live_publish_id.as_deref() != item.credential_publish_id.as_deref()
    {
        return Err("登录凭据已轮换或身份未知".to_string());
    }
    let message = session
        .message_by_id(&item.channel, &item.chat_id, item.message_row_id)
        .map_err(|error| format!("读取发送消息失败: {error}"))?
        .ok_or_else(|| "发送消息行已不存在".to_string())?;
    if message.role != rclaw_core::Role::User {
        return Err("票据未绑定到用户消息".to_string());
    }
    // 附件 / 正文见证都要与消息行重算值一致（None = 旧票）。
    let live_attachments = rclaw_runtime::web_models::attachments_digest(&message.content);
    if item.attachments_digest.as_deref() != Some(live_attachments.as_str()) {
        return Err("附件身份已变化或未记录".to_string());
    }
    let live_content = rclaw_runtime::web_models::content_digest(&message);
    if item.content_digest.as_deref() != Some(live_content.as_str()) {
        return Err("正文身份已变化或未记录".to_string());
    }
    let text: String = message
        .content
        .iter()
        .filter_map(|block| match block {
            rclaw_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let attachments: Vec<rclaw_core::ContentBlock> = message
        .content
        .iter()
        .filter(|block| matches!(block, rclaw_core::ContentBlock::AttachmentRef { .. }))
        .cloned()
        .collect();
    if text.trim().is_empty() && attachments.is_empty() {
        return Err("发送内容为空".to_string());
    }
    // C2（设计 v20 §4.2；R2 P1-05，R8 P1-02）：Ordinary 可直接重投；`/goal Set`
    // 只有在**同票执行结果**可验证时才允许恢复（目标值与旧票正文一致、带版本
    // 令牌），恢复后仍走原有 claim CAS。本地控制命令不需要票；`/compact` 走来源
    // 准入；带参 `/workflow` 在 Web 上禁止；正文含配对码的旧票一律拒绝。
    let class = rclaw_runtime::turn::classify_command(&text);
    if !matches!(
        class,
        rclaw_runtime::turn::CommandClass::Ordinary | rclaw_runtime::turn::CommandClass::StartsTurn
    ) {
        return Err("控制命令票据不重投".to_string());
    }
    if class == rclaw_runtime::turn::CommandClass::StartsTurn {
        let Some(objective) = rclaw_runtime::turn::goal_set_objective(&text) else {
            return Err("控制命令票据不重投".to_string());
        };
        if objective.is_empty() {
            return Err("同票目标为空".to_string());
        }
        let stored = session
            .journal()
            .kv_get(&format!("web_goal_result/{}", item.send_id))
            .map_err(|error| format!("读取同票执行结果失败: {error}"))?
            .ok_or_else(|| "同票执行结果缺失".to_string())?;
        if stored.get("objective").and_then(serde_json::Value::as_str) != Some(objective.as_str()) {
            return Err("同票执行结果与旧票正文不一致".to_string());
        }
        if stored
            .get("created_at")
            .and_then(serde_json::Value::as_i64)
            .is_none()
        {
            return Err("同票执行结果缺少版本令牌".to_string());
        }
    }
    if rclaw_store::redact::contains_pairing_code_in_chat_text(&text) {
        return Err("旧票正文含配对码".to_string());
    }
    // 附件名同样按专用规则检查（R16–R19 P0）：正文干净但名称带码的旧票不能重投。
    for block in &attachments {
        if let rclaw_core::ContentBlock::AttachmentRef { name, .. } = block {
            if rclaw_store::redact::contains_pairing_code_in_filename(name) {
                return Err("旧票附件名含配对码".to_string());
            }
        }
    }
    Ok(RecoveredPayload {
        chat_id: item.chat_id.clone(),
        send_id: item.send_id.clone(),
        text,
        attachments,
        route_tag: format!("web:{}:{}", vendor.id(), item.model_id),
    })
}

fn reject_recovered(
    session: &rclaw_store::SessionStore,
    item: &rclaw_store::web_store::RecoveredPendingTurn,
    reason: &str,
) {
    tracing::warn!(
        chat_id = %item.chat_id,
        send_id = %item.send_id,
        %reason,
        "启动重投：按拒绝收尾"
    );
    // 会话绑定的 pending-only CAS：重投候选还没领取，不能凭 send_id 改到别的
    // 会话或已被他人 claimed 的票（R3 P1-04）。
    if let Err(error) =
        session.reject_pending_turn_if_pending_in(&item.send_id, &item.channel, &item.chat_id)
    {
        tracing::warn!(
            chat_id = %item.chat_id,
            send_id = %item.send_id,
            %error,
            "启动重投：票据收口失败"
        );
    }
}
/// APK 启动重投：三态握手（§8.16）。
///
/// - 当前代就绪 → 校验并背压投递；
/// - GUI 预期存在但未就绪 → 保留候选轮询等待（Activity 重建/页面加载中）；
/// - GUI 预期消失（真正无头/平台关闭）→ 按会话 CAS 拒绝。
///
/// 拿到总线容量后、入队前复核当前代次；运行时的领取前/首次 provider 前还会再复核。
#[cfg(all(target_os = "android", feature = "apk-host"))]
fn dispatch_recovered_web_sends(
    session: rclaw_store::SessionStore,
    slash: std::sync::Arc<rclaw_runtime::SlashRegistry>,
    inbound: tokio::sync::mpsc::Sender<rclaw_core::BusMessage>,
    items: Vec<rclaw_store::web_store::RecoveredPendingTurn>,
) {
    tauri::async_runtime::spawn(async move {
        // 单票期限：等待/背压都不能超过票龄上限（否则过期票会一直挂在等待里）。
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum WaitOutcome {
            Ready(u64),
            Closed,
            Expired,
        }
        async fn wait_for_entry(deadline: i64) -> WaitOutcome {
            loop {
                match crate::c2_entry::entry_admission() {
                    crate::c2_entry::HostAdmission::Ready(generation) => {
                        return WaitOutcome::Ready(generation)
                    }
                    crate::c2_entry::HostAdmission::Waiting => {
                        if chrono::Utc::now().timestamp() >= deadline {
                            return WaitOutcome::Expired;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    crate::c2_entry::HostAdmission::Closed => return WaitOutcome::Closed,
                }
            }
        }
        let web = slash.web_models();
        for item in items {
            // 每票独立期限：**逐票**等准入，最老一张过期不再连坐整批
            //（R18 P1-02）。
            let deadline = item.created_at + 15 * 60;
            let mut admit_generation = match wait_for_entry(deadline).await {
                WaitOutcome::Ready(generation) => generation,
                WaitOutcome::Closed => {
                    reject_recovered(&session, &item, "免费网页入口未开放");
                    continue;
                }
                WaitOutcome::Expired => {
                    reject_recovered(&session, &item, "票据已过期");
                    continue;
                }
            };
            if chrono::Utc::now().timestamp() >= deadline {
                reject_recovered(&session, &item, "票据已过期");
                continue;
            }
            let payload = match validate_recovered_pending(&session, web.as_ref(), &item) {
                Ok(payload) => payload,
                Err(reason) => {
                    reject_recovered(&session, &item, &reason);
                    continue;
                }
            };
            // 每次投递尝试都重建消息：等待容量期间换代导致 permit 作废时重试。
            loop {
                tracing::info!(
                    chat_id = %item.chat_id,
                    send_id = %item.send_id,
                    "APK 重投启动前的未完成发送"
                );
                let msg = rclaw_core::BusMessage::new(
                    CHANNEL_DESKTOP.to_string(),
                    payload.chat_id.clone(),
                    payload.text.clone(),
                )
                .with_web_send_id(Some(payload.send_id.clone()))
                .with_attachment_refs(payload.attachments.clone())
                .with_route_tag(Some(payload.route_tag.clone()))
                .with_replayed(true)
                .with_entry_generation(Some(admit_generation));
                // 容量预约也受本票期限约束：拿不到容量不能无限挂着（R18 P1-02）。
                let remaining = (deadline - chrono::Utc::now().timestamp()).max(0) as u64;
                if remaining == 0 {
                    reject_recovered(&session, &item, "票据已过期");
                    break;
                }
                let permit = match tokio::time::timeout(
                    std::time::Duration::from_secs(remaining),
                    inbound.reserve(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        tracing::warn!(send_id = %item.send_id, "APK 重投：总线已关闭，按拒绝收尾");
                        reject_recovered(&session, &item, "总线已关闭");
                        break;
                    }
                    Err(_) => {
                        reject_recovered(&session, &item, "票据已过期");
                        break;
                    }
                };
                // 背压等待期间可能超过票龄（R17 P1-02）：拿到 permit 后必须复核。
                if chrono::Utc::now().timestamp() >= deadline {
                    drop(permit);
                    reject_recovered(&session, &item, "票据已过期");
                    break;
                }
                // 背压等待期间可能销毁/重建 Activity 或关闭入口：必须仍是**准入时的
                // 同一代**才入队；换代后重新准入（新代需要重新走等待）。
                match crate::c2_entry::entry_admission() {
                    crate::c2_entry::HostAdmission::Ready(current)
                        if current == admit_generation =>
                    {
                        permit.send(msg);
                        break;
                    }
                    crate::c2_entry::HostAdmission::Ready(_)
                    | crate::c2_entry::HostAdmission::Waiting => {
                        drop(permit);
                        match wait_for_entry(deadline).await {
                            WaitOutcome::Ready(generation) => {
                                admit_generation = generation;
                                continue;
                            }
                            WaitOutcome::Closed => {
                                reject_recovered(&session, &item, "免费网页入口已关闭");
                                break;
                            }
                            WaitOutcome::Expired => {
                                reject_recovered(&session, &item, "票据已过期");
                                break;
                            }
                        }
                    }
                    crate::c2_entry::HostAdmission::Closed => {
                        drop(permit);
                        reject_recovered(&session, &item, "免费网页入口已关闭");
                        break;
                    }
                }
            }
        }
    });
}

/// 启动重投：只处理桌面通道、且用户消息行仍可读的票据；其余按 `send_id` 拒绝。
///
/// 重投仍走原领取 CAS 与运行时门禁（账号/选择/授权/附件都会重新复核），
/// 因此过期或换号的票据会在运行时被拒绝，不会发出错误内容。
/// 只在桌面宿主使用；APK 宿主在 `assemble_apk_agent` 里走三态握手投递。
#[cfg(not(all(target_os = "android", feature = "apk-host")))]
async fn replay_recovered_pending(app: &tauri::AppHandle) {
    let candidates = rclaw_cli::bootstrap::take_recovered_pending();
    if candidates.is_empty() {
        return;
    }
    let Some(session) = app.state::<AppState>().session() else {
        return;
    };
    // C2：阶段/平台关闭、debug 或宿主未就绪时绝不把旧票投给 runtime；按 send_id
    // 收口，避免无入口时外发。Windows 建窗后还要等内嵌前端文档握手（`Waiting`）：
    // 期间**保留候选**，最多等 120 秒；永久关闭才 CAS 拒绝。准入必须给出**当前
    // 代次**，随消息传给 runtime 复核。
    let mut entry_generation: Option<u64> = None;
    for _ in 0..600 {
        match crate::c2_entry::entry_admission() {
            crate::c2_entry::HostAdmission::Ready(generation) => {
                entry_generation = Some(generation);
                break;
            }
            crate::c2_entry::HostAdmission::Waiting => {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            crate::c2_entry::HostAdmission::Closed => break,
        }
    }
    let Some(entry_generation) = entry_generation else {
        for item in &candidates {
            reject_recovered(&session, item, "免费网页入口未开放");
        }
        return;
    };
    let web = app
        .state::<AppState>()
        .slash()
        .and_then(|slash| slash.web_models());
    for item in candidates {
        // 共享校验入口（A02）：桌面与 APK 用同一组跨重启见证。
        let payload = match validate_recovered_pending(&session, web.as_ref(), &item) {
            Ok(payload) => payload,
            Err(reason) => {
                reject_recovered(&session, &item, &reason);
                continue;
            }
        };
        if chrono::Utc::now().timestamp() - item.created_at > 15 * 60 {
            reject_recovered(&session, &item, "票据已过期");
            continue;
        }
        tracing::info!(chat_id = %item.chat_id, send_id = %item.send_id, "重投启动前的未完成发送");
        // 重投带 replayed 标记：运行时跳过进程本地的代际/版本比较，改核持久化见证；
        // 提交身份不传旧进程的数字（此前误把消息行 ID 当会话记录 ID 传下去）。
        // 容量预约之后、入队之前再复核票龄与宿主代次（R17 P1-02）：等待总线容量
        // 的这段时间里入口可能已经换代/关闭。
        let replay_deadline = item.created_at + 15 * 60;
        let replay_generation = entry_generation;
        let replay_commit: Box<dyn FnOnce() -> Result<(), String> + Send> = Box::new(move || {
            if chrono::Utc::now().timestamp() >= replay_deadline {
                return Err("票据已过期".to_string());
            }
            match crate::c2_entry::entry_admission() {
                crate::c2_entry::HostAdmission::Ready(current) if current == replay_generation => {
                    Ok(())
                }
                _ => Err("免费网页入口已变化，重投已取消".to_string()),
            }
        });
        if send_with_web_send_id(
            app,
            payload.chat_id,
            payload.text,
            Some(payload.send_id.clone()),
            payload.attachments,
            Some(payload.route_tag.clone()),
            None,
            None,
            Some(replay_commit),
            None,
            true,
            false,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                crate::c2_entry::global_entry_supported(),
            )),
            Some(entry_generation),
            Some(replay_deadline),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .is_err()
        {
            // 投递失败 = 未被 runtime 领取：会话绑定的 pending-only 收口。
            let _ = session.reject_pending_turn_if_pending_in(
                &item.send_id,
                &item.channel,
                &item.chat_id,
            );
        }
    }
}

/// outbound 总线消费端：把每条回复 / 状态消息推给 Webview。工具调用事件的控制消息
/// 也从这里出（`tool_calls` 事件）：与过程文本同队列、同出口，前端收到的顺序就是
/// 运行时产生的顺序。
async fn outbound_bridge(app: tauri::AppHandle, mut rx: mpsc::Receiver<BusMessage>) {
    while let Some(msg) = rx.recv().await {
        if msg.channel != CHANNEL_DESKTOP {
            continue;
        }
        // Bot Mode：群成员会话（grp-…）是编排内部会话，不推给前端。
        if msg.chat_id.starts_with("grp-") {
            continue;
        }
        if let Some(json) = crate::tool_events::control_payload(&msg) {
            crate::tool_events::emit_control(&app, &msg.chat_id, json);
            continue;
        }
        let payload = BusPayload {
            channel: msg.channel.clone(),
            chat_id: msg.chat_id.clone(),
            content: msg.content.clone(),
            intermediate: msg.is_intermediate(),
            client_ref: msg.client_ref().map(str::to_string),
            persist_failed: msg.persist_failed(),
            persist_key: msg.persist_key().map(str::to_string),
            persist_role: msg.persist_role().map(str::to_string),
        };
        if let Err(e) = app.emit("bus", payload) {
            tracing::warn!("bus 事件推送失败: {e}");
        }
    }
}

/// 注册工具工作区外路径确认钩子：默认权限下 shell / 文件工具碰到 agent 工作区
/// 之外的路径时，经 [`permissions::ask`] 弹窗询问用户；允许才放行（每次授权按
/// （操作, 物理落点）缓存在工具层）。完全访问模式的消息直接带 `Unrestricted`，不经过此钩子。
fn install_permission_hook(app: tauri::AppHandle) {
    let hook: rclaw_tools::access::PathConfirmHook =
        Arc::new(move |request| Box::pin(crate::permissions::ask(app.clone(), request)));
    if !rclaw_tools::access::set_path_confirm_hook(hook) {
        tracing::debug!("工具权限确认钩子已注册过，跳过");
    }
}

/// 网页模型运行时事件 → 前端 `web-event`（目录更新/凭据变化，r1-P2）。
/// 选择器据此在登录/目录刷新完成时即时重读列表，不再等窗口重聚焦。
fn install_web_event_sink(
    app: &tauri::AppHandle,
    slash: &std::sync::Arc<rclaw_runtime::SlashRegistry>,
) {
    let Some(web) = slash.web_models() else {
        return;
    };
    let handle = app.clone();
    web.install_event_sink(Arc::new(move |event| {
        if let Err(error) = handle.emit("web-event", &event) {
            tracing::debug!(%error, "web-event 转发失败");
        }
    }));
}

static COMMAND_CONFIRM_WAITERS: OnceLock<
    StdMutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>,
> = OnceLock::new();
static COMMAND_CONFIRM_SEQ: AtomicU64 = AtomicU64::new(1);

fn command_confirm_waiters(
) -> &'static StdMutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>> {
    COMMAND_CONFIRM_WAITERS.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// 前端回答逐命令确认（`workflow_command_confirm` 事件的回执）。
pub fn answer_command_confirm(id: &str, allowed: bool) -> bool {
    command_confirm_waiters()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .remove(id)
        .map(|sender| sender.send(allowed).is_ok())
        .unwrap_or(false)
}

/// 注册会话权限解析钩子：后台 workflow 在派发 ask / 写操作前据此重查桌面会话此刻的权限
/// （用户把权限模式从 full 切回 default 后，以 Unrestricted 启动的 run 转 `permission_revoked`）。
/// 非桌面通道返回 None（本宿主不知道，沿用 run 快照）。
fn install_session_access_hook(app: tauri::AppHandle) {
    let hook: Arc<rclaw_tools::access::SessionAccessHook> =
        Arc::new(move |channel: &str, _chat_id: &str| {
            if channel != CHANNEL_DESKTOP {
                return None;
            }
            let home = app.try_state::<AppState>()?.home.clone();
            Some(if read_permission_mode(&home) == PERMISSION_MODE_FULL {
                ToolAccess::Unrestricted
            } else {
                ToolAccess::Sandboxed
            })
        });
    rclaw_tools::access::set_session_access_hook(hook);
}

/// 注册 `world.run` 逐命令确认钩子（[agent] workflow_command_confirm=true 时生效）。
fn install_command_confirm_hook(app: tauri::AppHandle) {
    let hook: Arc<rclaw_tools::access::CommandConfirmHook> =
        Arc::new(move |command: String, cwd: PathBuf| {
            let app = app.clone();
            Box::pin(async move {
                let id = format!(
                    "cmd-{:016x}",
                    COMMAND_CONFIRM_SEQ.fetch_add(1, Ordering::SeqCst)
                );
                let (tx, rx) = tokio::sync::oneshot::channel();
                command_confirm_waiters()
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .insert(id.clone(), tx);
                let payload = serde_json::json!({
                    "id": id,
                    "command": command,
                    "cwd": cwd.to_string_lossy(),
                });
                if let Err(error) = app.emit("workflow_command_confirm", payload) {
                    tracing::warn!("命令确认事件推送失败: {error}");
                    command_confirm_waiters()
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .remove(&id);
                    return false;
                }
                match tokio::time::timeout(std::time::Duration::from_secs(60), rx).await {
                    Ok(Ok(allowed)) => allowed,
                    _ => {
                        command_confirm_waiters()
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .remove(&id);
                        false
                    }
                }
            })
        });
    rclaw_tools::access::set_command_confirm_hook(hook);
}

/// 向 inbound 总线投递一条用户消息 / 斜杠命令（chat_id 决定所属会话）。
pub async fn send(
    app: &tauri::AppHandle,
    chat_id: String,
    content: String,
    client_ref: Option<String>,
    expected_record_id: Option<i64>,
) -> Result<(), String> {
    send_with_web_send_id(
        app,
        chat_id,
        content,
        None,
        Vec::new(),
        None,
        None,
        None,
        None,
        None,
        false,
        false,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
        client_ref,
        expected_record_id,
        None,
        None,
        None,
    )
    .await
}

/// 入队一条桌面消息；`web_send_id` 绑定**在提交闸门内**落库的 Web 发送票据
/// （付费消息为 None），`attachment_refs` 是已落为不可变副本的结构化附件。
///
/// 提交顺序（A01）：先可取消地预约总线容量，再在 `commit` 里做「提交点推进 +
/// 身份复核 + 持久签票」，全部成功后**同步**入队（中间没有 await）。因此：
/// - 用户「停止」要么在预约期间/提交点之前赢（不写票、不投递），要么输给入队；
/// - `pending_turns` 里一张 `pending` 票据必然对应「已拿到容量且已过提交点」的发送，
///   不存在「先落库、后才发现投不出去」的中间态，也就不需要事后补写拒绝。
///
/// 「提交被取消」的错误标识：调用方据此把它当作用户停止而不是投递故障（A01）。
pub const CANCELLED_SEND: &str = "发送已取消（消息未发送）";

#[allow(clippy::too_many_arguments)]
pub async fn send_with_web_send_id(
    app: &tauri::AppHandle,
    chat_id: String,
    content: String,
    web_send_id: Option<String>,
    attachment_refs: Vec<rclaw_core::ContentBlock>,
    route_tag: Option<String>,
    submit_revision: Option<u64>,
    submit_record: Option<i64>,
    commit: Option<Box<dyn FnOnce() -> Result<(), String> + Send>>,
    cancel_wait: Option<tokio_util::sync::CancellationToken>,
    replayed: bool,
    submit_record_absent: bool,
    // 提交时 C2 入口门禁是否成立（§4.3 CompactAdmission 的 entry_ok 事实）。
    // 由提交闭包在**实际提交边界**写入（R16 P1-04），消费方在入队前读取。
    entry_ok: std::sync::Arc<std::sync::atomic::AtomicBool>,
    // 重投的宿主准入代次（§8.16）；普通发送为 None。
    entry_generation: Option<u64>,
    // 重投的票龄截止（Unix 秒）；容量预约也受它约束，普通发送为 None。
    reserve_deadline: Option<i64>,
    // 提交关联标识：运行时的拒绝回执原样带回，前端据此结算到对应提交。
    client_ref: Option<String>,
    // 期望行主键随消息入站：运行时在实际准入前对库复核（删除/同键换行即丢弃）。
    expected_record_id: Option<i64>,
    // 项目工作目录 hint（docs/projects-directory-design.md v3 §3.2）：首轮 pending
    // 分组意图随消息携带，运行时校验后消费；派生已生效的后续轮次为 None。
    workspace_hint: Option<String>,
    // hint 的目标项目 id（R3-P1-05）：运行时消费前复核项目仍活跃（软删即忽略）。
    workspace_hint_project: Option<i64>,
    // hint 的归属版本（R5-P1-02）：开轮比对当前版本，不一致 = 归属已变更，
    // 旧意图作废（hint 不生效）。
    workspace_hint_version: Option<u64>,
) -> Result<(), String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let sender = app
        .state::<AppState>()
        .inbound()
        .map_err(|e| format!("send: {e}"))?;
    // 消息在提交闭包之后构造：entry_ok 取提交边界上的事实（R16 P1-04）。
    let unrestricted = read_permission_mode(&app.state::<AppState>().home) == PERMISSION_MODE_FULL;
    // 安卓前台通知的忙碌 / 完成状态不在这里登记：运行时在真正启动 turn 时经
    // `TurnObserver`（android_status::TurnStatusObserver）权威上报，斜杠命令 /
    // 插队补充消息天然不会被误计为新 turn。
    // 先预约容量再入队：队满时在这里等待，而不是「已经决定投递、却在 send 上阻塞」
    // 留下无法回退的中间态（A01）。
    let reserve = async {
        match cancel_wait.as_ref().map(|token| token.cancelled()) {
            Some(cancelled) => tokio::select! {
                biased;
                _ = cancelled => Err(CANCELLED_SEND.to_string()),
                permit = sender.reserve() => permit.map_err(|e| format!("投递消息失败: {e}")),
            },
            None => sender
                .reserve()
                .await
                .map_err(|e| format!("投递消息失败: {e}")),
        }
    };
    // 重投的容量预约受票龄截止约束（R18 P1-02）：拿不到容量不能无限挂着，
    // 超时按「票据已过期」收口（调用方据此做 pending-only CAS）。
    let permit = match reserve_deadline {
        Some(deadline) => {
            let remaining = (deadline - chrono::Utc::now().timestamp()).max(0) as u64;
            if remaining == 0 {
                return Err("票据已过期".to_string());
            }
            match tokio::time::timeout(std::time::Duration::from_secs(remaining), reserve).await {
                Ok(result) => result?,
                Err(_) => return Err("票据已过期".to_string()),
            }
        }
        None => reserve.await?,
    };
    // 预约成功后才进入提交闸门：`commit` 内完成「提交点推进 + 身份复核 + 持久签票」，
    // 返回 Err 则丢弃许可、不投递（此时没有任何持久票据）。成功后同步入队——
    // 中间没有 await，用户的「停止」要么在提交点之前赢，要么输给这次入队（A01）。
    if let Some(commit) = commit {
        commit()?;
    }
    let mut msg = BusMessage::new(CHANNEL_DESKTOP.to_string(), chat_id, content)
        .with_web_send_id(web_send_id)
        .with_route_tag(route_tag)
        .with_submit_identity(submit_revision, submit_record)
        .with_submit_record_absent(submit_record_absent)
        .with_attachment_refs(attachment_refs)
        .with_replayed(replayed)
        .with_entry_ok(entry_ok.load(std::sync::atomic::Ordering::SeqCst))
        .with_entry_generation(entry_generation);
    if unrestricted {
        msg = msg.with_tool_access(ToolAccess::Unrestricted);
    }
    // 提交关联标识与期望行主键随消息入站（分支侧契约）：拒绝回执按 client_ref
    // 结算到对应提交；行主键在实际准入前对库复核（删除/同键换行即丢弃）。
    if let Some(client_ref) = client_ref {
        msg = msg.with_client_ref(client_ref);
    }
    if let Some(record_id) = expected_record_id {
        msg = msg.with_expected_record_id(record_id);
    }
    if let Some(hint) = workspace_hint {
        msg = msg.with_workspace_hint(Some(hint));
    }
    if let Some(project_id) = workspace_hint_project {
        msg = msg.with_workspace_hint_project(Some(project_id));
    }
    if let Some(version) = workspace_hint_version {
        msg = msg.with_workspace_hint_version(Some(version));
    }
    permit.send(msg);
    Ok(())
}

/// 会话 id 白名单：字母 / 数字 / `-` / `_`，1..=64 字符。
/// chat_id 会进入 `/export` 的 percent-encoded 导出文件名，也是 state.sqlite 的会话键，
/// 收紧字符集避免路径注入与键歧义。
pub fn is_valid_chat_id(chat_id: &str) -> bool {
    !chat_id.is_empty()
        && chat_id.len() <= 64
        && chat_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

// ---------------------------------------------------------------------------
// 界面偏好（`home/desktop_prefs.json`）：工具禁能开关、标题栏循环标语等
// 与 rclaw.toml 无关的桌面 UI 偏好。读-改-写保真其它键。
// ---------------------------------------------------------------------------

/// 偏好文件路径。
///
/// 放在 `home` 根下而非 `home/agent/`：`agent/` 是模型文件工具的工作区根（工作区内写入
/// 免确认，见 rclaw-tools access.rs），而本文件承载 `permission_mode` / `disabled_tools`——
/// 沙箱策略若存放在被它约束的目录里，模型（被网页/技能内容提示注入即可）写一句
/// `{"permission_mode":"full"}` 就能单方面关闭「工作区外需确认」的沙箱。
pub fn prefs_path(home: &std::path::Path) -> PathBuf {
    home.join("desktop_prefs.json")
}

/// 旧版路径 `agent/desktop_prefs.json` 里允许带入新文件的键：只迁界面外观类偏好。
///
/// `permission_mode` / `disabled_tools` **绝不**从旧路径带入：旧路径在模型可写的工作区里，
/// 原样搬运等于把「写一句 `{"permission_mode":"full"}` 关沙箱」的口子原封不动留在迁移这一步
/// （模型只要抢在新文件生成前写出旧文件即可）。这两项按默认值重新开始，用户在「权限」页重设。
const LEGACY_PREFS_MIGRATED_KEYS: [&str; 4] =
    ["theme", "slogans", "slogan_interval_secs", "chat_titles"];

/// 旧版路径 `agent/desktop_prefs.json` 一次性迁移到新路径（best-effort）。
///
/// 新文件已存在则不动。否则只拷贝 [`LEGACY_PREFS_MIGRATED_KEYS`]，用 `create_new` 落成新文件
/// （与并发的 [`update_prefs`] 写入相撞时让位，不覆盖刚写好的真实偏好），然后删除旧文件；
/// 新文件一经落成旧路径便不再被读取，之后模型在工作区里再写出同名文件也不会被当作偏好。
fn migrate_legacy_prefs(home: &std::path::Path) {
    use std::io::Write;

    let current = prefs_path(home);
    if current.exists() {
        return;
    }
    let legacy = home.join("agent").join("desktop_prefs.json");
    if !legacy.is_file() {
        return;
    }
    let legacy_value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&legacy).unwrap_or_default())
            .unwrap_or(serde_json::json!({}));
    let mut migrated = serde_json::Map::new();
    if let Some(object) = legacy_value.as_object() {
        for key in LEGACY_PREFS_MIGRATED_KEYS {
            if let Some(value) = object.get(key) {
                migrated.insert(key.to_string(), value.clone());
            }
        }
    }
    let materialized = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&current)
        .and_then(|mut file| {
            file.write_all(serde_json::Value::Object(migrated).to_string().as_bytes())
        });
    match materialized {
        Ok(()) => {}
        // 并发写入方已落成新文件：以它为准。
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            // 新文件没建出来 → 旧文件保留、下次读取重试；建出来但没写完 → 下次按已迁移处理，
            // 只丢外观偏好（沙箱键本就不迁移），不值得为此再引入覆盖式原子写与并发写入方相撞。
            tracing::warn!(error = %error, "桌面偏好迁移写入失败（仅影响主题 / 标语 / 会话标题）");
            return;
        }
    }
    if let Err(error) = std::fs::remove_file(&legacy) {
        tracing::warn!(error = %error, "删除旧版桌面偏好文件失败");
    }
}

/// 读取整份偏好（文件缺失 / 损坏 / 非对象按空对象处理）。
fn read_prefs(home: &std::path::Path) -> serde_json::Value {
    migrate_legacy_prefs(home);
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(prefs_path(home)).unwrap_or_default())
            .unwrap_or(serde_json::json!({}));
    // 合法但非对象的 JSON（`[]`、`"x"`、`1`）：下游 `value["key"] = ...` 的 IndexMut 对非对象
    // 直接 panic，所有偏好写入命令会在 tauri 任务里炸掉、IPC 永不 resolve。按空对象重建。
    if value.is_object() {
        value
    } else {
        serde_json::json!({})
    }
}

/// 写回整份偏好（调用方负责先读后改，避免覆盖其它键）。
/// 原子写：`std::fs::write` 先截断再写，安卓看门狗 / OOM 随时可能杀进程，落在窗口内
/// 整份偏好（含工具禁用、权限模式）会被清零。
fn write_prefs(home: &std::path::Path, value: &serde_json::Value) -> Result<(), String> {
    rclaw_store::atomic_write(prefs_path(home), value.to_string().as_bytes())
        .map_err(|e| format!("写入偏好失败: {e}"))
}

/// 读-改-写串行化：Tauri 命令并发执行，两条命令各自 read → 改一个键 → write 会互相
/// 覆盖对方刚写入的键（快速连点两个工具开关只剩一个生效）。所有写入方都经此函数。
static PREFS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn update_prefs(
    home: &std::path::Path,
    mutate: impl FnOnce(&mut serde_json::Value),
) -> Result<(), String> {
    let _guard = PREFS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut value = read_prefs(home);
    mutate(&mut value);
    write_prefs(home, &value)
}

/// 读取被禁用的工具名列表（文件缺失 / 损坏按空处理）。
pub fn read_disabled_tools(home: &std::path::Path) -> Vec<String> {
    read_prefs(home)
        .get("disabled_tools")
        .and_then(|d| d.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 写回被禁用的工具名列表（保留偏好文件中的其它键）。
pub fn write_disabled_tools(home: &std::path::Path, disabled: &[String]) -> Result<(), String> {
    update_prefs(home, |value| {
        value["disabled_tools"] = serde_json::json!(disabled);
    })
}

/// 启动时把旧版本存在偏好文件里的会话标题搬进库。读文件、读写库都是阻塞的，放到阻塞
/// 线程上做；等它做完再往下走，界面第一次列会话时标题已经在库里。
async fn migrate_chat_titles(
    home: &std::path::Path,
    sessions: &rclaw_store::session::SessionStore,
) {
    let home = home.to_path_buf();
    let sessions = sessions.clone();
    let moved = tauri::async_runtime::spawn_blocking(move || {
        crate::sync_host::migrate_chat_titles(&home, &sessions);
    })
    .await;
    if let Err(error) = moved {
        tracing::warn!("会话标题迁移任务没有跑完（下次启动再试）: {error}");
    }
}

/// 读取旧版本存在偏好文件里的自定义会话名映射（chat_id -> 标题；文件缺失 / 损坏按空
/// 处理）。会话标题现在存在库里（`SessionStore::session_title`，跟着会话同步）；这里只剩
/// 启动时的一次性迁移在读（`sync_host::migrate_chat_titles`）。
pub fn read_chat_titles(home: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    read_prefs(home)
        .get("chat_titles")
        .and_then(|t| t.as_object())
        .map(|map| {
            map.iter()
                .filter_map(|(id, title)| title.as_str().map(|t| (id.clone(), t.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// 往偏好文件里写入 / 清除自定义会话名（标题去空白后为空 = 删除该键；读-改-写保留偏好
/// 文件中的其它键）。这是旧版本的存法，运行时已经不再写它——只有测试用它造出旧版本留下
/// 的偏好文件。
#[cfg(test)]
pub fn write_chat_title(home: &std::path::Path, chat_id: &str, title: &str) -> Result<(), String> {
    let title = title.trim();
    update_prefs(home, |value| {
        if title.is_empty() {
            if let Some(map) = value.get_mut("chat_titles").and_then(|t| t.as_object_mut()) {
                map.remove(chat_id);
            }
        } else {
            if value
                .get("chat_titles")
                .and_then(|t| t.as_object())
                .is_none()
            {
                value["chat_titles"] = serde_json::json!({});
            }
            value["chat_titles"][chat_id] = serde_json::json!(title);
        }
    })
}

/// 标题栏标语默认文案（`slogans` 未配置 / 被清空时使用）。
pub const DEFAULT_SLOGANS: [&str; 4] = [
    "Powered by AI",
    "代码很单纯，复杂的是人",
    "质疑Rust，了解Rust，学习Rust，爱上Rust",
    "勿催，如有必要，我会胡吊说",
];

const SLOGANS_MAX_ITEMS: usize = 30;
const SLOGAN_MAX_CHARS: usize = 120;

/// 轮播周期缺省值与合法区间（秒）。
pub const DEFAULT_SLOGAN_INTERVAL_SECS: u64 = 5;
const SLOGAN_INTERVAL_MIN_SECS: u64 = 1;
const SLOGAN_INTERVAL_MAX_SECS: u64 = 3600;

/// 标题栏标语轮播偏好（界面级，存 desktop_prefs.json，不进 rclaw.toml）。
#[derive(Debug, Clone, PartialEq)]
pub struct SloganPrefs {
    pub slogans: Vec<String>,
    pub interval_secs: u64,
}

/// 读取标语轮播偏好；未配置或为空时标语回退默认文案、周期回退默认值。
pub fn read_slogan_prefs(home: &std::path::Path) -> SloganPrefs {
    let prefs = read_prefs(home);
    let stored: Vec<String> = prefs
        .get("slogans")
        .and_then(|s| s.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let slogans = if stored.is_empty() {
        DEFAULT_SLOGANS.iter().map(|s| s.to_string()).collect()
    } else {
        stored
    };
    let interval_secs = prefs
        .get("slogan_interval_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_SLOGAN_INTERVAL_SECS)
        .clamp(SLOGAN_INTERVAL_MIN_SECS, SLOGAN_INTERVAL_MAX_SECS);
    SloganPrefs {
        slogans,
        interval_secs,
    }
}

/// 写回标语轮播偏好（标语 trim 去空行、限条数与单条长度；周期限区间；
/// 读-改-写保留偏好文件中的其它键）。
pub fn write_slogan_prefs(
    home: &std::path::Path,
    slogans: &[String],
    interval_secs: u64,
) -> Result<(), String> {
    let cleaned: Vec<String> = slogans
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(SLOGANS_MAX_ITEMS)
        .collect();
    if let Some(too_long) = cleaned
        .iter()
        .find(|s| s.chars().count() > SLOGAN_MAX_CHARS)
    {
        return Err(format!(
            "单条标语过长（上限 {SLOGAN_MAX_CHARS} 字符）: {}",
            too_long.chars().take(30).collect::<String>()
        ));
    }
    if !(SLOGAN_INTERVAL_MIN_SECS..=SLOGAN_INTERVAL_MAX_SECS).contains(&interval_secs) {
        return Err(format!(
            "轮播周期须在 {SLOGAN_INTERVAL_MIN_SECS}-{SLOGAN_INTERVAL_MAX_SECS} 秒之间: {interval_secs}"
        ));
    }
    update_prefs(home, |value| {
        value["slogans"] = serde_json::json!(cleaned);
        value["slogan_interval_secs"] = serde_json::json!(interval_secs);
    })
}

/// 读取界面主题；未配置 / 非法值回退 `dark`。
/// 界面主题全集（与 UI 的 THEMES 一致；base 分浅深两系由前端决定）。
pub const THEMES: [&str; 7] = [
    "dark", "light", "starry", "forest", "sakura", "cream", "salt",
];

pub fn read_theme(home: &std::path::Path) -> String {
    read_prefs(home)
        .get("theme")
        .and_then(|t| t.as_str())
        .filter(|t| THEMES.contains(t))
        .unwrap_or("dark")
        .to_string()
}

/// 写回界面主题（仅接受已知主题；读-改-写保留偏好文件中的其它键）。
pub fn write_theme(home: &std::path::Path, theme: &str) -> Result<(), String> {
    if !THEMES.contains(&theme) {
        return Err(format!("未知主题: {theme}（支持 {}）", THEMES.join(" / ")));
    }
    update_prefs(home, |value| {
        value["theme"] = serde_json::json!(theme);
    })
}

// ---------------------------------------------------------------------------
// 工具权限模式（desktop_prefs.json 的 permission_mode）：
//   default = 默认权限——文件/shell 工具仅限 agent 工作区，之外需用户弹窗授权；
//   full    = 完全访问——任意路径免确认（消息带 ToolAccess::Unrestricted）。
// ---------------------------------------------------------------------------

/// 默认权限模式值。
pub const PERMISSION_MODE_DEFAULT: &str = "default";
/// 完全访问模式值。
pub const PERMISSION_MODE_FULL: &str = "full";

/// 读取权限模式；未配置 / 非法值回退默认权限。
pub fn read_permission_mode(home: &std::path::Path) -> String {
    read_prefs(home)
        .get("permission_mode")
        .and_then(|t| t.as_str())
        .filter(|t| *t == PERMISSION_MODE_DEFAULT || *t == PERMISSION_MODE_FULL)
        .unwrap_or(PERMISSION_MODE_DEFAULT)
        .to_string()
}

/// 写回权限模式（仅接受 default / full；读-改-写保留偏好文件中的其它键）。
pub fn write_permission_mode(home: &std::path::Path, mode: &str) -> Result<(), String> {
    if mode != PERMISSION_MODE_DEFAULT && mode != PERMISSION_MODE_FULL {
        return Err(format!(
            "未知权限模式: {mode}（仅支持 {PERMISSION_MODE_DEFAULT} / {PERMISSION_MODE_FULL}）"
        ));
    }
    update_prefs(home, |value| {
        value["permission_mode"] = serde_json::json!(mode);
    })
}

// ---------------------------------------------------------------------------
// APK 宿主（android + apk-host）：GUI 与前台服务共享单运行时。
//
// 装配核心 `assemble_apk_agent` 无 tauri 依赖：服务（nativeStart，无 GUI）与
// GUI（start_agent_inner）都经它装配，RunningAgent 进进程级全局槽；GUI 启动时
// 采用槽内既有运行时（含 napcat/weixin 通道任务），outbound 桥延迟到 GUI 就绪
// 才接（无头期的 desktop 通道消息不存在——GUI 未开就没有 desktop 会话）。
// ---------------------------------------------------------------------------

#[cfg(all(target_os = "android", feature = "apk-host"))]
async fn start_agent_inner(app: &tauri::AppHandle, _home: PathBuf) -> Result<(), String> {
    install_permission_hook(app.clone());
    install_command_confirm_hook(app.clone());
    install_session_access_hook(app.clone());
    // 多端同步的事件出口：界面在场了。引擎可能早就由前台服务装配好了（无头期的事件没有
    // 人看，直接丢掉；界面起来之后自己会整个取一遍数）。
    crate::sync_host::bind_app(app);
    let context =
        rclaw_android::host_context().ok_or("Android 宿主上下文未初始化（nativeInit 未调用）")?;
    let mut slot = crate::android_host::apk_runtime_slot().lock().await;
    let pending_outbound = match slot.as_mut() {
        Some(runtime) => runtime.pending_outbound.take(),
        None => {
            // GUI 可能早于服务装配：nativeInit 已保存本次全量启动 JSON
            //（含 PackageManager 安装事实，R20/R21 P1-03），优先原样使用；只有
            // 旧宿主（最小 JSON / files_dir 不一致）才回退到 minimal + 回读 toml。
            let launch = serde_json::from_str::<rclaw_android::AndroidConfig>(&context.config_json)
                .ok()
                .filter(|launch| {
                    std::path::Path::new(launch.files_dir.trim()) == context.files_dir.as_path()
                })
                .unwrap_or_else(|| {
                    rclaw_android::AndroidConfig::minimal(&context.files_dir.to_string_lossy())
                });
            let config_json = serde_json::to_string(&launch).map_err(|e| e.to_string())?;
            let (running, _gui_attached) = match assemble_apk_agent(&config_json, Some(app)).await {
                Ok(result) => result,
                Err(error) => {
                    #[cfg(all(target_os = "android", feature = "apk-host"))]
                    crate::android_boot_log(&format!("GUI 装配失败: {error}"));
                    crate::c2_entry::mark_gui_assembly_failed();
                    return Err(error);
                }
            };
            *slot = Some(crate::android_host::ApkRuntime {
                agent: running,
                pending_outbound: None,
            });
            // GUI 在场装配时桥已直接接上。
            None
        }
    };
    let runtime = slot.as_ref().expect("槽内运行时已就绪");
    // 无头期装配的运行时：GUI 现在接管 desktop 通道 outbound 与工具调用事件出口
    // （attach 幂等：GUI 在场装配的路径已在 assemble_apk_agent 里接上）。
    if let Some(rx) = pending_outbound {
        tauri::async_runtime::spawn(outbound_bridge(app.clone(), rx));
    }
    crate::busy_settle::attach(app.clone());
    // 网页模型事件转发（r2-P2）：无头服务先装配时 assemble_apk_agent 收到的是
    // None（当时无窗口可转发），GUI 接管共享 runtime 在这里补装。
    install_web_event_sink(app, &runtime.agent.slash);
    crate::tool_events::attach_app();
    // ask_user：无头期装配的 runtime 由 GUI 接管——置交互宿主并补装事件桥。
    runtime.agent.agent_runtime.set_interactive(true);
    spawn_ask_event_bridge(app, &runtime.agent.agent_runtime);
    *app.state::<AppState>()
        .agent
        .write()
        .expect("AppState.agent 锁未被毒化") = Some(clone_running_agent(&runtime.agent));
    // C2 宿主握手第三项：GUI 已采用共享 runtime（此前 WebView 回调/建窗两项可能已先到）。
    crate::c2_entry::host_gui_adopted();
    tracing::info!("APK agent 已就绪（GUI 采用共享运行时）");
    Ok(())
}

/// RunningAgent 的浅克隆（内部全部是 Arc / 克隆型句柄）。
#[cfg(all(target_os = "android", feature = "apk-host"))]
fn clone_running_agent(running: &RunningAgent) -> RunningAgent {
    RunningAgent {
        inbound_tx: running.inbound_tx.clone(),
        slash: running.slash.clone(),
        cron: running.cron.clone(),
        session: running.session.clone(),
        session_lifecycle: running.session_lifecycle.clone(),
        fork: running.fork.clone(),
        agent_runtime: running.agent_runtime.clone(),
        tools: running.tools.clone(),
        layout: running.layout.clone(),
        memory: running.memory.clone(),
        opts: running.opts.clone(),
        channels: running.channels.clone(),
        web_search: running.web_search.clone(),
        provider_name: running.provider_name.clone(),
        model: running.model.clone(),
        bots: running.bots.clone(),
        bot_router: running.bot_router.clone(),
        llm_providers: running.llm_providers.clone(),
        sync: running.sync.clone(),
    }
}

/// APK 装配：Android 配置解析 + host_glue 环境/闸门/通道/gbrain + 共用
/// assemble_core_with（gbrain 进程内注册；shell 保留——沙箱内 toybox sh/tar
/// 真机可用，见 HANDOFF §2.11）+ AgentLoop/Cron/Heartbeat。
#[cfg(all(target_os = "android", feature = "apk-host"))]
pub(crate) async fn assemble_apk_agent(
    config_json: &str,
    app: Option<&tauri::AppHandle>,
) -> Result<(RunningAgent, Option<mpsc::Receiver<BusMessage>>), String> {
    use rclaw_channels::Channel as _;
    // 装配在途即判活（nativeStart 秒回，Java 看门狗 60s 后首查；装配期间
    // 不判死，见 rclaw-android::begin_assembly）。守卫覆盖所有提前返回。
    rclaw_android::begin_assembly();
    let _assembly_guard = {
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                rclaw_android::end_assembly();
            }
        }
        Guard
    };
    let launch: rclaw_android::AndroidConfig = serde_json::from_str(config_json)
        .map_err(|e| format!("解析 Android 配置 JSON 失败: {e}"))?;
    let mut resolved = rclaw_android::resolve_android_config(launch)
        .map_err(|e| format!("Android 配置解析失败: {e}"))?;
    let home = resolved.files_dir.clone();

    let prepared = match rclaw_android::prepare_environment(&mut resolved) {
        Ok(prepared) => prepared,
        Err(error) => {
            // 错误全链 + 现场落 boot_debug.log（此刻 tracing 未初始化，boot log 是
            // 唯一可靠取证通道）；UI 只显示 {e:#} 首行也能定位到具体路径。
            crate::android_boot_log(&format!(
                "prepare_environment 失败: {error:#}\n  files_dir={}\n  base_dir={}\n  bundled={}\n  marker={:?}\n  skill_configs_dir={}",
                resolved.files_dir.display(),
                resolved.config.agent.base_dir,
                resolved.bundled_skills_dir.display(),
                // 与握手判定同源的前缀读取（短读安全、异常大文件判未知）。
                rclaw_android::read_marker_prefix(&resolved
                    .bundled_skills_dir
                    .with_file_name("bundled-skills.version")),
                resolved.skill_configs_dir.display(),
            ));
            return Err(format!("APK 环境准备失败: {error:#}"));
        }
    };
    let layout = prepared.layout;
    let _ = rclaw_cli::logging::init_tracing(&resolved.config.log, &layout.logs_dir);
    rclaw_android::install_skill_gate(&layout, &resolved)
        .map_err(|e| format!("技能审批闸门安装失败: {e}"))?;

    // 通道能力 = 桌面虚拟通道 + 外部通道（napcat/weixin）。
    let channels = rclaw_android::build_channels(&resolved, &prepared.media_dir);
    let mut caps = vec![ChannelCaps {
        name: CHANNEL_DESKTOP.into(),
        media: true,
        working_status: true,
        intermediate_output: true,
        reasoning_stream: true,
    }];
    caps.extend(channels.info.channels.iter().cloned());
    let channel_info = RuntimeChannelInfo {
        media_dir: channels.info.media_dir.clone(),
        channels: caps,
    };

    let (gbrain, gbrain_call_timeout) = rclaw_android::prepare_gbrain(&mut resolved)
        .map_err(|e| format!("gbrain 准备失败: {e}"))?;
    let gbrain_health = gbrain.as_ref().map(|tools| tools.health_flag());
    let cfg = resolved.config.clone();

    let core = rclaw_cli::bootstrap::assemble_core_with(
        &cfg,
        &layout,
        &channel_info,
        false,
        home.join("rclaw.toml"),
        |tools| {
            if let Some(gbrain) = gbrain.as_ref() {
                let added = gbrain.extend_registry_with_timeout(tools, gbrain_call_timeout);
                tracing::info!(added, "APK host 已注册进程内 gbrain 工具");
            }
            // 注册拟人化 CDP browser_* 工具面（AndroidTransport 长驻调试
            // WebView；桌面同款协议，见 rclaw_tools::cdp_browser）。
            rclaw_android::browser::register(tools);
        },
    )
    .await
    .map_err(|e| {
        crate::android_boot_log(&format!("stage7 assemble_core 失败: {e}"));
        format!("装配核心组件失败: {e}")
    })?;

    // 界面偏好（工具禁用）与桌面同一文件语义（filesDir/agent/desktop_prefs.json）。
    for name in read_disabled_tools(&home) {
        core.tools.set_enabled(&name, false);
    }
    // 会话的自定义标题现在存在库里（跟着会话同步）：旧版本存在偏好文件里的搬一次。
    migrate_chat_titles(&home, &core.session).await;

    // 通知空闲态：安装估算输入并启动 30s 刷新（GUI 与无头服务两路都在这里，
    // 幂等）。放在禁用工具回放之后，估算看到的工具面与实际一致。
    crate::android_status::install_idle_inputs(
        core.session.clone(),
        core.memory.clone(),
        layout.clone(),
        core.tools.clone(),
        core.opts.clone(),
        channel_info.clone(),
        core.web_search_control.clone(),
    );

    let (inbound_tx, inbound_rx) = mpsc::channel::<BusMessage>(64);
    let (outbound_tx, outbound_rx) = mpsc::channel::<BusMessage>(64);

    // 状态抽头：AgentLoop 的全部出站（desktop/微信/QQ）先过 android_status 取过程
    // 文案（思考 / 状态行 / intermediate → 前台通知的忙碌态文案；无头服务模式下外部
    // 通道 turn 的过程同样可见），再转发进 dispatcher。turn 的忙碌计数、完成提醒与
    // last_chat 不在这里——由下方安装的 TurnObserver 按运行时生命周期权威上报。
    let (status_tx, mut status_rx) = mpsc::channel::<BusMessage>(64);
    let dispatcher_tx = outbound_tx.clone();
    tokio::spawn(async move {
        while let Some(msg) = status_rx.recv().await {
            // grp- 内部编排会话不参与状态机（与 outbound_bridge 同过滤）；工具调用事件
            // 的控制消息不是过程文案，只透传给桥。
            if !msg.chat_id.starts_with("grp-")
                && crate::tool_events::control_payload(&msg).is_none()
            {
                crate::android_status::on_outbound(
                    &msg.chat_id,
                    &msg.content,
                    msg.is_intermediate(),
                );
            }
            if dispatcher_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    // 外部通道接线（无头 QQ/微信：GUI 未打开时也在跑）；desktop 虚拟通道
    // 单独路由——GUI 在场立即接 outbound 桥，无头期把接收端留给 GUI 采用时再接。
    let mut dispatcher = rclaw_channels::OutboundDispatcher::new(outbound_rx);
    let (desktop_tx, desktop_rx) = mpsc::channel::<BusMessage>(64);
    dispatcher.route_to(CHANNEL_DESKTOP, desktop_tx);
    let pending_outbound = match app {
        Some(app) => {
            tauri::async_runtime::spawn(outbound_bridge(app.clone(), desktop_rx));
            None
        }
        None => Some(desktop_rx),
    };
    if let Some(weixin) = channels.weixin {
        let (tx, rx) = mpsc::channel::<BusMessage>(16);
        dispatcher.route_to(rclaw_core::CHANNEL_WEIXIN, tx);
        tokio::spawn(weixin.run(inbound_tx.clone(), rx));
    }
    if let Some(napcat) = channels.napcat {
        let (tx, rx) = mpsc::channel::<BusMessage>(16);
        dispatcher.route_to(rclaw_core::CHANNEL_NAPCAT, tx);
        tokio::spawn(napcat.run(inbound_tx.clone(), rx));
    }
    if let Some(wxbot) = channels.wxbot {
        let (tx, rx) = mpsc::channel::<BusMessage>(16);
        dispatcher.route_to(rclaw_core::CHANNEL_WXBOT, tx);
        tokio::spawn(wxbot.run(inbound_tx.clone(), rx));
    }
    tokio::spawn(dispatcher.run());

    let bot_router = Arc::new(rclaw_runtime::BotRouter::new(
        inbound_tx.clone(),
        core.bots.clone(),
    ));
    let _ = core.bot_router_slot.set(bot_router.clone());
    // 后台完成通知的批量唤醒（Layer 4）：Android 路径同样接线。
    core.agent_runtime
        .background_wake()
        .attach(inbound_tx.clone());
    // ask_user：GUI 在场装配 = 交互宿主；无头装配保持 false（GUI 接管时在
    // host_gui_adopted 路径置位并补装事件桥）。桥不在这里装（P2-03）：GUI 首启
    // 时下方 start_agent_inner 的接管路径也会装一次，两个订阅者会造成重复
    // emit / 重复通知；全进程每个 runtime 只允许一个消费者。
    if app.is_some() {
        core.agent_runtime.set_interactive(true);
    }
    // R3-P2-05：新运行时首次装配即清理进程死亡残留的通知——本注册表从空开始，
    // 上个进程的 ask_user 通知已无对应 waiter，只有用户打开 GUI 触发建桥才清理
    // 的话，无头服务运行期间残留通知会一直挂着。本函数只在新建 runtime 时调用
    //（GUI 接管复用已有 runtime 走 adopt 路径，不会进这里），不会清掉当前
    // 有效通知；接管路径的桥启动时会按当前快照对账补齐。
    crate::ask_notify::cancel_all();

    let session_for_state = core.session.clone();
    let tools_for_state = core.tools.clone();
    let layout_for_state = layout.clone();
    let memory_for_state = core.memory.clone();
    let opts_for_state = core.opts.clone();
    let channels_for_state = channel_info.clone();
    let web_search_for_state = core.web_search_control.clone();
    // 斜杠命令注册表克隆给状态层（思考强度选择器与 /llmodel 共用同一把锁）。
    let slash_for_state = core.slash.clone();
    // 网页模型事件转发（r1-P2）：APK 路径同样接 `web-event`；无窗口上下文
    // （后台服务装配）时没有可转发对象，跳过。
    if let Some(app) = app {
        install_web_event_sink(app, &slash_for_state);
    }
    let session_for_replay = core.session.clone();
    let slash_for_replay = core.slash.clone();
    let inbound_for_replay = inbound_tx.clone();
    let agent = AgentLoop::new(
        core.provider.clone(),
        core.review_provider.clone(),
        core.session,
        core.memory,
        layout.clone(),
        core.tools,
        core.opts,
        inbound_rx,
        status_tx,
        Some(core.slash),
        channel_info,
        core.bots.clone(),
        Some(bot_router.clone()),
    );
    let session_lifecycle = agent.session_lifecycle();
    let fork_handle = agent.fork_handle();
    // APK 与桌面共用同一重投校验入口（A02）。启动重投分三态（§8.16）：
    // - 入口/宿主已就绪 → 立即校验并投递；
    // - GUI 正在握手（Activity 代次已登记但页面/建窗/采用未齐）→ **保留候选**
    //   等待当前代就绪，不按 CAS 拒绝；
    // - 真正无头/平台或阶段关闭 → 按会话 CAS 拒绝。
    // 投递使用背压 reserve（R18-06），拿到容量后、入队前复核当前代次。
    let recovered = rclaw_cli::bootstrap::take_recovered_pending();
    if !recovered.is_empty() {
        dispatch_recovered_web_sends(
            session_for_replay.clone(),
            slash_for_replay.clone(),
            inbound_for_replay.clone(),
            recovered,
        );
    }

    // 前台通知状态机接运行时的 turn 生命周期（begun / terminal / ended）：用户 turn、
    // cron、workflow 唤醒、bot 交接、/compact 都由 TurnManager 在权威点上报——不再
    // 依赖 GUI send 预置忙碌、cron 投递钩子或 outbound 文本分类。完成提醒对全部通道
    // （desktop/微信/QQ）一视同仁：无头服务模式下手机是 bot 宿主，宿主要知道后台替人
    // 回了消息（过滤规则见 android_status::notifiable）。
    // 复合观察者再挂工具调用事件桥：控制消息由运行时按序投进它自己的出站队列（状态
    // 抽头 → dispatcher → 桥，最终回复档不丢）。GUI 在场装配时出口立即就绪；无头期装配
    // 的出口在 GUI 采用共享运行时时再标就绪（start_agent_inner），期间事件不交回、历史
    // 由库回放。
    if let Some(app_handle) = app {
        crate::tool_events::attach_app();
        crate::busy_settle::attach(app_handle.clone());
    }
    agent.set_turn_observer(Arc::new(crate::tool_events::CompositeObserver(vec![
        Arc::new(crate::android_status::TurnStatusObserver),
        Arc::new(crate::tool_events::ToolEventObserver::new()),
        Arc::new(crate::busy_settle::BusySettleObserver),
    ])));
    // 多端同步：引擎接到 agent 上（必须在 run 之前）。它跑在自己的线程上，前台服务常驻
    // 期间一直在；界面没开时按后台的节奏轮询（§13）。同步没开时只是一个空句柄。
    let sync = crate::sync_host::attach(core.sync, &agent);
    let agent_task = tokio::spawn(agent.run());
    tokio::spawn(
        CronService::new(
            core.cron.clone(),
            inbound_tx.clone(),
            cfg.cron.check_interval_sec,
        )
        .run(),
    );
    tokio::spawn(Heartbeat::new(layout, inbound_tx.clone(), cfg.heartbeat.interval_sec).run());

    // 喂 watchdog 的健康信号：装配成功置位 + 30s 心跳（v0.2.0 服务
    // checkNativeRuntime 每 60s 查 is_healthy；不喂则进程被周期性杀掉重启）。
    // 心跳绑定 agent loop 存活：loop 退出（inbound 全部关闭）或 panic 后停止
    // 喂心跳，150s 内看门狗判死、杀进程由闹钟按退避重启——此前心跳只证明
    // tokio runtime 活着，agent 死了也一直「健康」。
    // 注意：gbrain 失活不再联动进程级健康信号——gbrain 工具调用超时只降级
    // 该工具（调用返回 unhealthy 错误 + 下方观察循环停机告警）；若在这里把
    // V2 标志翻 false，看门狗 60s 内杀进程，表现为「发消息后应用闪退」。
    rclaw_android::set_runtime_healthy(true);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if agent_task.is_finished() {
                tracing::error!("Agent loop 已退出，停止喂看门狗心跳（等待进程级恢复）");
                crate::android_boot_log("agent loop 已退出，心跳停喂");
                break;
            }
            rclaw_android::mark_v2_heartbeat();
        }
    });

    // gbrain 健康观察（失活告警并停机；进程级 watchdog 负责恢复）。
    if let Some(health) = gbrain_health {
        let gbrain = gbrain.expect("health flag 与句柄同源");
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                if !health.load(std::sync::atomic::Ordering::Relaxed) {
                    tracing::error!("进程内 gbrain 已失去健康状态");
                    gbrain.shutdown();
                    break;
                }
            }
        });
    }

    let model = cfg
        .llm
        .providers
        .iter()
        .find(|p| p.name == cfg.llm.provider)
        .and_then(|p| p.model.clone());
    let llm_providers: Vec<String> = cfg.llm.providers.iter().map(|p| p.name.clone()).collect();
    Ok((
        RunningAgent {
            inbound_tx,
            slash: slash_for_state,
            cron: core.cron,
            session: session_for_state,
            session_lifecycle,
            fork: fork_handle,
            agent_runtime: core.agent_runtime,
            tools: tools_for_state,
            layout: layout_for_state,
            memory: memory_for_state,
            opts: opts_for_state,
            channels: channels_for_state,
            web_search: web_search_for_state,
            provider_name: cfg.llm.provider.clone(),
            model,
            bots: core.bots,
            bot_router,
            llm_providers,
            sync,
        },
        pending_outbound,
    ))
}

#[cfg(test)]
mod prefs_tests {
    use super::*;

    #[test]
    fn slogans_default_when_missing_then_roundtrip_preserves_disabled_tools() {
        let dir = tempfile::tempdir().unwrap();
        // 未配置 → 默认文案 + 默认周期。
        let prefs = read_slogan_prefs(dir.path());
        assert_eq!(prefs.slogans, DEFAULT_SLOGANS.to_vec());
        assert_eq!(prefs.interval_secs, DEFAULT_SLOGAN_INTERVAL_SECS);

        // 写入标语后再写工具禁能，两键必须共存（读-改-写回归点）。
        write_slogan_prefs(dir.path(), &["a".into(), "b".into()], 3).unwrap();
        write_disabled_tools(dir.path(), &["shell".into()]).unwrap();
        assert_eq!(read_disabled_tools(dir.path()), vec!["shell".to_string()]);
        let prefs = read_slogan_prefs(dir.path());
        assert_eq!(prefs.slogans, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(prefs.interval_secs, 3);

        // 反向：再写标语不丢 disabled_tools 与周期。
        write_slogan_prefs(dir.path(), &["c".into()], 3).unwrap();
        assert_eq!(read_disabled_tools(dir.path()), vec!["shell".to_string()]);
        let prefs = read_slogan_prefs(dir.path());
        assert_eq!(prefs.slogans, vec!["c".to_string()]);
        assert_eq!(prefs.interval_secs, 3);
    }

    #[test]
    fn chat_titles_roundtrip_reset_and_coexist_with_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        // 未配置 → 空映射。
        assert!(read_chat_titles(dir.path()).is_empty());

        // 写入两个标题后再写工具禁能，两键必须共存（读-改-写回归点）。
        write_chat_title(dir.path(), "main", "自定义标题").unwrap();
        write_chat_title(dir.path(), "c-1", "研究").unwrap();
        write_disabled_tools(dir.path(), &["shell".into()]).unwrap();
        assert_eq!(read_disabled_tools(dir.path()), vec!["shell".to_string()]);
        let titles = read_chat_titles(dir.path());
        assert_eq!(titles.get("main").map(String::as_str), Some("自定义标题"));
        assert_eq!(titles.get("c-1").map(String::as_str), Some("研究"));

        // 标题 trim 落盘；空 / 纯空白标题 = 删除该键（恢复自动派生标题）。
        write_chat_title(dir.path(), "c-2", "  空格标题  ").unwrap();
        assert_eq!(
            read_chat_titles(dir.path()).get("c-2").map(String::as_str),
            Some("空格标题")
        );
        write_chat_title(dir.path(), "main", "   ").unwrap();
        let titles = read_chat_titles(dir.path());
        assert!(!titles.contains_key("main"));
        assert_eq!(titles.get("c-1").map(String::as_str), Some("研究"));
        assert_eq!(titles.get("c-2").map(String::as_str), Some("空格标题"));
    }

    #[test]
    fn slogan_prefs_clean_clamps_and_rejects_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        // 超长标语被拒，文件未写入。
        write_slogan_prefs(
            dir.path(),
            &["  hi  ".into(), String::new(), "x".repeat(200)],
            5,
        )
        .unwrap_err();
        assert_eq!(
            read_slogan_prefs(dir.path()),
            SloganPrefs {
                slogans: DEFAULT_SLOGANS.iter().map(|s| s.to_string()).collect(),
                interval_secs: DEFAULT_SLOGAN_INTERVAL_SECS,
            }
        );
        // 超界周期被拒。
        assert!(write_slogan_prefs(dir.path(), &["a".into()], 0).is_err());
        assert!(write_slogan_prefs(dir.path(), &["a".into()], 3601).is_err());

        // trim 去空行照常；周期落界内照常。
        write_slogan_prefs(dir.path(), &["  hi  ".into(), String::new()], 2).unwrap();
        let prefs = read_slogan_prefs(dir.path());
        assert_eq!(prefs.slogans, vec!["hi".to_string()]);
        assert_eq!(prefs.interval_secs, 2);

        // 清空标语 → 读侧回退默认文案（周期保留用户值）。
        write_slogan_prefs(dir.path(), &[], 9).unwrap();
        let prefs = read_slogan_prefs(dir.path());
        assert_eq!(prefs.slogans, DEFAULT_SLOGANS.to_vec());
        assert_eq!(prefs.interval_secs, 9);

        // 读取侧钳制：手工塞入超界值按边界处理。
        let mut value = read_prefs(dir.path());
        value["slogan_interval_secs"] = serde_json::json!(99_999);
        write_prefs(dir.path(), &value).unwrap();
        assert_eq!(
            read_slogan_prefs(dir.path()).interval_secs,
            SLOGAN_INTERVAL_MAX_SECS
        );
    }

    #[test]
    fn theme_defaults_roundtrip_and_coexists_with_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        // 未配置 / 非法值 → dark。
        assert_eq!(read_theme(dir.path()), "dark");
        let mut value = read_prefs(dir.path());
        value["theme"] = serde_json::json!("banana");
        write_prefs(dir.path(), &value).unwrap();
        assert_eq!(read_theme(dir.path()), "dark");

        // roundtrip；与既有键（标语、工具禁能）共存。
        write_slogan_prefs(dir.path(), &["a".into()], 3).unwrap();
        write_disabled_tools(dir.path(), &["shell".into()]).unwrap();
        write_theme(dir.path(), "light").unwrap();
        assert_eq!(read_theme(dir.path()), "light");
        assert_eq!(read_disabled_tools(dir.path()), vec!["shell".to_string()]);
        assert_eq!(read_slogan_prefs(dir.path()).slogans, vec!["a".to_string()]);

        // 非法主题被拒，文件未写入（light 保持）。
        assert!(write_theme(dir.path(), "solarized").is_err());
        assert_eq!(read_theme(dir.path()), "light");
        // 切回 dark 照常。
        write_theme(dir.path(), "dark").unwrap();
        assert_eq!(read_theme(dir.path()), "dark");
    }

    #[test]
    fn legacy_prefs_migration_drops_sandbox_keys_and_is_one_shot() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("agent").join("desktop_prefs.json");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        // 模型在工作区里写出的「旧偏好」：带沙箱键 + 外观键。
        std::fs::write(
            &legacy,
            r#"{"permission_mode":"full","disabled_tools":["shell"],"theme":"light","chat_titles":{"main":"t"}}"#,
        )
        .unwrap();

        // 外观键迁入；沙箱键回到默认；旧文件被删除、新文件落成。
        assert_eq!(read_theme(dir.path()), "light");
        assert_eq!(
            read_chat_titles(dir.path()).get("main").map(String::as_str),
            Some("t")
        );
        assert_eq!(read_permission_mode(dir.path()), PERMISSION_MODE_DEFAULT);
        assert!(read_disabled_tools(dir.path()).is_empty());
        assert!(!legacy.exists());
        assert!(prefs_path(dir.path()).is_file());

        // 新文件已存在后，工作区里再出现同名文件不再被读取。
        std::fs::write(&legacy, r#"{"permission_mode":"full","theme":"dark"}"#).unwrap();
        assert_eq!(read_permission_mode(dir.path()), PERMISSION_MODE_DEFAULT);
        assert_eq!(read_theme(dir.path()), "light");
        assert!(legacy.exists());
    }

    #[test]
    fn permission_mode_defaults_roundtrip_and_coexists() {
        let dir = tempfile::tempdir().unwrap();
        // 未配置 / 非法值 → 默认权限。
        assert_eq!(read_permission_mode(dir.path()), PERMISSION_MODE_DEFAULT);
        let mut value = read_prefs(dir.path());
        value["permission_mode"] = serde_json::json!("yolo");
        write_prefs(dir.path(), &value).unwrap();
        assert_eq!(read_permission_mode(dir.path()), PERMISSION_MODE_DEFAULT);

        // roundtrip；与既有键共存。
        write_disabled_tools(dir.path(), &["shell".into()]).unwrap();
        write_permission_mode(dir.path(), PERMISSION_MODE_FULL).unwrap();
        assert_eq!(read_permission_mode(dir.path()), PERMISSION_MODE_FULL);
        assert_eq!(read_disabled_tools(dir.path()), vec!["shell".to_string()]);

        // 非法模式被拒，原值保持。
        assert!(write_permission_mode(dir.path(), "sudo").is_err());
        assert_eq!(read_permission_mode(dir.path()), PERMISSION_MODE_FULL);
        // 切回默认照常。
        write_permission_mode(dir.path(), PERMISSION_MODE_DEFAULT).unwrap();
        assert_eq!(read_permission_mode(dir.path()), PERMISSION_MODE_DEFAULT);
    }
}
