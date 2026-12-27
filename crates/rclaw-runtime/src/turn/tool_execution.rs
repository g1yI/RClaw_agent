use super::*;

/// 主 turn 与子 Agent 共用的工具执行策略。策略只描述两条路径确实不同的能力，
/// 解析、Skill 生命周期、动态工具重校验、媒体门禁和结果组装都由本模块统一拥有。
pub(crate) enum ToolExecutionPolicy<'a> {
    Foreground {
        message: &'a BusMessage,
        outbound: &'a mpsc::Sender<BusMessage>,
        send_working_status: bool,
        /// 批次元数据下沉槽（codex R7 #32）：批次 future 被取消 drop 时，已成功
        /// 完成调用（含后台启动身份）的元数据已写进这份共享快照，调用方从取消/
        /// 部分批次出口也能登记。None = 不下沉。
        metadata_sink: Option<ToolMetadataSink>,
    },
    Subagent {
        source_channel: &'a str,
        candidate_patch_only: bool,
        supports_multimodal: bool,
    },
}

impl ToolExecutionPolicy<'_> {
    fn source_channel(&self) -> &str {
        match self {
            Self::Foreground { message, .. } => &message.channel,
            Self::Subagent { source_channel, .. } => source_channel,
        }
    }

    /// 发起会话的 chat_id（后台完成唤醒的路由目标；Subagent 无后台任务能力，恒为空）。
    fn source_chat(&self) -> &str {
        match self {
            Self::Foreground { message, .. } => &message.chat_id,
            Self::Subagent { .. } => "",
        }
    }

    fn candidate_patch_only(&self) -> bool {
        matches!(
            self,
            Self::Subagent {
                candidate_patch_only: true,
                ..
            }
        )
    }

    fn supports_multimodal(&self) -> bool {
        match self {
            // 前台路径沿用既有行为；provider 在请求构造层负责其输入能力。
            Self::Foreground { .. } => true,
            Self::Subagent {
                supports_multimodal,
                ..
            } => *supports_multimodal,
        }
    }

    fn allow_skill_activation(&self) -> bool {
        !self.candidate_patch_only()
    }

    fn is_foreground(&self) -> bool {
        matches!(self, Self::Foreground { .. })
    }
}

/// 续轮见证的即时复核闭包：每次工具 dispatch 前调用，false = 目标/路由/会话已变化。
pub(crate) type WitnessGuard = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// 批次元数据下沉槽（codex R7 #32）：与 `tool_metadata` 槽位一一对应。批次 future
/// 被取消 drop 时，已成功完成调用的元数据（含后台启动身份）已经写进这份共享快照，
/// 调用方从取消/部分批次出口也能登记，不至于把已启动的后台执行从账本里丢掉。
pub(crate) type ToolMetadataSink = std::sync::Arc<std::sync::Mutex<Vec<Option<serde_json::Value>>>>;

pub(crate) struct ToolExecutionContext<'a> {
    pub(crate) registry: &'a ToolRegistry,
    pub(crate) layout: &'a Layout,
    pub(crate) channels: &'a rclaw_core::RuntimeChannelInfo,
    pub(crate) state: &'a mut TurnState,
    pub(crate) catalog: &'a SkillCatalog,
    pub(crate) policy: ToolExecutionPolicy<'a>,
    /// 工具结果落盘配置（ZCode artifact 策略，第十二轮）：前台来自 turn 的 AgentOptions，
    /// 子代理来自 AgentToolRuntime 的同一份选项。
    pub(crate) spill: super::artifact::ToolResultSpill,
    /// 续轮工具批次专用：每一条继续执行的工具调用前复核见证。
    pub(crate) witness_guard: Option<WitnessGuard>,
}

/// 把某槽位已定型的元数据同步进共享下沉槽（存在时）。
fn record_metadata_to_sink(
    sink: Option<&ToolMetadataSink>,
    index: usize,
    metadata: &Option<serde_json::Value>,
) {
    if let Some(sink) = sink {
        let mut snapshot = sink.lock().unwrap_or_else(|poison| poison.into_inner());
        if index < snapshot.len() {
            snapshot[index] = metadata.clone();
        }
    }
}

