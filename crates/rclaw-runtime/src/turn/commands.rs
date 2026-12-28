use super::*;

use crate::slash::CommandOutcome;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeCommand {
    Cancel,
    Context,
    Skills,
    Tools,
    Clear,
    Log,
    Compact,
    Rewind,
    Fork,
    Goal,
    Export,
    Sync,
}

/// 提取会把新目标写入 kv 并继续进入 turn 的 `/goal <目标>` 命令正文
/// （与命令分发共用 canonical parser：支持 `/GOAL`、`/ GOAL` 等大小写/空白变体）。
pub(super) fn goal_replacement_objective(content: &str) -> Option<&str> {
    let trimmed = content.trim();
    if RuntimeCommand::parse(trimmed) != Some(RuntimeCommand::Goal) {
        return None;
    }
    match super::parse_goal_command(trimmed) {
        super::GoalCommand::Set(objective) if objective.chars().count() <= 2000 => Some(objective),
        _ => None,
    }
}

/// 是否是运行时认识的**本地控制命令**（`/cancel`、`/context`、`/compact`…）。
///
/// 只有这些命令允许不带发送票据进入：其它斜杠文本按普通正文处理，必须有票。
pub fn is_control_command(content: &str) -> bool {
    RuntimeCommand::parse(content).is_some()
}

/// C2 控制命令前置分类：UI 分流、`send_message` 守卫、启动重投共用同一份规则。
///
/// 分类只回答「这条原文会走哪条路径」，不是审批凭据：`send_message` 仍按提交原文
/// 自行复核。Web 准入只对真正会外发的类别生效，本地控制命令在入口关闭时照常可用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandClass {
    /// 普通消息 / 未知斜杠：走冻结、票据与 Web 准入。
    Ordinary,
    /// 只在本地执行：不需票据、不建 pending、不外发。
    LocalOnly,
    /// `/compact`：免票，但走来源准入与材料准备。
    Compact,
    /// `/goal <合法目标>`：写入成功后按普通消息准入。
    StartsTurn,
    /// Web 禁止、付费可跑（带参 `/workflow`）。
    WebForbidden,
}

/// 按提交原文分类（与运行时实际分发使用同一套命令头解析）。
pub fn classify_command(content: &str) -> CommandClass {
    let trimmed = content.trim();
    if !trimmed.starts_with('/') {
        return CommandClass::Ordinary;
    }
    if let Some(command) = RuntimeCommand::parse(trimmed) {
        return match command {
            RuntimeCommand::Compact => CommandClass::Compact,
            RuntimeCommand::Goal => match super::parse_goal_command(trimmed) {
                super::GoalCommand::Show
                | super::GoalCommand::Clear
                | super::GoalCommand::Pause
                | super::GoalCommand::Resume => CommandClass::LocalOnly,
                // 超长目标在运行时只回执（`handle_goal`），不进入 turn。
                super::GoalCommand::Set(objective) if objective.chars().count() > 2000 => {
                    CommandClass::LocalOnly
                }
                super::GoalCommand::Set(_) => CommandClass::StartsTurn,
            },
            _ => CommandClass::LocalOnly,
        };
    }
    // `/llmodel`、`/search`、`/searchfallback`、`/help` 只改本机状态或只读回执。
    // 命令头口径与 `RuntimeCommand::parse`/`SlashRegistry::try_handle` 完全一致：
    // 只剥一个 `/` 再跳过空白。`//help` 在运行时不是命令（按普通正文进模型），
    // 这里也不能分类成 LocalOnly——否则免票规则会比实际分发更宽。
    let Some(rest) = trimmed.strip_prefix('/') else {
        return CommandClass::Ordinary;
    };
    let rest = rest.trim_start();
    let name = rest.split_whitespace().next().unwrap_or("");
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "llmodel" | "search" | "searchfallback" | "help"
    ) {
        return CommandClass::LocalOnly;
    }
    // `/workflow`：无参是用法提示（本地），带参在 Web 上禁止（付费可跑）。
    match super::workflow_expansion_of_text(trimmed) {
        super::WorkflowExpansion::Expanded(_) => CommandClass::WebForbidden,
        super::WorkflowExpansion::Usage => CommandClass::LocalOnly,
        super::WorkflowExpansion::NotWorkflow => CommandClass::Ordinary,
    }
}