/// 执行一整批工具调用，并生成下一次模型请求所需的规范消息。
pub(crate) async fn execute_tool_batch(
    outcome: &rclaw_core::ChatOutcome,
    context: ToolExecutionContext<'_>,
) -> ToolExecutionMessages {
    let ToolExecutionContext {
        registry,
        layout,
        channels,
        state,
        catalog,
        policy,
        spill,
        witness_guard,
    } = context;
    // 批次元数据下沉槽随前台策略携带（codex R7 #32）；子代理路径不下沉。
    let metadata_sink = match &policy {
        ToolExecutionPolicy::Foreground { metadata_sink, .. } => metadata_sink.clone(),
        ToolExecutionPolicy::Subagent { .. } => None,
    };
    let mut slots: Vec<Option<ContentBlock>> =
        (0..outcome.tool_calls.len()).map(|_| None).collect();
    let mut metadata_slots: Vec<Option<serde_json::Value>> =
        (0..outcome.tool_calls.len()).map(|_| None).collect();
    // 每槽位的执行期事实（skill 归属 / 起止 / 耗时）；被拒绝的槽位保持默认（无耗时）。
    let mut timings: Vec<CallTiming> = (0..outcome.tool_calls.len())
        .map(|_| CallTiming::default())
        .collect();
    let mut media_blocks = Vec::new();
    let mut package_skill_contexts = Vec::new();
    state.begin_batch();
    let mut validated_media_markers = Vec::new();
    let skill_manage_preflight = preflight_skill_manage_batch(&outcome.tool_calls);
    let callable_dynamic_tools = state
        .dynamic
        .active_names()
        .cloned()
        .collect::<HashSet<_>>();

    // ---- A4 并行门控：全部调用均 parallel_safe 时整批并发，否则串行 ----
    //
    // 门控规则（借鉴 Codex tools/parallel.rs）：一批调用【混入任一】不可并行的工具
    // （写文件、shell、cron、动态 Manifest 工具、被策略封锁的工具等）→ 整批退回
    // 串行路径；全部 parallel_safe（read / list / grep / web_search 家族）→ 并发执行。
    let batch_parallel_safe = outcome.tool_calls.len() > 1
        && skill_manage_preflight.is_empty()
        && outcome.tool_calls.iter().enumerate().all(|(index, tc)| {
            !is_parallel_agent_tool(&tc.name)
                && !state.denied_tools.contains(&tc.name)
                && !callable_dynamic_tools.contains(&tc.name)
                && !state.dynamic.contains(&tc.name)
                && !is_policy_blocked_tool(&policy, &tc.name)
                && !skill_manage_preflight.contains_key(&index)
                && registry.is_parallel_safe(&tc.name)
        });

    if batch_parallel_safe {
        // 快速路径：顺序完成入参解析与 read 的 Skill 公告，然后并发执行、按槽位
        // 顺序回填并施加状态副作用（Skill 激活 / 附件 / 脱敏），与串行结果一致。
        let mut parsed_inputs: Vec<Option<Value>> =
            (0..outcome.tool_calls.len()).map(|_| None).collect();
        let mut invocations_per_slot: Vec<Vec<SkillInvocation>> =
            (0..outcome.tool_calls.len()).map(|_| Vec::new()).collect();
        for (index, tc) in outcome.tool_calls.iter().enumerate() {
            match serde_json::from_str(&tc.input) {
                Ok(value) => parsed_inputs[index] = Some(value),
                Err(_) => {
                    slots[index] = Some(rejected_call(tc, "工具入参不是合法 JSON，已拒绝执行"));
                }
            }
        }
        for (index, tc) in outcome.tool_calls.iter().enumerate() {
            if parsed_inputs[index].is_none() || tc.name != "read" {
                continue;
            }
            if !policy.allow_skill_activation() {
                continue;
            }
            invocations_per_slot[index] = announce_skill_invocations(
                &policy,
                channels,
                std::slice::from_ref(tc),
                catalog,
                &mut state.announced_skill_paths,
            )
            .await;
        }
        let futures = outcome
            .tool_calls
            .iter()
            .enumerate()
            .filter(|(index, _)| parsed_inputs[*index].is_some())
            .map(|(index, tc)| {
                let input = parsed_inputs[index].clone().expect("上方已过滤被拒槽位");
                let guard = witness_guard.clone();
                async move {
                    if guard.as_ref().is_some_and(|check| !check()) {
                        return (
                            index,
                            ToolResult::err("目标或会话设置已变化，剩余工具调用已取消执行"),
                            CallTiming::default(),
                        );
                    }
                    tracing::debug!(tool = %tc.name, "并发执行 parallel_safe 工具");
                    let timing = CallTiming::start();
                    let result = registry.execute(&tc.name, input).await;
                    tracing::debug!(
                        tool = %tc.name,
                        is_error = result.is_error,
                        "parallel_safe 工具返回"
                    );
                    (index, result, timing.finish())
                }
            });
        for (index, mut result, timing) in join_all(futures).await {
            timings[index] = timing;
            timings[index].skill = skill_invocation_label(&invocations_per_slot[index]);
            if !result.is_error {
                apply_skill_invocations(
                    &invocations_per_slot[index],
                    layout,
                    state,
                    &mut package_skill_contexts,
                    &mut result,
                );
            }
            media_blocks.extend(result.attachments);
            metadata_slots[index] = result.metadata.take();
            record_metadata_to_sink(metadata_sink.as_ref(), index, &metadata_slots[index]);
            result.content = redact_sensitive_text(&result.content);
            super::artifact::spill_if_over_budget(
                &spill,
                &layout.base,
                policy.source_channel(),
                policy.source_chat(),
                &outcome.tool_calls[index].name,
                &outcome.tool_calls[index].input,
                &mut result.content,
            );
            let tc = &outcome.tool_calls[index];
            slots[index] = Some(ContentBlock::ToolResult {
                tool_use_id: tc.id.clone(),
                content: result.content,
                is_error: result.is_error,
            });
        }
    } else {
        execute_tool_batch_serial(
            outcome,
            registry,
            layout,
            channels,
            state,
            catalog,
            &policy,
            &skill_manage_preflight,
            &callable_dynamic_tools,
            &spill,
            &mut slots,
            &mut timings,
            &mut metadata_slots,
            &mut media_blocks,
            &mut package_skill_contexts,
            &mut validated_media_markers,
            witness_guard,
            metadata_sink.as_ref(),
        )
        .await;
    }

    // 侧表记录与结果块同序配对：成败以最终结果块为准（Skill 激活失败等后置改写也算）。
    let call_metas = slots
        .iter()
        .zip(timings)
        .filter_map(|(slot, timing)| match slot {
            Some(ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                ..
            }) => Some(rclaw_store::ToolCallMetaRecord {
                tool_use_id: tool_use_id.clone(),
                skill: timing.skill,
                started_ms: timing.started_ms,
                duration_ms: timing.duration_ms,
                is_error: *is_error,
                aborted: false,
            }),
            _ => None,
        })
        .collect();
    let tool_result = Message {
        id: 0,
        role: Role::User,
        content: slots.into_iter().flatten().collect(),
        tool_call_id: None,
        ts: 0,
    };
    let media_message = if media_blocks.is_empty() {
        None
    } else if policy.supports_multimodal() {
        let mut content = Vec::with_capacity(media_blocks.len() + 1);
        content.push(ContentBlock::text(
            "工具读取到以下多模态附件，请结合附件内容继续完成任务。",
        ));
        content.extend(media_blocks);
        Some(Message {
            id: 0,
            role: Role::User,
            content,
            tool_call_id: None,
            ts: 0,
        })
    } else {
        Some(multimodal_unsupported_message())
    };
    let skill_context_message = (!package_skill_contexts.is_empty())
        .then(|| Message::plain(Role::User, package_skill_contexts.join("\n\n")));
    ToolExecutionMessages {
        tool_result,
        skill_context_message,
        media_message,
        validated_media_markers,
        call_metas,
        tool_metadata: metadata_slots,
    }
}

/// 单条工具调用的执行期事实（侧表记录的半成品：成败在结果块定型后再配对）。
#[derive(Debug, Default)]
struct CallTiming {
    skill: Option<String>,
    started_ms: Option<i64>,
    duration_ms: Option<u64>,
    started_at: Option<std::time::Instant>,
}

impl CallTiming {
    fn start() -> Self {
        let started_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok());
        CallTiming {
            skill: None,
            started_ms,
            duration_ms: None,
            started_at: Some(std::time::Instant::now()),
        }
    }

    fn finish(mut self) -> Self {
        self.duration_ms = self
            .started_at
            .take()
            .map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
        self
    }
}

/// `read` 命中 SKILL.md 的 Skill 归属标签（`包 / 名`，与「🧩 正在调用 Skill」文案同口径）；
/// 一次 read 至多命中一个 skill，多命中取首个。
fn skill_invocation_label(invocations: &[SkillInvocation]) -> Option<String> {
    invocations
        .first()
        .map(|invocation| match &invocation.package {
            Some(package) => format!("{package} / {}", invocation.name),
            None => invocation.name.clone(),
        })
}

/// 串行执行路径（原 `execute_tool_batch` 主循环）：逐条处理，允许工具间的状态
/// 副作用（Skill 激活 / 媒体门禁 / 熔断检查）影响同批后续调用。
#[allow(clippy::too_many_arguments)]
async fn execute_tool_batch_serial(
    outcome: &rclaw_core::ChatOutcome,
    registry: &ToolRegistry,
    layout: &Layout,
    channels: &rclaw_core::RuntimeChannelInfo,
    state: &mut TurnState,
    catalog: &SkillCatalog,
    policy: &ToolExecutionPolicy<'_>,
    skill_manage_preflight: &HashMap<usize, String>,
    callable_dynamic_tools: &HashSet<String>,
    spill: &super::artifact::ToolResultSpill,
    slots: &mut [Option<ContentBlock>],
    timings: &mut [CallTiming],
    metadata_slots: &mut [Option<serde_json::Value>],
    media_blocks: &mut Vec<rclaw_core::ContentBlock>,
    package_skill_contexts: &mut Vec<String>,
    validated_media_markers: &mut Vec<String>,
    witness_guard: Option<WitnessGuard>,
    metadata_sink: Option<&ToolMetadataSink>,
) {
    let mut index = 0;
    while index < outcome.tool_calls.len() {
        if witness_guard.as_ref().is_some_and(|check| !check()) {
            for (slot, call) in slots.iter_mut().zip(&outcome.tool_calls).skip(index) {
                *slot = Some(rejected_call(
                    call,
                    "目标或会话设置已变化，剩余工具调用已取消执行",
                ));
            }
            break;
        }
        let tc = &outcome.tool_calls[index];
        if state.denied_tools.contains(&tc.name) {
            slots[index] = Some(rejected_call(tc, "当前智能体已禁用此工具"));
            index += 1;
            continue;
        }
        if state.skill_scope_changed {
            slots[index] = Some(rejected_call(
                tc,
                "Skill 定义或加载状态已发生变化；该批次后续工具调用基于旧定义，已取消执行。请重新读取对应 Skill 后再决策。",
            ));
            index += 1;
            continue;
        }
        if state.media_scope_changed {
            slots[index] = Some(rejected_call(
                tc,
                "TaskList 收到新的团队消息；该批次后续工具调用基于旧上下文，已取消执行。请结合新消息重新决策。",
            ));
            index += 1;
            continue;
        }

        if policy.is_foreground() && is_parallel_agent_tool(&tc.name) {
            let start = index;
            while index < outcome.tool_calls.len()
                && !state.denied_tools.contains(&outcome.tool_calls[index].name)
                && is_parallel_agent_tool(&outcome.tool_calls[index].name)
            {
                index += 1;
            }
            let source_channel = policy.source_channel().to_string();
            let source_chat = policy.source_chat().to_string();
            let loaded_package_skills = &state.loaded_package_skills;
            let metadata_sink_for_futures = metadata_sink.cloned();
            let futures =
                outcome.tool_calls[start..index]
                    .iter()
                    .enumerate()
                    .map(|(offset, tc)| {
                        let source_channel = source_channel.clone();
                        let source_chat = source_chat.clone();
                        let guard = witness_guard.clone();
                        // codex R8 #33：每个并发调用的元数据在自身完成时立刻写进共享
                        // 下沉槽——批次在 join_all 之前被取消 drop 时，已完成的调用
                        // （如后台 Agent 启动身份）不会因同批另一个调用仍在运行而丢失。
                        let sink = metadata_sink_for_futures.clone();
                        async move {
                            let slot_index = start + offset;
                            if guard.as_ref().is_some_and(|check| !check()) {
                                return (
                                    slot_index,
                                    rejected_call(
                                        tc,
                                        "目标或会话设置已变化，剩余工具调用已取消执行",
                                    ),
                                    Vec::new(),
                                    Vec::new(),
                                    false,
                                    CallTiming::default(),
                                    None,
                                );
                            }
                            let mut input: Value = match serde_json::from_str(&tc.input) {
                                Ok(value) => value,
                                Err(_) => {
                                    return (
                                        slot_index,
                                        rejected_call(tc, "工具入参不是合法 JSON，已拒绝执行"),
                                        Vec::new(),
                                        Vec::new(),
                                        false,
                                        CallTiming::default(),
                                        None,
                                    );
                                }
                            };
                            patch_runtime_source_channel(&mut input, &source_channel);
                            patch_runtime_source_chat(&mut input, &source_chat);
                            inject_package_skill_context(&mut input, loaded_package_skills);
                            tracing::debug!(tool = %tc.name, "并发执行 agent 工具");
                            let timing = CallTiming::start();
                            let mut result = registry.execute(&tc.name, input).await;
                            let timing = timing.finish();
                            tracing::debug!(
                                tool = %tc.name,
                                is_error = result.is_error,
                                "agent 工具返回"
                            );
                            let markers = if result.is_error {
                                Vec::new()
                            } else {
                                validated_media_markers_from_agent_result(
                                    &result.content,
                                    &source_channel,
                                    channels,
                                )
                            };
                            let attempted =
                                agent_result_reports_media_publish_attempt(&result.content);
                            // 结构化元数据必须在渲染/脱敏/spill 之前取出并随结果一起回传，
                            // 否则后台启动响应一旦 spill，pending 账本就拿不到 agent id。
                            let metadata = result.metadata.take();
                            record_metadata_to_sink(sink.as_ref(), slot_index, &metadata);
                            result.content = redact_sensitive_text(&result.content);
                            super::artifact::spill_if_over_budget(
                                spill,
                                &layout.base,
                                &source_channel,
                                &source_chat,
                                &tc.name,
                                &tc.input,
                                &mut result.content,
                            );
                            (
                                slot_index,
                                ContentBlock::ToolResult {
                                    tool_use_id: tc.id.clone(),
                                    content: result.content,
                                    is_error: result.is_error,
                                },
                                result.attachments,
                                markers,
                                attempted,
                                timing,
                                metadata,
                            )
                        }
                    });
            for (slot_index, block, attachments, markers, attempted, timing, metadata) in
                join_all(futures).await
            {
                slots[slot_index] = Some(block);
                timings[slot_index] = timing;
                media_blocks.extend(attachments);
                validated_media_markers.extend(markers);
                state.media_publish_attempted |= attempted;
                metadata_slots[slot_index] = metadata;
                record_metadata_to_sink(metadata_sink, slot_index, &metadata_slots[slot_index]);
            }
            continue;
        }

        if let Some(error) = skill_manage_preflight.get(&index) {
            slots[index] = Some(rejected_call(tc, error));
            index += 1;
            continue;
        }
        if is_policy_blocked_tool(policy, &tc.name) {
            let content = if policy.candidate_patch_only()
                && !is_candidate_patch_tool_allowed(&tc.name)
            {
                format!(
                    "复杂编码子任务处于 candidate-patch 隔离模式，工具 {} 不在只读/协作白名单中；请返回候选补丁。",
                    tc.name
                )
            } else {
                format!("sub-agent 不允许调用工具 {}", tc.name)
            };
            slots[index] = Some(rejected_call(tc, &content));
            index += 1;
            continue;
        }
        let mut input: Value = match serde_json::from_str(&tc.input) {
            Ok(value) => value,
            Err(_) => {
                slots[index] = Some(rejected_call(tc, "工具入参不是合法 JSON，已拒绝执行"));
                index += 1;
                continue;
            }
        };
        patch_policy_input(policy, &tc.name, &mut input);

        let media_publish_attempt = tc.name == "shell"
            && input
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(shell_command_attempts_media_publisher);
        let trusted_media_publish_command = tc.name == "shell"
            && input
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| {
                    shell_command_runs_media_publisher(
                        command,
                        &layout.skills_dir,
                        input.get("cwd").and_then(Value::as_str),
                    )
                });
        let trusted_dynamic_media_publisher = callable_dynamic_tools.contains(&tc.name)
            && state
                .dynamic
                .is_media_publisher(&tc.name, &layout.skills_dir);
        let media_publish_command_error = (tc.name == "shell")
            .then(|| input.get("command").and_then(Value::as_str))
            .flatten()
            .and_then(|command| {
                untrusted_publish_media_command_error(
                    command,
                    &layout.skills_dir,
                    input.get("cwd").and_then(Value::as_str),
                )
            });
        let skill_shell_command_error = (tc.name == "shell")
            .then(|| input.get("command").and_then(Value::as_str))
            .flatten()
            .and_then(|command| state.dynamic.legacy_shell_error(command));
        let media_agent_forward = matches!(
            tc.name.as_str(),
            "TaskList" | "AgentStatus" | "AgentWait" | "AgentResume"
        );
        if tc.name == "shell" {
            state.media_publish_attempted |= media_publish_attempt;
        }
        state.media_publish_attempted |= trusted_dynamic_media_publisher;
        if matches!(policy, ToolExecutionPolicy::Subagent { .. })
            && matches!(tc.name.as_str(), "write" | "edit")
            && input.get("expected_sha256").is_none()
        {
            slots[index] = Some(rejected_call(
                tc,
                "多 Agent 写入必须携带 expected_sha256：先用 read(include_metadata=true) 取得版本；新建文件使用 \"missing\"。",
            ));
            index += 1;
            continue;
        }

        let skill_invocations = if tc.name == "read" && policy.allow_skill_activation() {
            announce_skill_invocations(
                policy,
                channels,
                std::slice::from_ref(tc),
                catalog,
                &mut state.announced_skill_paths,
            )
            .await
        } else {
            Vec::new()
        };
        tracing::debug!(tool = %tc.name, "执行工具");
        // 写形状判定须在执行链 move input 之前完成。
        let memory_write_shape = tc.name == "memory" && is_memory_write_call(&input);
        // workflow ask 内的写工具也记 effect：写前关闭 amend 缓存，重放时返回原结果。
        let workflow_write = workflow_write_effect(&tc.name, &input);
        // Layer 5 选点回滚：前台 write/edit/delete 在执行前捕获 before 内容
        // （input 随后会被执行链 move，先解析出需要的字段）。
        // 解析基准必须与文件工具的路径解析一致（codex R11 B1 #4）：Project 态相对
        // 路径按项目 cwd 解析（checkpoint 路径才能与最终消息来源绑定的
        // root_key+rel 对上），Storage 态按存储根，Unavailable 态文件工具会拒绝，
        // 直接放弃捕获。
        let rewind_capture = if policy.is_foreground() {
            match rclaw_tools::access::current_turn_workspace() {
                rclaw_tools::access::TurnWorkspace::Project(cwd) => {
                    rewind::capture_before_in_project(&tc.name, &input, &cwd, &layout.base)
                }
                rclaw_tools::access::TurnWorkspace::Storage => {
                    rewind::capture_before(&tc.name, &input, &layout.base)
                }
                rclaw_tools::access::TurnWorkspace::Unavailable(_) => None,
            }
        } else {
            None
        };
        // 面板侧表：Manifest 专用工具归属其 skill；`read` 命中 SKILL.md 归属被激活的 skill。
        let mut timing = CallTiming::start();
        timing.skill = if callable_dynamic_tools.contains(&tc.name) {
            state
                .dynamic
                .get(&tc.name)
                .map(|tool| tool.skill_name().to_string())
        } else {
            skill_invocation_label(&skill_invocations)
        };
        // memory 失败上限：同一 turn 内连续失败 ≥3 次后不再执行，返回终态拒绝，
        // 防止记忆触顶/反复未命中把整个回复循环卡到预算耗尽。
        if witness_guard.as_ref().is_some_and(|check| !check()) {
            for (slot, call) in slots.iter_mut().zip(&outcome.tool_calls).skip(index) {
                *slot = Some(rejected_call(
                    call,
                    "目标或会话设置已变化，剩余工具调用已取消执行",
                ));
            }
            break;
        }
        let mut result = if let Some(replay) = workflow_write
            .as_ref()
            .and_then(|effect| effect.replay.clone())
        {
            replay
        } else if tc.name == "memory" && state.memory_failures >= 3 {
            ToolResult::err(
                "memory tool is disabled for the rest of this turn after repeated failures \
                 (3 consecutive errors). Skip memory operations and continue with your reply \
                 to the user."
                    .to_string(),
            )
        } else if let Some(error) = skill_shell_command_error {
            ToolResult::err(error)
        } else if let Some(error) = media_publish_command_error {
            ToolResult::err(error)
        } else if callable_dynamic_tools.contains(&tc.name) {
            execute_dynamic_tool(tc, input, policy.source_channel(), state, catalog).await
        } else if state.dynamic.contains(&tc.name) {
            ToolResult::err(format!(
                "Manifest 专用工具 `{}` 在本批次中刚被激活，Schema 尚未进入模型上下文；请在下一轮调用",
                tc.name
            ))
        } else {
            registry.execute(&tc.name, input).await
        };
        if let Some(effect) = &workflow_write {
            effect.finish(&result);
        }
        // shell 后台生命周期优先由结构化 metadata 承载（在脱敏/spill 之前捕获），
        // 避免长输出被 spill 后头部 status/job_id 文本丢失导致 pending 账本失真。
        if result.metadata.is_none() && matches!(tc.name.as_str(), "shell" | "shell_poll") {
            result.metadata =
                super::run::shell_lifecycle_metadata(&tc.name, &tc.input, &result.content);
        }
        // 工作流生命周期同理（codex R7 #35）：大快照 spill 前先结构化
        // {status, run_id, superseded_run_id} / runs 数组，失败与完成才能对账。
        if result.metadata.is_none() {
            if let Some(metadata) =
                super::run::workflow_lifecycle_metadata(&tc.name, &result.content)
            {
                result.metadata = Some(metadata);
            }
        }
        // codex R10 #53：提问生命周期元数据在结果被取消丢弃前结构化入槽（与 shell/
        // workflow 同点），批量结果未落账也能让账本保留未决问答状态。
        if result.metadata.is_none() && tc.name == "ask_user" {
            if let Some(metadata) =
                super::run::question_lifecycle_metadata(&tc.name, &result.content)
            {
                result.metadata = Some(metadata);
            }
        }
        metadata_slots[index] = result.metadata.take();
        record_metadata_to_sink(metadata_sink, index, &metadata_slots[index]);
        timings[index] = timing.finish();
        tracing::debug!(tool = %tc.name, is_error = result.is_error, "工具返回");
        // Layer 5：执行成功且文件确有变化 → 入账待落盘（turn 循环持久化后 flush）。
        if let Some(mut checkpoint) = rewind_capture {
            if !result.is_error && rewind::finish_capture(&mut checkpoint) {
                state.pending_file_checkpoints.push(checkpoint);
            }
        }

        state.media_scope_changed |= tc.name == "TaskList"
            && !result.is_error
            && result.content.contains("<team-message from=");
        if !result.is_error {
            apply_skill_invocations(
                &skill_invocations,
                layout,
                state,
                package_skill_contexts,
                &mut result,
            );
        }
        if tc.name == "skill_manage" && !result.is_error {
            state.skill_manage_succeeded = true;
            state.skill_scope_changed = true;
            let invalidated = state.dynamic.invalidate_all();
            catalog.invalidate();
            state.loaded_package_skills.clear();
            if invalidated {
                result.content.push_str(
                    "\n\nSkill 文件已发生变更，本任务先前激活的 Manifest 专用工具已失效；继续使用前必须重新读取对应 Skill。",
                );
            }
        }
        // memory 记账：成功 → 置粘性标志（后台 memory 评审当轮跳过）并清失败计数；
        // 失败 → 累计（达到上限后本 turn 内转为终态拒绝）。写标志只认写形状的
        // 调用——`list` 是纯读（工具描述还鼓励 list-first），读成功不代表前台
        // 已写记忆，不能据此跳过后台 memory 评审。
        if tc.name == "memory" {
            if result.is_error {
                state.memory_failures = state.memory_failures.saturating_add(1);
            } else {
                if memory_write_shape {
                    state.memory_write_succeeded = true;
                }
                state.memory_failures = 0;
            }
        }
        if (trusted_media_publish_command || trusted_dynamic_media_publisher) && !result.is_error {
            validated_media_markers.extend(validated_media_markers_from_tool_result(
                &result.content,
                policy.source_channel(),
                channels,
            ));
        } else if media_agent_forward && !result.is_error {
            validated_media_markers.extend(validated_media_markers_from_agent_result(
                &result.content,
                policy.source_channel(),
                channels,
            ));
        }
        if media_agent_forward {
            state.media_publish_attempted |=
                agent_result_reports_media_publish_attempt(&result.content);
        }
        media_blocks.extend(result.attachments);
        result.content = redact_sensitive_text(&result.content);
        if tc.name == "update_plan"
            && !result.is_error
            && !callable_dynamic_tools.contains(&tc.name)
        {
            state.plan = Some(result.content.clone());
        }
        super::artifact::spill_if_over_budget(
            spill,
            &layout.base,
            policy.source_channel(),
            policy.source_chat(),
            &tc.name,
            &tc.input,
            &mut result.content,
        );
        slots[index] = Some(ContentBlock::ToolResult {
            tool_use_id: tc.id.clone(),
            content: result.content,
            is_error: result.is_error,
        });
        index += 1;
    }
}