impl RuntimeCommand {
    fn parse(content: &str) -> Option<Self> {
        let rest = content.trim().strip_prefix('/')?.trim_start();
        let name = rest.split_whitespace().next().unwrap_or("");
        match name.to_ascii_lowercase().as_str() {
            "sync" => Some(Self::Sync),
            "cancel" => Some(Self::Cancel),
            "context" => Some(Self::Context),
            "skills" => Some(Self::Skills),
            "tools" => Some(Self::Tools),
            "clear" => Some(Self::Clear),
            "log" => Some(Self::Log),
            "compact" => Some(Self::Compact),
            "rewind" => Some(Self::Rewind),
            "fork" => Some(Self::Fork),
            "goal" => Some(Self::Goal),
            "export" => Some(Self::Export),
            _ => None,
        }
    }

    /// 是否属于「影响全局 / 外泄数据」的命令：清空全部会话与长期记忆、读取或删除日志、
    /// 回滚工作区文件、Skill 生命周期变更、导出全部会话、多端同步的状态与控制。这些命令
    /// 只认 [`is_privileged`] 的会话。`/cancel`、`/context`、`/compact`、`/goal`、`/tools`、
    /// `/fork`、单会话 `/export`、只读 `/skills list|status|help` 仍对所有用户开放。
    fn requires_privilege(self, content: &str) -> bool {
        // 与 `RuntimeCommand::parse` 同一命令头口径（`/` 后可有空白）：按去掉命令名
        // 后的第一个参数判定，否则 `/ skills pin`、`/ export all` 会被 `nth(1)`
        // 读成命令名本身而绕过特权门（R9 P0-01）。
        let after_slash = content
            .trim()
            .strip_prefix('/')
            .map(str::trim_start)
            .unwrap_or_else(|| content.trim());
        let mut words = after_slash.split_whitespace();
        let _command = words.next();
        let first_arg = words
            .next()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        match self {
            Self::Clear | Self::Log | Self::Rewind | Self::Sync => true,
            Self::Skills => matches!(
                first_arg.as_str(),
                "pin" | "unpin" | "adopt" | "restore" | "curate"
            ),
            Self::Export => super::export_all_requested(content),
            Self::Cancel
            | Self::Context
            | Self::Tools
            | Self::Compact
            | Self::Fork
            | Self::Goal => false,
        }
    }
}

/// 本机通道（cli / desktop 虚拟通道）或通道层已提升为 [`ToolAccess::Unrestricted`] 的消息
/// （如 napcat `max_from` 私聊）才算特权会话。外部通道（QQ 群成员、allow 名单里的普通
/// 用户、微信等）默认 `Sandboxed`：允许聊天不等于允许一句 `/clear confirm` 抹掉所有人的
/// 会话与记忆、用 `/log get` 把含他人输入的日志拉到自己聊天里。
fn is_privileged(msg: &BusMessage) -> bool {
    // 桌面虚拟通道名由 rclaw-desktop 定义（`CHANNEL_DESKTOP = "desktop"`），runtime 不依赖
    // 该 crate，这里按字面量比对（与 rclaw-channels 的路由一致）。
    msg.tool_access() == rclaw_core::ToolAccess::Unrestricted
        || msg.channel == CHANNEL_CLI
        || msg.channel == "desktop"
}

/// 路由层命令分发结果。
pub(super) enum DispatchOutcome {
    /// 未知斜杠 / 普通消息：继续走插队或新 turn。
    NotHandled,
    /// 命令已执行并完成结果分发：`route` 直接返回。
    Handled,
    /// 命令已产生状态副作用，但这条消息还要作为 turn 输入继续路由（`/goal <文本>`：
    /// 目标已落库，消息已展开为「立即开工」的模型输入）。
    StartTurn(Box<BusMessage>),
}

/// 提交会话记录见证（R6 P1-02/P1-03）：异步/事务入口用它把「记录未变」复核
/// 推进到实际读取/写入点。`Any` = 旧入口无见证（保持原行为）。
#[derive(Clone, Copy)]
pub(super) enum RecordWitness {
    Any,
    Exact(i64),
    Absent,
}