/// memory 调用是否为写形状：`operations` 批次，或单动作 add/replace/remove。
/// `list` 是纯读，且与工具内部分派同序优先于 `operations` 判定；
/// 无 action/operations 的入参在工具内必然报错，不会走到成功分支。
fn is_memory_write_call(input: &Value) -> bool {
    if matches!(
        input.get("action").and_then(Value::as_str),
        Some("list" | "search")
    ) {
        return false;
    }
    if input.get("operations").is_some() {
        return true;
    }
    matches!(
        input.get("action").and_then(Value::as_str),
        Some("add") | Some("replace") | Some("remove")
    )
}

fn rejected_call(tc: &rclaw_core::ToolCall, content: &str) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: tc.id.clone(),
        content: content.to_string(),
        is_error: true,
    }
}

fn is_policy_blocked_tool(policy: &ToolExecutionPolicy<'_>, name: &str) -> bool {
    matches!(policy, ToolExecutionPolicy::Subagent { .. })
        && (is_subagent_blocked_tool(name)
            || (policy.candidate_patch_only() && !is_candidate_patch_tool_allowed(name)))
}

fn patch_policy_input(policy: &ToolExecutionPolicy<'_>, tool_name: &str, input: &mut Value) {
    match policy {
        ToolExecutionPolicy::Foreground { message, .. } => {
            if tool_name == "cron_add" {
                patch_cron_add_input(input, message);
            }
            if tool_name == "shell" {
                patch_shell_turn_context(input, message);
            }
        }
        ToolExecutionPolicy::Subagent { source_channel, .. } if tool_name == "shell" => {
            patch_runtime_source_channel(input, source_channel);
        }
        ToolExecutionPolicy::Subagent { .. } => {}
    }
}

async fn execute_dynamic_tool(
    tc: &rclaw_core::ToolCall,
    input: Value,
    source_channel: &str,
    state: &mut TurnState,
    catalog: &SkillCatalog,
) -> ToolResult {
    match state.dynamic.get(&tc.name).cloned() {
        Some(tool) => match tool.revalidate_definition() {
            Ok(()) => {
                tool.execute_with_source_channel(input, source_channel)
                    .await
            }
            Err(error) => {
                state.dynamic.invalidate_all();
                catalog.invalidate();
                state.loaded_package_skills.clear();
                state.skill_scope_changed = true;
                ToolResult::err(format!(
                    "Manifest 专用工具 `{}` 执行前重校验失败: {error}；当前任务的旧工具已全部失效，请重新读取对应 Skill",
                    tc.name
                ))
            }
        },
        None => ToolResult::err(format!(
            "Manifest 专用工具 `{}` 已失效；请重新读取对应 Skill",
            tc.name
        )),
    }
}

fn apply_skill_invocations(
    invocations: &[SkillInvocation],
    layout: &Layout,
    state: &mut TurnState,
    package_skill_contexts: &mut Vec<String>,
    result: &mut ToolResult,
) {
    for skill_path in invocations.iter().map(|invocation| &invocation.path) {
        if !state.is_bot {
            if let Some(name) = top_level_skill_name(layout, skill_path) {
                if let Err(error) =
                    SkillUsageStore::new(layout.skills_dir.clone()).record_view_and_use(&name)
                {
                    tracing::warn!(skill = name, %error, "failed to record Skill use telemetry");
                }
            }
        }
        match load_package_skill(layout, skill_path, &mut state.loaded_package_skills) {
            PackageSkillLoad::Loaded { path, content } => {
                package_skill_contexts.push(format!(
                    "以下包级 Skill 说明已按需加载，并与刚读取的具体 Skill 同时生效（来源：{}）：\n\n{}",
                    path.display(),
                    content,
                ));
            }
            PackageSkillLoad::Failed { path, error } => {
                result.is_error = true;
                result.content = format!(
                    "包级 Skill 说明加载失败（{}）：{error}。当前具体 Skill 依赖该说明，已停止加载；请报告安装或文件状态异常，不要绕过包级规则继续执行。",
                    path.display()
                );
            }
            PackageSkillLoad::NotApplicable | PackageSkillLoad::AlreadyHandled => {}
        }
        if !result.is_error {
            match state.dynamic.activate(&layout.base, skill_path) {
                Ok(activated) if !activated.is_empty() => {
                    result.content.push_str(&format!(
                        "\n\n已激活 Manifest 专用工具: {}。后续必须调用这些结构化工具，不要手写 Skill 脚本命令。",
                        activated.join(", ")
                    ));
                }
                Ok(_) => {}
                Err(error) => {
                    result.is_error = true;
                    result.content = format!(
                        "Skill Manifest 加载失败（{}）: {error}。已停止加载该 Skill，请修复 Manifest，不要退回手写 shell 命令。",
                        skill_path.display()
                    );
                    state.skill_scope_changed = true;
                }
            }
        }
        // 热经验层（EXPERIENCE.md）：技能目录携带的实战经验随入口读取自动注入，
        // 不改 SKILL.md 正文即生效；固化由后台 review fork 评估后执行（对齐
        // JiuwenSwarm evolutions.json 的「经验层与正文分离」思路）。仅顶层目录型
        // 技能（skills/<name>/SKILL.md）支持：skill_manage 的 write_file 只能按顶层
        // 目录定位，包内/平铺技能没有可写的经验归属位置（判定与索引标注同口径，
        // 用 top_level_skill_dir_name 而非记账归因的 top_level_skill_name——后者
        // 会把包内技能也算进来）。
        if !result.is_error
            && rclaw_store::skills::top_level_skill_dir_name(
                &skill_path.to_string_lossy().replace('\\', "/"),
            )
            .is_some()
        {
            if let Some(skill_dir) = skill_path.parent() {
                if let Ok(content) = std::fs::read_to_string(skill_dir.join("EXPERIENCE.md")) {
                    let trimmed = content.trim();
                    if !trimmed.is_empty() {
                        let bounded: String = trimmed.chars().take(4000).collect();
                        result.content.push_str(&format!(
                            "\n\n[hot experience] 已自动加载该技能的 EXPERIENCE.md（未固化进 SKILL.md 的实战经验补丁，优先遵守）：\n{bounded}"
                        ));
                    }
                }
            }
        }
    }
}