/// C2（R4 P1-05）：控制命令的提交记录身份在首个会话级副作用前复核。
///
/// 没有提交身份（旧入口/无期望）不做额外约束；有期望时记录必须仍是同一条
/// （`require_absent` = 提交时要求会话尚不存在）。
///
/// Web 首发（R5 P1-01）：提交事务先创建会话行再签票，提交前冻结的「缺席」在
/// dispatch 时必然看得到这条新行。此时用**本次发送票据**反查其用户行所属会话，
/// 证明当前会话行正是这次提交创建的；票据失效/会话按不同记录重建都会失配。
///
/// 返回值是后续读取/写入要沿用的见证（R6 P1-02）：`Exact(id)`/`Absent` 直接交给
/// 存储层在同一个读快照/事务里复核，避免「复核完到实际读取之间」的窗口。
fn control_record_identity_ok(
    manager: &TurnManager,
    channel: &str,
    chat_id: &str,
    expected: Option<i64>,
    require_absent: bool,
    web_send_id: Option<&str>,
) -> Result<RecordWitness, String> {
    if expected.is_none() && !require_absent {
        return Ok(RecordWitness::Any);
    }
    let actual = manager
        .session
        .session_row_id(channel, chat_id)
        .map_err(|error| format!("校验会话记录失败: {error}"))?;
    if let Some(expected) = expected {
        if actual == Some(expected) {
            return Ok(RecordWitness::Exact(expected));
        }
    } else if actual.is_none() {
        // 提交时要求缺席、现在仍缺席：后续读取/写入必须保持这一约束。
        return Ok(RecordWitness::Absent);
    }
    if expected.is_none() && require_absent {
        if let Some(send_id) = web_send_id {
            if let Ok(Some(binding)) = manager.session.pending_turn_binding(send_id) {
                if binding.channel == channel
                    && binding.chat_id == chat_id
                    && binding.session_row_id == actual
                    && actual.is_some()
                {
                    return Ok(RecordWitness::Exact(
                        binding.session_row_id.unwrap_or_default(),
                    ));
                }
            }
        }
    }
    Err("会话记录已变化，命令未执行".to_string())
}