pub(crate) async fn announce_skill_invocations(
    policy: &ToolExecutionPolicy<'_>,
    channels: &rclaw_core::RuntimeChannelInfo,
    tool_calls: &[rclaw_core::ToolCall],
    catalog: &SkillCatalog,
    announced_skill_paths: &mut HashSet<PathBuf>,
) -> Vec<SkillInvocation> {
    let invocations = catalog.detect_skill_invocations(tool_calls);
    for invocation in &invocations {
        let (path, name, package) = (&invocation.path, &invocation.name, &invocation.package);
        if !announced_skill_paths.insert(path.clone()) {
            continue;
        }
        tracing::info!(
            channel = policy.source_channel(),
            skill = ?name,
            skill_package = ?package,
            skill_path = ?path,
            "正在调用 Skill"
        );
        let ToolExecutionPolicy::Foreground {
            message,
            outbound,
            send_working_status,
            ..
        } = policy
        else {
            continue;
        };
        if message.source() != MessageSource::User
            || !*send_working_status
            || !should_emit_working_status(&message.channel, channels)
        {
            continue;
        }
        let display_name = package
            .as_ref()
            .map(|package| format!("{package} / {name}"))
            .unwrap_or_else(|| name.clone());
        if let Err(error) = outbound
            .send(
                BusMessage::new(
                    message.channel.clone(),
                    message.chat_id.clone(),
                    format!("🧩 正在调用 Skill: {display_name}"),
                )
                // 过程状态必须 intermediate（r11 D-P2）：非 intermediate 会被前端
                // 当终态正文渲染并触发结算。
                .with_intermediate(),
            )
            .await
        {
            tracing::warn!(skill = ?name, ?error, "Skill 调用状态推送失败");
        }
    }
    invocations
}

/// workflow ask 内的写工具 effect（write / edit / delete / shell，保守按写处理）。
struct WorkflowWriteEffect {
    tracker: std::sync::Arc<crate::agent_tools::EffectTracker>,
    key: Option<String>,
    replay: Option<ToolResult>,
}

impl WorkflowWriteEffect {
    fn finish(&self, result: &ToolResult) {
        if let Some(key) = &self.key {
            let payload = serde_json::json!({
                "content": rclaw_store::redact_sensitive_text(&result.content),
                "is_error": result.is_error,
            });
            // 结果累计超上限：写已经发生、结果没留住，台账记 unknown（resume 需裁决）；
            // 工具结果照常交给子代理。
            if let Err(error) = self.tracker.finish(
                key,
                if result.is_error {
                    "failed"
                } else {
                    "completed"
                },
                &payload,
            ) {
                tracing::warn!(effect_key = %key, "workflow ask 写工具 effect 结果未保留: {error}");
            }
        }
    }
}

fn workflow_write_effect(name: &str, input: &Value) -> Option<WorkflowWriteEffect> {
    if !matches!(name, "write" | "edit" | "delete" | "shell") {
        return None;
    }
    let context = crate::agent_tools::current_workflow_ask()?;
    let args = serde_json::json!({"tool": name, "input": input});
    let op = format!("ask.{}:{name}", context.ask_identity);
    match context.effects.begin(&op, true, &args, None) {
        Ok(crate::agent_tools::BeginEffect::Replay { value }) => {
            let content = value
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let is_error = value
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(WorkflowWriteEffect {
                tracker: std::sync::Arc::clone(&context.effects),
                key: None,
                replay: Some(if is_error {
                    ToolResult::err(content)
                } else {
                    ToolResult::ok(content)
                }),
            })
        }
        Ok(crate::agent_tools::BeginEffect::Execute { key, .. }) => Some(WorkflowWriteEffect {
            tracker: std::sync::Arc::clone(&context.effects),
            key: Some(key),
            replay: None,
        }),
        Err(error) => Some(WorkflowWriteEffect {
            tracker: std::sync::Arc::clone(&context.effects),
            key: None,
            replay: Some(ToolResult::err(error)),
        }),
    }
}