/// 在进入活动 turn 路由前处理所有即时命令。
///
/// [`DispatchOutcome::Handled`] 表示命令已执行并完成结果分发；[`NotHandled`] 表示未知
/// 斜杠或普通消息，继续走插队或新 turn；[`StartTurn`] 表示命令的副作用已完成，但当前
/// 消息要作为 turn 输入继续交给 `route` 的既有 active/spawn 逻辑。状态依赖、优先级与
/// outbound 语义全部封装在这里。
///
/// [`NotHandled`]: DispatchOutcome::NotHandled
/// [`StartTurn`]: DispatchOutcome::StartTurn
pub(super) async fn dispatch(manager: &Arc<TurnManager>, msg: &BusMessage) -> DispatchOutcome {
    match msg.source() {
        MessageSource::User => {}
        MessageSource::Control => {
            // 宿主的取消控制帧：只认 /cancel，静默取消（不回执、不落库）。
            // 带 handoff 身份时只取消那一次交接；无身份才按会话级处理。
            if matches!(
                RuntimeCommand::parse(&msg.content),
                Some(RuntimeCommand::Cancel)
            ) {
                match msg.handoff_id() {
                    Some(handoff_id) => {
                        manager.active_cancel_handoff(&msg.channel, &msg.chat_id, handoff_id);
                    }
                    None => {
                        manager.active_cancel_session(&msg.channel, &msg.chat_id);
                    }
                }
            }
            return DispatchOutcome::Handled;
        }
        _ => return DispatchOutcome::NotHandled,
    }

    if let Some(command) = RuntimeCommand::parse(&msg.content) {
        // 命令准入核验（/cancel 的控制语义除外——它允许处理缺行会话）：
        // route 预检与本写入之间，「删除 + 同键导入」可能完整走完，预检结果
        // 不构成授权。行域标记是内存判定（删除路径全量登记，含批量级联换代
        // 分支），绑定旧行/未绑定的消息在此拒绝并给终止回执。
        if command != RuntimeCommand::Cancel
            && manager.deleted_blocks(&msg.channel, &msg.chat_id, msg.expected_record_id())
        {
            manager.reject_deleted_detached(msg);
            return DispatchOutcome::Handled;
        }
        if command.requires_privilege(&msg.content) && !is_privileged(msg) {
            tracing::warn!(
                "拒绝非特权会话 {}:{} 的运行时命令 {}",
                msg.channel,
                msg.chat_id,
                msg.content.trim()
            );
            manager
                .send_command_reply_ref(
                    &msg.channel,
                    &msg.chat_id,
                    "权限不足：该命令会影响全部会话或工作区，只能在本机（cli / desktop）或已授权的管理员会话中执行。"
                        .to_string(),
                    msg.client_ref(),
                )
                .await;
            return DispatchOutcome::Handled;
        }
        let record_identity = (msg.submit_record(), msg.submit_record_absent());
        let text_web_send_id = msg.web_send_id().map(str::to_string);
        // R7 P1-02：`/export all` 是全局操作，不按来源会话记录做提交门。
        let export_all =
            matches!(command, RuntimeCommand::Export) && super::export_all_requested(&msg.content);
        let needs_record_check = !export_all
            && matches!(
                command,
                RuntimeCommand::Clear
                    | RuntimeCommand::Log
                    | RuntimeCommand::Rewind
                    | RuntimeCommand::Fork
                    | RuntimeCommand::Export
                    | RuntimeCommand::Sync
                    | RuntimeCommand::Compact
                    | RuntimeCommand::Goal
            );
        let record_witness = if needs_record_check {
            match control_record_identity_ok(
                manager,
                &msg.channel,
                &msg.chat_id,
                record_identity.0,
                record_identity.1,
                msg.web_send_id(),
            ) {
                Ok(witness) => witness,
                Err(error) => {
                    // R6 P1-03：记录门失配也要先收口仍 pending 的 Web 票，再回执。
                    // 回执带提交关联（P1-3）：迟到的拒绝按提交结算，不解后到
                    // 提交的忙碌态。
                    manager.reject_pending_web_ticket(msg);
                    manager
                        .send_command_reply_ref(&msg.channel, &msg.chat_id, error, msg.client_ref())
                        .await;
                    return DispatchOutcome::Handled;
                }
            }
        } else {
            RecordWitness::Any
        };
        let response = match command {
            RuntimeCommand::Cancel => {
                manager.route_cancel(TurnKey::from_msg(msg)).await;
                return DispatchOutcome::Handled;
            }
            RuntimeCommand::Context => manager.handle_context(&msg.channel, &msg.chat_id),
            RuntimeCommand::Skills => manager.handle_skills_command(&msg.content),
            RuntimeCommand::Tools => render_tools(manager.tools.schemas()),
            RuntimeCommand::Clear => {
                // 回复带原提交的 client_ref：/clear 的成功与失败文本都是该
                // 提交的终态，迟到不得误结算新提交。
                let response = manager.handle_clear(&msg.content).await;
                manager
                    .send_command_reply_ref(&msg.channel, &msg.chat_id, response, msg.client_ref())
                    .await;
                return DispatchOutcome::Handled;
            }
            RuntimeCommand::Log => manager.handle_log(&msg.channel, &msg.content),
            RuntimeCommand::Compact => {
                // 手动压缩要调一次摘要 LLM（十几秒到一分钟）：不能在路由任务上 await，
                // 否则期间所有会话的入站消息都排队。放到独立任务，结果经 outbound 回送。
                // 行主键随任务走：任务启动时（实际工作前）再核验一次——派发与
                // 执行之间可能发生「删除 + 同键导入」。
                let manager = manager.clone();
                let channel = msg.channel.clone();
                let chat_id = msg.chat_id.clone();
                let expected = record_identity;
                let text_web_send_id = text_web_send_id.clone();
                // §4.3 CompactAdmission 的提交事实：入口门禁是否成立 + 是否启动重投。
                let entry_ok = msg.entry_ok();
                let from_replay = msg.replayed();
                // 行主键随任务走：任务启动时（实际工作前）再核验一次——派发与
                // 执行之间可能发生「删除 + 同键导入」。
                let command_msg = msg.clone();
                tokio::spawn(async move {
                    // C2（R4 P1-05）：等待期间记录可能被删除/重建——在首次会话级
                    // 读写（handle_compact）之前再复核一次提交身份。复核产物
                    // （Any/Exact/Absent 见证）原样下传：Absent 见证在 worker 取
                    // 底本前再核一次（提交后同键导入建行不得被当作底本压缩）。
                    let witness = match control_record_identity_ok(
                        &manager,
                        &channel,
                        &chat_id,
                        expected.0,
                        expected.1,
                        text_web_send_id.as_deref(),
                    ) {
                        Ok(witness) => witness,
                        Err(error) => {
                            manager
                                .send_command_reply_ref(
                                    &channel,
                                    &chat_id,
                                    error,
                                    command_msg.client_ref(),
                                )
                                .await;
                            return;
                        }
                    };
                    let response = manager
                        .handle_compact_admitted(
                            &channel,
                            &chat_id,
                            entry_ok,
                            from_replay,
                            witness,
                            command_msg.client_ref().map(str::to_string),
                        )
                        .await;
                    manager
                        .send_command_reply_ref(
                            &channel,
                            &chat_id,
                            response,
                            command_msg.client_ref(),
                        )
                        .await;
                });
                return DispatchOutcome::Handled;
            }
            RuntimeCommand::Rewind => {
                // 回复带原提交的 client_ref（同 /clear 口径）。
                let response = manager
                    .handle_rewind(&msg.channel, &msg.chat_id, &msg.content)
                    .await;
                manager
                    .send_command_reply_ref(&msg.channel, &msg.chat_id, response, msg.client_ref())
                    .await;
                return DispatchOutcome::Handled;
            }
            RuntimeCommand::Fork => {
                // fork 只读源会话 + 新建会话（不动源历史），运行中的 turn 不受影响；
                // 但复制要读活动视图快照，放 blocking 线程，不在路由任务上等。
                let manager = manager.clone();
                let channel = msg.channel.clone();
                let chat_id = msg.chat_id.clone();
                let content = msg.content.clone();
                let expected = record_identity;
                let witness = record_witness;
                let text_web_send_id = text_web_send_id.clone();
                let command_msg = msg.clone();
                tokio::spawn(async move {
                    // C2（R5 P1-04）：等待期间源会话记录可能被删除/重建——无参 fork
                    // 按会话键复制活动视图，必须在读取前复核提交身份。
                    if let Err(error) = control_record_identity_ok(
                        &manager,
                        &channel,
                        &chat_id,
                        expected.0,
                        expected.1,
                        text_web_send_id.as_deref(),
                    ) {
                        manager
                            .send_command_reply_ref(
                                &channel,
                                &chat_id,
                                error,
                                command_msg.client_ref(),
                            )
                            .await;
                        return;
                    }
                    // R6 P1-02：见证继续下传到实际存储读取（同快照复核）。
                    let response = manager
                        .handle_fork_checked(&channel, &chat_id, &content, witness)
                        .await;
                    manager
                        .send_command_reply_ref(
                            &channel,
                            &chat_id,
                            response,
                            command_msg.client_ref(),
                        )
                        .await;
                });
                return DispatchOutcome::Handled;
            }
            RuntimeCommand::Goal => {
                // C2（设计 v20 §4.1；R3 P1-05）：正文已确定只回执的 `/goal`
                // （Show/Clear/超长）若带着 Web 票据，必须在 `handle_goal` 执行
                // 副作用（例如 Clear 删 KV）**之前**按票据收口，并立即返回——
                // 旧票不允许再执行 handler。
                if msg.web_send_id().is_some()
                    && classify_command(&msg.content) != CommandClass::StartsTurn
                {
                    manager.reject_pending_web_ticket(msg);
                    manager
                        .send_command_reply_ref(
                            &msg.channel,
                            &msg.chat_id,
                            "该命令的发送票据已失效，请重新发送".to_string(),
                            msg.client_ref(),
                        )
                        .await;
                    return DispatchOutcome::Handled;
                }
                // C2（R8 P1-01）：Web 首发 Set 必须在**首次写目标之前**完成完整提交
                // 见证：票面同会话/同模型 + 实时账号指纹/凭据发布身份/完整选择
                // 与票面冻结值逐项一致 + 持久用户行正文就是这次解析的命令。
                // 随后 handle_goal_checked 在同一事务里再核对这份见证并写目标。
                let mut web_goal_witness: Option<super::WebGoalWitness> = None;
                if let Some(send_id) = msg.web_send_id() {
                    if classify_command(&msg.content) == CommandClass::StartsTurn {
                        let binding = manager.session.pending_turn_binding(send_id).ok().flatten();
                        let route = manager
                            .slash
                            .as_ref()
                            .map(|slash| slash.session_route(&msg.channel, &msg.chat_id));
                        let witness = (|| -> Option<super::WebGoalWitness> {
                            let binding = binding.as_ref()?;
                            let route = route.as_ref()?.as_ref().ok()?;
                            let crate::slash::SessionRoute::Web {
                                model,
                                effort,
                                search,
                            } = route
                            else {
                                return None;
                            };
                            if binding.channel != msg.channel
                                || binding.chat_id != msg.chat_id
                                || binding.model_id != model.canonical
                            {
                                return None;
                            }
                            let web = manager.slash.as_ref()?.web_models()?;
                            let vendor = model.vendor();
                            // 普通会话的清言按聊天身份见证（方案 B）：游客快照是空凭据
                            // 占位，指纹/发布身份与票面同源（glm-guest:<id>）。
                            let (credential, _generation) =
                                if crate::web_models::chat_scope(vendor, &msg.channel) {
                                    web.chat_credential_snapshot(vendor)?
                                } else {
                                    web.credential_snapshot(vendor)?
                                };
                            let fingerprint =
                                crate::web_models::WebModels::send_identity_fingerprint(
                                    vendor,
                                    &credential,
                                );
                            let publish_id =
                                crate::web_models::credential_publish_id(vendor, &credential);
                            let selection_json = serde_json::json!({
                                "effort": effort,
                                "search": search,
                            })
                            .to_string();
                            if binding.account_fingerprint.as_deref() != Some(fingerprint.as_str())
                                || binding.credential_publish_id.as_deref()
                                    != Some(publish_id.as_str())
                                || binding.selection_json.as_deref()
                                    != Some(selection_json.as_str())
                            {
                                return None;
                            }
                            // 持久用户行正文见证：目标必须从已核验的原命令派生。
                            let persisted = manager
                                .session
                                .message_by_id(&msg.channel, &msg.chat_id, binding.record_id)
                                .ok()
                                .flatten()?;
                            let command =
                                persisted.content.iter().find_map(|block| block.as_text())?;
                            if command != msg.content {
                                return None;
                            }
                            Some(super::WebGoalWitness {
                                send_id: send_id.to_string(),
                                fingerprint,
                                publish_id,
                                selection_json,
                                command: command.to_string(),
                            })
                        })();
                        let Some(witness) = witness else {
                            manager.reject_pending_web_ticket(msg);
                            // 回执带提交关联（P1-3，同记录门口径）。
                            manager
                                .send_command_reply_ref(
                                    &msg.channel,
                                    &msg.chat_id,
                                    "该命令的发送票据已失效、登录态或模型已变化，请重新发送"
                                        .to_string(),
                                    msg.client_ref(),
                                )
                                .await;
                            return DispatchOutcome::Handled;
                        };
                        web_goal_witness = Some(witness);
                    }
                }
                match manager
                    .handle_goal_checked(
                        &msg.channel,
                        &msg.chat_id,
                        &msg.content,
                        record_witness,
                        web_goal_witness.as_ref(),
                    )
                    .await
                {
                    // 查询 / 清除 / 超长 / 写库失败：只回执，不进入 turn。
                    GoalCommandOutcome::Reply(text) => {
                        // 写库失败等运行期才确定的 Reply：handler 之后再兜底收口
                        //（静态 Reply 已在上面提前收口，这里是幂等重复）。
                        manager.reject_pending_web_ticket(msg);
                        manager
                            .send_command_reply_ref(
                                &msg.channel,
                                &msg.chat_id,
                                text,
                                msg.client_ref(),
                            )
                            .await;
                        return DispatchOutcome::Handled;
                    }
                    // 目标已落库：先发强制 intermediate 的回执（turn 还没启动，非
                    // intermediate 会提前解除桌面忙碌态、放行排队消息），再把同一条
                    // 消息展开成交给 turn 的指令继续路由。原文保留在 display_content。
                    GoalCommandOutcome::Set {
                        receipt,
                        objective,
                        generation,
                    } => {
                        manager
                            .send_goal_receipt(&msg.channel, &msg.chat_id, receipt)
                            .await;
                        tracing::info!(
                            channel = ?msg.channel,
                            chat_id = ?msg.chat_id,
                            objective_chars = objective.chars().count(),
                            "/goal 已写入，作为 turn 输入继续路由"
                        );
                        let mut expanded = msg
                            .clone()
                            .expand_model_content(TurnManager::goal_command_expansion(&objective));
                        if generation.is_some() {
                            expanded = expanded.with_interjected_goal(generation);
                        }
                        return DispatchOutcome::StartTurn(Box::new(expanded));
                    }
                }
            }
            RuntimeCommand::Export => {
                // 导出要把整段 transcript（可能上千条）读出来并渲染、落盘：虽然走的是
                // spawn_blocking，但在路由任务上 await 它同样会让别的会话排队。与 /compact
                // 一样放独立任务，结果经 outbound 回送。
                let manager = manager.clone();
                let channel = msg.channel.clone();
                let chat_id = msg.chat_id.clone();
                let content = msg.content.clone();
                let expected = record_identity;
                let witness = if export_all {
                    RecordWitness::Any
                } else {
                    record_witness
                };
                let text_web_send_id = text_web_send_id.clone();
                let command_msg = msg.clone();
                tokio::spawn(async move {
                    // C2（R5 P1-04）：当前会话导出按会话键读取记录，等待期间被
                    // 删除/重建会导出到另一段历史——读取前复核提交身份。
                    // R7 P1-02：`/export all` 是全局读取，不做来源会话记录门。
                    if !export_all {
                        if let Err(error) = control_record_identity_ok(
                            &manager,
                            &channel,
                            &chat_id,
                            expected.0,
                            expected.1,
                            text_web_send_id.as_deref(),
                        ) {
                            manager
                                .send_command_reply_ref(
                                    &channel,
                                    &chat_id,
                                    error,
                                    command_msg.client_ref(),
                                )
                                .await;
                            return;
                        }
                    }
                    // R6 P1-02：见证下传到实际 transcript 读取（同快照复核）。
                    let response = manager
                        .handle_export_checked(&channel, &chat_id, &content, witness)
                        .await;
                    manager
                        .send_command_reply_ref(
                            &channel,
                            &chat_id,
                            response,
                            command_msg.client_ref(),
                        )
                        .await;
                });
                return DispatchOutcome::Handled;
            }
            RuntimeCommand::Sync => {
                // 「立即同步」要等一轮网络往返：同样放独立任务，不占路由任务。
                // C2（R5 P1-04）：同步是全局操作，不按会话键读记录；提交会话门
                // 已在 dispatch 前按提交身份复核，这里沿用同一语义（不再按会话复核）。
                let manager = manager.clone();
                let channel = msg.channel.clone();
                let chat_id = msg.chat_id.clone();
                let content = msg.content.clone();
                let command_msg = msg.clone();
                tokio::spawn(async move {
                    let response = manager.handle_sync(&content).await;
                    manager
                        .send_command_reply_ref(
                            &channel,
                            &chat_id,
                            response,
                            command_msg.client_ref(),
                        )
                        .await;
                });
                return DispatchOutcome::Handled;
            }
        };
        // 兜底出口（Rewind 之外的未来命令）同样带原提交关联。
        manager
            .send_command_reply_ref(&msg.channel, &msg.chat_id, response, msg.client_ref())
            .await;
        return DispatchOutcome::Handled;
    }

    let Some(registry) = &manager.slash else {
        return DispatchOutcome::NotHandled;
    };
    // `/search`、`/searchfallback` 会改全局搜索配置并写 rclaw.toml（模型切换走 UI 选择器）。
    // 无参查询（以及 `/search status`）保持开放；有副作用的形式只认本机/授权会话，
    // 否则一个普通远程消息就能换掉整机主模型或计费搜索源。
    let trimmed = msg.content.trim();
    // 只有真正的斜杠命令才走配置权限判定；普通聊天（哪怕以 "search" 开头）
    // 不能被误判成写命令。
    if !trimmed.starts_with('/') {
        return DispatchOutcome::NotHandled;
    }
    let mut parts = trimmed.trim_start_matches('/').split_whitespace();
    let command_name = parts.next().unwrap_or("").to_ascii_lowercase();
    let first_arg = parts.next().unwrap_or("").to_ascii_lowercase();
    let requires_privilege = match command_name.as_str() {
        "searchfallback" => !first_arg.is_empty(),
        "search" => !first_arg.is_empty() && first_arg != "status",
        _ => false,
    };
    if requires_privilege && !is_privileged(msg) {
        tracing::warn!(
            "拒绝非特权会话 {}:{} 的配置命令 {}",
            msg.channel,
            msg.chat_id,
            trimmed
        );
        manager
            .send_command_reply_ref(
                &msg.channel,
                &msg.chat_id,
                "权限不足：该命令会修改全局模型或搜索配置，只能在本机（cli / desktop）或已授权的管理员会话中执行。"
                    .to_string(),
                msg.client_ref(),
            )
            .await;
        return DispatchOutcome::Handled;
    }
    let CommandOutcome::Handled(response) = registry.try_handle(&msg.content) else {
        return DispatchOutcome::NotHandled;
    };
    tracing::info!(
        "斜杠命令命中 {}:{}，路由层跳过 LLM",
        msg.channel,
        msg.chat_id
    );
    // 回复带原提交的 client_ref（r43 P1-4）：registry 的斜杠命令回复（含
    // /search、/searchfallback、用法提示）都是该提交的终态，迟到不得误结算
    // 新提交。
    manager
        .send_command_reply_ref(&msg.channel, &msg.chat_id, response, msg.client_ref())
        .await;
    DispatchOutcome::Handled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_command_parser_matches_only_complete_names() {
        for (input, expected) in [
            ("/cancel", RuntimeCommand::Cancel),
            (" /CANCEL now ", RuntimeCommand::Cancel),
            ("/context", RuntimeCommand::Context),
            ("/skills list", RuntimeCommand::Skills),
            ("/tools", RuntimeCommand::Tools),
            ("/clear confirm", RuntimeCommand::Clear),
            ("/LOG list", RuntimeCommand::Log),
            ("/compact", RuntimeCommand::Compact),
            ("/rewind 1791753207350478000", RuntimeCommand::Rewind),
            ("/goal", RuntimeCommand::Goal),
            ("/ GOAL 完成迁移", RuntimeCommand::Goal),
            ("/export", RuntimeCommand::Export),
            ("/export all", RuntimeCommand::Export),
            ("/sync", RuntimeCommand::Sync),
            ("/sync now", RuntimeCommand::Sync),
        ] {
            assert_eq!(RuntimeCommand::parse(input), Some(expected));
        }
        for input in [
            "hello",
            "/etc/hosts",
            "/contexts",
            "/skills-list",
            "/tool",
            "/login",
            "/clearing",
            "/exports",
            "/syncs",
            "/goalx",
            "/llmodel glm-5.3",
        ] {
            assert_eq!(RuntimeCommand::parse(input), None, "input={input}");
        }
    }

    #[test]
    fn classifier_uses_the_same_single_slash_command_head() {
        // 运行时 `try_handle`/`RuntimeCommand::parse` 只剥一个 `/`：`//help` 是普通
        // 正文（会进模型），分类不能把它当成本地命令免票。
        assert_eq!(classify_command("/help"), CommandClass::LocalOnly);
        assert_eq!(classify_command("  /HELP  "), CommandClass::LocalOnly);
        assert_eq!(classify_command("//help"), CommandClass::Ordinary);
        assert_eq!(classify_command("//search"), CommandClass::Ordinary);
        assert_eq!(classify_command("//llmodel"), CommandClass::Ordinary);
        assert_eq!(classify_command("/etc/hosts"), CommandClass::Ordinary);
        assert_eq!(classify_command("hello /help"), CommandClass::Ordinary);
        // /workflow：无参用法提示是本地命令；带参在 Web 上禁止。
        assert_eq!(classify_command("/workflow"), CommandClass::LocalOnly);
        assert_eq!(
            classify_command("/workflow 做迁移"),
            CommandClass::WebForbidden
        );
        assert_eq!(
            classify_command("//workflow 做迁移"),
            CommandClass::Ordinary
        );
        // /goal：查询/清除/超长只回执；合法目标写入后才是 starts_turn。
        assert_eq!(classify_command("/goal"), CommandClass::LocalOnly);
        assert_eq!(classify_command("/goal clear"), CommandClass::LocalOnly);
        assert_eq!(classify_command("/ GOAL PaUse"), CommandClass::LocalOnly);
        assert_eq!(classify_command("/goal resume"), CommandClass::LocalOnly);
        assert_eq!(classify_command("/goal 暂停"), CommandClass::LocalOnly);
        assert_eq!(classify_command("/goal 恢复"), CommandClass::LocalOnly);
        assert_eq!(classify_command("/goal 暂停服务"), CommandClass::StartsTurn);
        assert_eq!(classify_command("/goal 完成迁移"), CommandClass::StartsTurn);
        let too_long = format!("/goal {}", "长".repeat(2001));
        assert_eq!(classify_command(&too_long), CommandClass::LocalOnly);
        // /compact 单独一类（免票但走来源准入）。
        assert_eq!(classify_command("/compact"), CommandClass::Compact);
    }
}