pub(crate) fn is_subagent_blocked_tool(name: &str) -> bool {
    matches!(
        name,
        "Agent"
            | "Task"
            | "AgentStatus"
            | "AgentWait"
            | "AgentCancel"
            | "AgentResume"
            | "TeamCreate"
            | "TeamDelete"
            | "PlanRun"
            | "message_agent"
            | "cron_add"
            | "cron_list"
            | "cron_remove"
            // ask_user（ZCode AskUserQuestion 对标）：向用户提问是主会话专属——
            // 子代理的工具调用不进聊天流（无卡片/无应答入口），提问走 escalate。
            | "ask_user"
            // Layer 3：应答与引擎入口都是编排者（主代理）专属；子代理只能 escalate 提问。
            | "ResolveWorkflowQuestion"
            | "WorkflowRun"
            | "CreateWorkflow"
            | "AmendWorkflow"
            | "ResumeWorkflowRun"
            | "ListWorkflowRuns"
            | "GetWorkflowRun"
            | "CancelWorkflowRun"
            | "SaveWorkflow"
            | "ListSavedWorkflows"
            | "EvalWorkflowSnippet"
            | "FillWorkflowHole"
    )
}

pub(crate) fn is_candidate_patch_tool_allowed(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "list"
            | "grep"
            | "glob"
            | "web_search"
            | "zhipu_search"
            | "tavily_search"
            | "deepseek_search"
            | "doubao_custom_search"
            | "doubao_global_search"
            | "tavily_extract"
            | "TaskUpdate"
            | "TaskList"
            | "TaskGet"
            | "SendMessage"
            // Layer 3：编码类计划步骤走 candidate_patch 隔离，但提问通道必须可见，
            // 否则 PlanRun 步骤永远无法向编排者 escalate（纯提问，只写计划 journal）。
            | "escalate"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_skill_reads_do_not_change_main_usage() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("agent"));
        let path = layout.skills_dir.join("demo/SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "# Demo").unwrap();
        let bot = crate::bots::BotPersona {
            name: "beta".into(),
            def: Arc::new(
                serde_json::from_value(json!({"title":"Beta","persona":"demo"})).unwrap(),
            ),
            memory: MemoryStore::new(layout.clone()),
            memory_activity: Default::default(),
            base_prompt: Default::default(),
            provider: None,
        };
        let skill = SkillInvocation {
            path,
            name: "demo".into(),
            package: None,
        };
        let mut state = TurnState::new(&[]);
        let usage = SkillUsageStore::new(layout.skills_dir.clone());
        for (persona, expected) in [(Some(&bot), 0), (None, 1)] {
            state.apply_persona(persona);
            apply_skill_invocations(
                std::slice::from_ref(&skill),
                &layout,
                &mut state,
                &mut Vec::new(),
                &mut ToolResult::ok("demo"),
            );
            assert_eq!(
                usage
                    .records()
                    .unwrap()
                    .get("demo")
                    .map_or(0, |r| r.use_count),
                expected
            );
        }
    }

    #[test]
    fn memory_write_flag_only_for_write_shaped_calls() {
        // list 是纯读：读成功不得置 memory_write_succeeded。
        let list = serde_json::json!({"action": "list", "target": "memory"});
        assert!(!is_memory_write_call(&list));
        for action in ["add", "replace", "remove"] {
            let w = serde_json::json!({"action": action, "target": "memory"});
            assert!(is_memory_write_call(&w), "{action} 应视为写");
        }
        let batch = serde_json::json!({"target": "memory", "operations": [{"action": "add"}]});
        assert!(is_memory_write_call(&batch));
        // 双形状入参（action=list 且带 operations）：工具按 list 优先分派为读。
        let malformed = serde_json::json!({
            "action": "list",
            "target": "memory",
            "operations": [{"action": "add"}]
        });
        assert!(!is_memory_write_call(&malformed));
        // 无 action/operations：工具内必报错，不会走到成功记账分支。
        assert!(!is_memory_write_call(
            &serde_json::json!({"target": "memory"})
        ));
    }
}
