use super::*;

// ---------------------------------------------------------------------------
// 安全点插队辅助
// ---------------------------------------------------------------------------

/// 安全点：排空所有已到达的插队消息，按到达顺序处理。
///
/// 注入位置永远是「当前 session tail 之后」（已闭合：要么 [当前 user]、要么 […完整 tool chain]），
/// 因此不会插进 `assistant(tool_calls)` 与 `tool_result` 中间，满足 OpenAI 兼容协议的邻接约束。
///
/// 追加的用户消息原文（`display_content`）按序返回，供调用方把补充并入 turn 目标
/// （完成闸门「目标点名的动作必须本 turn 回执证明」据此覆盖补充内容）；空 vec 表示
/// 没有真实用户补充。调用方在 tool_calls 执行前用它决定是否跳过旧 tool_calls 并重新
/// 请求 LLM。
/// 插队复核用的冻结身份：本轮活动 provider 的路由标签 + 会话选择版本 + 会话记录。
///
/// 三者都必须与点击/入队时一致，正文才允许并入本轮（§15.1/§16.1/§17.1）。
pub(super) struct InterjectWitness<'a> {
    pub slash: &'a SlashRegistry,
    pub channel: &'a str,
    pub chat_id: &'a str,
    pub revision: u64,
    pub record: Option<i64>,
}

impl InterjectWitness<'_> {
    /// 复核一条插队消息的**提交身份**与当前状态都仍成立（R7）。
    ///
    /// 除了端点标签，还要比它在提交时冻结的选择版本与会话行：这两项能区分
    /// 「同名同模型但换过会话/切过模型又切回来」的情形。
    fn accepts(&self, session: &SessionStore, msg: &BusMessage) -> bool {
        self.accepts_inner(session, msg, false)
    }

    /// 已持会话变更闸门的复核（R24-07）：路由标签必须走锁内读取路径。
    fn accepts_locked(&self, session: &SessionStore, msg: &BusMessage) -> bool {
        self.accepts_inner(session, msg, true)
    }

    fn accepts_inner(&self, session: &SessionStore, msg: &BusMessage, locked: bool) -> bool {
        if let Some(revision) = msg.submit_revision() {
            if revision != self.revision {
                return false;
            }
        }
        if let Some(record) = msg.submit_record() {
            if Some(record) != self.record {
                return false;
            }
        }
        // 明确缺席（R18-08/B8）：提交时要求「会话不存在」的消息不能并入一个
        // 已有记录的活动轮——本轮首条写入后记录必然存在。
        if msg.submit_record_absent() && self.record.is_some() {
            return false;
        }
        self.still_matches(session, msg.route_tag(), locked)
    }

    /// 复核「当前选择/版本/记录」仍等于冻结值（不取厂商锁）。
    fn still_matches(&self, session: &SessionStore, submitted: Option<&str>, locked: bool) -> bool {
        if self.slash.session_revision_of(self.channel, self.chat_id) != self.revision {
            return false;
        }
        if session
            .session_row_id(self.channel, self.chat_id)
            .ok()
            .flatten()
            != self.record
        {
            return false;
        }
        match submitted {
            Some(tag) => {
                let current = if locked {
                    self.slash
                        .current_route_tag_locked(self.channel, self.chat_id)
                } else {
                    self.slash.current_route_tag(self.channel, self.chat_id)
                };
                current.as_deref() == Some(tag)
            }
            None => true,
        }
    }
}

pub(super) struct DrainedInterjections {
    pub appended: Vec<String>,
    /// 真实用户接管：即使插队消息未能落库（或预算耗尽被延后），旧候选与已验证
    /// 媒体也必须作废；非用户消息（Agent 交接/heartbeat 等）不触发接管。
    pub deferred_user_takeover: bool,
}

/// `/goal <目标>` 设定命令的显示文本判定（命令分发已把新目标落库并展开成
/// StartTurn 消息；续轮期间这类输入必须整条延后给新 turn，不能并入旧轮）。
fn is_goal_set_command_text(text: &str) -> bool {
    super::commands::is_goal_replacement_command(text)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drain_append_interjections(
    session: &SessionStore,
    messages: &mut Vec<Message>,
    event_rx: &mut mpsc::Receiver<Interjection>,
    deferred: &mut Vec<BusMessage>,
    turn_route_tag: Option<&str>,
    witness: Option<&InterjectWitness<'_>>,
    persist_allowed: bool,
    defer_goal_command: bool,
) -> DrainedInterjections {
    let mut appended = Vec::new();
    let mut deferred_user_takeover = false;
    while let Ok(Interjection::AppendMessage(extra)) = event_rx.try_recv() {
        let is_real_user = extra.source() == MessageSource::User;
        if defer_goal_command && is_real_user && is_goal_set_command_text(extra.display_content()) {
            // 续轮期间替换/重设目标：目标 kv 已在命令分发时变更，旧续轮不得把它
            // 消费进本轮上下文；该命令与其后所有插队按原顺序整体延后，绝不把
            // 后续消息越过替换命令并进旧轮。当前轮收尾后由路由层重新路由。
            deferred.push(extra);
            deferred_user_takeover = true;
            while let Ok(Interjection::AppendMessage(rest)) = event_rx.try_recv() {
                deferred.push(rest);
            }
            break;
        }
        if !persist_allowed {
            // 当前迭代已是最后一次推理：不消费成新的上下文轮，交回路由层后续处理；
            // 只有真实用户输入才是接管信号（非用户消息不得吞掉有效交付）。
            if is_real_user {
                deferred_user_takeover = true;
            }
            deferred.push(extra);
            continue;
        }
        // 带 Web 发送票据的插队消息必须由 Web 轮处理：绝不能并入当前付费上下文，
        // 否则用户确认的正文会发给付费 provider（§16.1/§18.1）。
        // 提交路由身份（provider:model）与当前 turn 不同（含付费 A→B）也一律延期，
        // 由路由层重新起 turn，避免正文被并入错误模型的上下文。
        let same_route = match (extra.route_tag(), turn_route_tag) {
            (Some(submitted), Some(active)) => submitted == active,
            (Some(_), None) => false,
            (None, _) => true,
        };
        // 同一会话可能已被切走/切回或删除重建：按冻结身份再复核一次。
        let identity_ok = witness
            .map(|witness| witness.accepts(session, &extra))
            .unwrap_or(true);
        if is_real_user && extra.web_send_id().is_none() && same_route && identity_ok {
            if persist_and_push_user(session, messages, &extra, witness).await {
                appended.push(extra.display_content().to_string());
            } else {
                // 真实用户消息落库失败：不能静默丢掉用户意图（例如“不要发了”），
                // 按接管作废旧交付/已验证媒体；失败消息之后的剩余插队一并按原顺序
                // 延后（不让后续消息越过失败消息先进入本轮），已成功落库的前序消息
                // 仍由本轮正常处理、不重复追加。
                deferred_user_takeover = true;
                deferred.push(extra);
                while let Ok(Interjection::AppendMessage(rest)) = event_rx.try_recv() {
                    deferred.push(rest);
                }
                break;
            }
        } else {
            deferred.push(extra);
        }
    }
    DrainedInterjections {
        appended,
        deferred_user_takeover,
    }
}

/// 采集媒体仅供本轮请求使用。历史、同步和后台评审均只留文字标记。
pub(super) fn capture_marker(block: &ContentBlock) -> Option<ContentBlock> {
    match block {
        ContentBlock::MediaUrl { url, .. } if url.starts_with("data:image/jpeg;base64,") => {
            Some(ContentBlock::text("\n[图片]"))
        }
        ContentBlock::MediaUrl { url, .. } if url.starts_with("data:audio/wav;base64,") => {
            Some(ContentBlock::text("\n[录音]"))
        }
        _ => None,
    }
}

pub(super) fn persisted_user_message(msg: &BusMessage) -> Message {
    let mut persisted = Message::plain(Role::User, msg.display_content().to_string());
    persisted.content.extend(
        msg.attachment_refs()
            .iter()
            .map(|block| capture_marker(block).unwrap_or_else(|| block.clone())),
    );
    persisted
}

/// 把一条补充文本作为 user 消息：先持久化到 session 安全位置（tail），再追加进内存 messages。
///
/// 返回 `true` 表示**已落库并注入上下文**；落库失败时返回 `false` 且不注入——调用方
/// 应把它交回路由层重试，避免「上游看到正文、本地没有记录」的分叉（R7）。落库成功时
/// 回填 `id`：usage 锚点按「请求里最后一条已持久化消息」定位。
pub(super) async fn persist_and_push_user(
    session: &SessionStore,
    messages: &mut Vec<Message>,
    msg: &BusMessage,
    witness: Option<&InterjectWitness<'_>>,
) -> bool {
    let persisted = persisted_user_message(msg);
    let mut m = Message::plain(Role::User, msg.model_content().to_string());
    // 结构化附件随插队消息一起进入上下文（与普通付费 turn 的附件处理一致）。
    m.content.extend(msg.attachment_refs().iter().cloned());
    // 工作流通知先认领（CAS，与 run_turn_inner 同口径）：重发副本直接丢弃，不进上下文。
    if let Some(notification_id) = msg.workflow_notification_id() {
        if let Some(service) = crate::agent_tools::global_workflow_service() {
            if !service.mark_notification_consumed(notification_id) {
                tracing::info!(notification_id, "插队的工作流通知已被消费过，丢弃重发副本");
                return false;
            }
        }
    }
    // 来源元数据（R18 P1）：普通付费插队的用户行与主轮同口径打 NormalChat 标记，
    // 否则 Web 历史查询的 INNER JOIN 会把插队正文排除在外。
    let interject_meta = (msg.source() == MessageSource::User
        && msg.workflow_notification_id().is_none())
    .then(rclaw_store::web_store::MessageMeta::user_chat);
    // 有见证时：在**会话变更闸门内**复核选择/版本/记录/缺席语义仍成立（R18-08），
    // 然后条件追加（会话行必须仍是本轮开始时那一行，同事务检查，R7）。
    let appended = match witness {
        Some(witness) => {
            // 取不到闸门一律不注入（R19-02）：不能在锁外复核后写入。
            let _gate = match witness.slash.session_mutation_guard() {
                Ok(guard) => guard,
                Err(error) => {
                    tracing::warn!(%error, "插队追加取会话闸门失败，本轮不注入");
                    return false;
                }
            };
            if !witness.accepts_locked(session, msg) {
                tracing::info!("插队提交身份在闸门内复核失败，交给路由层重试");
                return false;
            }
            session
                .append_if_session_record(
                    &msg.channel,
                    &msg.chat_id,
                    &persisted,
                    interject_meta.as_ref(),
                    witness.record,
                    msg.submit_record_absent(),
                )
                .and_then(|appended| {
                    appended.map(|(_sid, id)| id).ok_or_else(|| {
                        rclaw_store::StoreError::Other("会话记录已变化，补充消息未保存".to_string())
                    })
                })
        }
        None => match interject_meta.as_ref() {
            Some(meta) => session.append_with_meta(&msg.channel, &msg.chat_id, &persisted, meta),
            None => session.append(&msg.channel, &msg.chat_id, &persisted),
        },
    };
    match appended {
        Ok(id) => m.id = id,
        Err(error) => {
            tracing::warn!(%error, "插队补充消息持久化失败，本轮不注入上下文");
            return false;
        }
    }
    messages.push(m);
    true
}

/// 排空接收端，收集未处理消息（供上层保留原始 [`MessageSource`] 重新路由）。
pub(super) fn drain_leftovers(event_rx: &mut mpsc::Receiver<Interjection>) -> Vec<BusMessage> {
    // 先关闭接收端再排空：否则「最后一次 try_recv 返回 Empty」到「event_rx 随函数返回被
    // drop」之间，路由层对同一 TurnKey 的 try_send 仍会成功，这条消息只存在于通道缓冲，
    // 随 Receiver 一起被丢弃（用户输入静默丢失）。close() 后 try_send 立即返回 Closed，
    // 路由层既有的「移除僵尸条目后重试」路径会把它重新 spawn_turn；已缓冲的消息仍可排空。
    event_rx.close();
    let mut leftovers = Vec::new();
    while let Ok(Interjection::AppendMessage(msg)) = event_rx.try_recv() {
        leftovers.push(msg);
    }
    leftovers
}

// ---------------------------------------------------------------------------
// 由 LLM 一轮结果构造 assistant 消息等小工具
// ---------------------------------------------------------------------------

pub(crate) struct ToolExecutionMessages {
    pub(crate) tool_result: Message,
    /// 当前 turn 按需注入的包级 Skill 说明，不持久化到 session。
    pub(crate) skill_context_message: Option<Message>,
    /// 当前 ReAct 轮临时注入给模型的多模态内容，不持久化到 session。
    pub(crate) media_message: Option<Message>,
    /// 本批次新鲜验证的媒体 marker：由循环侧经 TurnState 的 seen 去重后认领。
    /// 粘性状态（skill_manage 成功、发布尝试、scope 标志）直接写在 TurnState 上，
    /// 不再经由出参往返。
    pub(crate) validated_media_markers: Vec<String>,
    /// 每条 tool_use 的执行期事实（skill 归属 / 起止 / 成败），与 `tool_result` 的块
    /// 同序；前台路径随工具链同事务写入 `tool_call_meta` 侧表并进面板直播载荷，
    /// 子代理路径忽略。
    pub(crate) call_metas: Vec<rclaw_store::ToolCallMetaRecord>,
    /// 与 `tool_result` 块同序的内部结构化事实（文件工具写后身份/摘要等）。
    pub(crate) tool_metadata: Vec<Option<serde_json::Value>>,
}

pub(super) fn multimodal_unsupported_message() -> Message {
    Message::plain(
        Role::User,
        "read 工具返回了媒体附件，但当前模型不支持多模态输入，附件没有发送给模型。不要声称已经看过附件内容；请说明需要切换到支持多模态的模型，或请用户提供文本描述/可读文本版本。",
    )
}

/// 是否向该通道推送「工作状态」（C3：按接线期采集的能力声明，替代按名排除）。
pub(super) fn should_emit_working_status(
    channel: &str,
    info: &rclaw_core::RuntimeChannelInfo,
) -> bool {
    info.caps(channel).is_some_and(|caps| caps.working_status)
}

/// 中间内容（工具调用轮的 text / reasoning，或最终回复轮的 reasoning）是用户可见输出，
/// 不能绕过完成门禁。含外部完成声明、未验证的媒体交付声明或内部状态帧时不外发——最终
/// 经过验证的结论仍由正式回复承载。
///
/// 工具调用轮还要额外拦截保留媒体控制行：通道出站层会解析其中的标记并投递真实文件，
/// 不能让新外发的工具轮内容绕过发布工具回执校验。最终回复轮继续沿用原有 reasoning
/// 安全规则，不扩大本次改动范围。
pub(super) fn intermediate_content_blocked(content: &str, tool_round: bool) -> bool {
    let lower = content.to_ascii_lowercase();
    !claimed_external_actions(content).is_empty()
        || claims_media_delivery(content)
        || lower.contains("<agent-status>")
        || lower.contains("<rclaw-runtime-context")
        || (tool_round && content.lines().any(is_media_control_line))
}

/// 向 napcat 通道推送一轮 LLM 的中间内容（工具调用轮或最终回复轮）。`tool_round`
/// 决定本轮 text 与 reasoning 的互斥选择：
/// - `true`（工具调用轮）：优先发送非空 `outcome.text`（普通过程消息格式，无「💭」前缀）；
///   `text` 为空或未通过安全检查时才 fallback 到 `reasoning`（「💭 思考中...」格式）。
/// - `false`（最终回复轮）：`text` 即将作为正式回复出站，此处只发 `reasoning`（保持原行为）。
///
/// 同一轮只发送一次：text 与 reasoning 互斥，多个并行 tool_calls 不重复发送。cron 任务
/// 与非 napcat 通道不发送。
pub(super) fn emit_napcat_intermediate_if_safe(
    outbound_tx: &mpsc::Sender<BusMessage>,
    msg: &BusMessage,
    outcome: &rclaw_core::ChatOutcome,
    is_cron: bool,
    tool_round: bool,
    info: &rclaw_core::RuntimeChannelInfo,
) {
    // C3：中间输出许可按接线期采集的能力声明（当前仅 NapCat 声明 true），
    // 替代按通道名硬编码。
    if is_cron
        || !info
            .caps(&msg.channel)
            .is_some_and(|caps| caps.intermediate_output)
    {
        return;
    }
    let text = outcome.text.trim();
    let reasoning = outcome
        .reasoning
        .as_deref()
        .map(str::trim)
        .filter(|reasoning| !reasoning.is_empty());

    // text 与 reasoning 互斥，同一轮只发送一次。
    let (content, as_text) = if tool_round && !text.is_empty() {
        if intermediate_content_blocked(text, true) {
            match reasoning {
                Some(r) if !intermediate_content_blocked(r, true) => {
                    tracing::warn!("已抑制未通过安全检查的 NapCat 工具轮 text，回退到 reasoning");
                    (r, false)
                }
                _ => {
                    tracing::warn!("NapCat 中间 text 被抑制且无可用 reasoning，本轮无中间输出");
                    return;
                }
            }
        } else {
            (text, true)
        }
    } else {
        match reasoning {
            Some(r) if !intermediate_content_blocked(r, tool_round) => (r, false),
            Some(_) => {
                tracing::warn!("已抑制未通过安全检查的 NapCat reasoning");
                return;
            }
            None => return,
        }
    };

    let payload = if as_text {
        // text 使用普通过程消息格式，不加「💭 思考中...」前缀。
        content.to_string()
    } else {
        format!("💭 思考中...\n{}", content)
    };
    // 标记 intermediate：通道据此区分过程输出与最终回复（桌面端忙碌态只在收到
    // 非 intermediate 的普通消息时解除，工具轮之间的过程文本不会误判为 turn 收尾）。
    let _ = outbound_tx.try_send(
        BusMessage::new(msg.channel.clone(), msg.chat_id.clone(), payload).with_intermediate(),
    );
}

/// 按文件工具的路径语义规范化模型传入的路径：绝对路径保持不变，普通相对路径基于 agent
/// 根目录，显式带 agent 根目录名的旧式相对路径基于其父目录。这样 Skill 识别与实际 `read`
/// 执行指向同一个文件。
pub(crate) fn normalize_agent_tool_path(path: &Path, base: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return normalize_absolute_lexical_path(path, None);
    }
    if base
        .file_name()
        .is_some_and(|base_name| path.starts_with(base_name))
    {
        return normalize_absolute_lexical_path(path, base.parent());
    }
    normalize_absolute_lexical_path(path, Some(base))
}

pub(crate) enum PackageSkillLoad {
    NotApplicable,
    AlreadyHandled,
    Loaded { path: PathBuf, content: String },
    Failed { path: PathBuf, error: String },
}

/// 包根说明文档登记表：读取登记包内的具体 Skill 时，自动注入的包根文档（逐包登记）。
/// 键为 `skills/` 下的包目录名，值为该包根目录下说明文档的文件名。
const PACKAGE_ROOT_DOCS: &[(&str, &str)] = &[
    ("ai-berkshire", "berkshire.md"),
    ("watch-positions", "watch-positions.md"),
    ("read-macro", "read-macro.md"),
    ("pick-funds", "pick-funds.md"),
];

/// 登记包（见 [`PACKAGE_ROOT_DOCS`]）的公共规则不常驻系统提示；首次读取包内具体 Skill 时，
/// 才把包根说明文档注入当前 turn，后续读取只复用已经进入上下文的内容。
///
/// 读取前解析符号链接/junction，确保文件仍落在 agent 根目录内；缺失、越界、空文件、
/// 非 UTF-8 或超限都显式返回失败，调用方会把本次 Skill read 标为错误，避免静默绕过规则。
pub(crate) fn load_package_skill(
    layout: &Layout,
    skill_path: &Path,
    loaded_package_skills: &mut HashMap<PathBuf, String>,
) -> PackageSkillLoad {
    let current_dir = std::env::current_dir().ok();
    let Some(skills_root) =
        normalize_absolute_lexical_path(&layout.skills_dir, current_dir.as_deref())
    else {
        return PackageSkillLoad::NotApplicable;
    };
    // skill_path 可能是检测端给出的【物理落点】（canonicalize 产物，P2-08：项目内
    // 联接指向真实技能目录时按物理路径匹配）——strip_prefix 两侧必须同一表示，
    // 用 canonicalize 后的 skills_root 兜底比对（Windows 上词法根与 `\\?\` 物理路径
    // 的前缀分量不同，词法比对会恒失败）。
    let skills_root_physical = skills_root
        .canonicalize()
        .unwrap_or_else(|_| skills_root.clone());
    let relative = skill_path
        .strip_prefix(&skills_root_physical)
        .or_else(|_| skill_path.strip_prefix(&skills_root))
        .map(|value| value.to_path_buf());
    let Ok(relative) = relative else {
        return PackageSkillLoad::NotApplicable;
    };
    let mut parts = relative.components();
    let Some(package) = parts.next().map(|part| part.as_os_str()) else {
        return PackageSkillLoad::NotApplicable;
    };
    if parts.next().map(|part| part.as_os_str()) != Some(std::ffi::OsStr::new("skills")) {
        return PackageSkillLoad::NotApplicable;
    }
    let package_name = package.to_string_lossy();
    let Some(root_doc) = PACKAGE_ROOT_DOCS
        .iter()
        .find(|(name, _)| *name == package_name)
        .map(|(_, doc)| *doc)
    else {
        return PackageSkillLoad::NotApplicable;
    };

    let package_skill_path = skills_root.join(package).join(root_doc);
    if loaded_package_skills.contains_key(&package_skill_path) {
        return PackageSkillLoad::AlreadyHandled;
    }

    let Some(base) = normalize_absolute_lexical_path(&layout.base, current_dir.as_deref()) else {
        return package_skill_failure(package_skill_path, "agent 根目录无法规范化");
    };
    if !resolve_within_base(&base, &package_skill_path) {
        return package_skill_failure(
            package_skill_path,
            "文件经符号链接或 junction 解析后越出 agent 根目录",
        );
    }

    let file = match std::fs::File::open(&package_skill_path) {
        Ok(file) => file,
        Err(error) => {
            return package_skill_failure(package_skill_path, format!("读取失败：{error}"));
        }
    };
    let mut bytes = Vec::new();
    if let Err(error) = file
        .take((MAX_PACKAGE_SKILL_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
    {
        return package_skill_failure(package_skill_path, format!("读取失败：{error}"));
    }
    if bytes.len() > MAX_PACKAGE_SKILL_BYTES {
        return package_skill_failure(
            package_skill_path,
            format!(
                "文件过大（{} 字节 > 上限 {MAX_PACKAGE_SKILL_BYTES} 字节）",
                bytes.len()
            ),
        );
    }
    let content = match String::from_utf8(bytes) {
        Ok(content) => content,
        Err(error) => {
            return package_skill_failure(package_skill_path, format!("不是合法 UTF-8：{error}"));
        }
    };
    if content.trim().is_empty() {
        return package_skill_failure(package_skill_path, "文件为空");
    }
    let skills_dir = skills_root.to_string_lossy().replace('\\', "/");
    let content = content.replace("{skills_dir}", &skills_dir);
    loaded_package_skills.insert(package_skill_path.clone(), content.clone());
    tracing::info!(
        package_skill_path = ?package_skill_path,
        "按需加载包级 Skill 说明"
    );
    PackageSkillLoad::Loaded {
        path: package_skill_path,
        content,
    }
}

pub(super) fn package_skill_failure(path: PathBuf, error: impl Into<String>) -> PackageSkillLoad {
    let error = error.into();
    tracing::warn!(
        package_skill_path = ?path,
        error = %error,
        "包级 Skill 说明加载失败"
    );
    PackageSkillLoad::Failed { path, error }
}

/// 转成不访问文件系统、不展开符号链接的规范化绝对路径。工具沙箱本身拒绝 `..`，这里也拒绝，
/// 避免别名路径与系统提示中公布的 Skill 入口发生意外等价。
pub(crate) fn normalize_absolute_lexical_path(
    path: &Path,
    current_dir: Option<&Path>,
) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        current_dir?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => return None,
            _ => normalized.push(component.as_os_str()),
        }
    }
    Some(normalized)
}

/// 在读取并解析完整 Skill 清单前，先按存储层支持的入口结构过滤目标路径，避免普通文件或
/// `references/scripts` 读取反复触发全目录扫描。
pub(crate) fn is_potential_skill_entry_path(skills_root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(skills_root) else {
        return false;
    };
    let parts = relative.iter().collect::<Vec<_>>();
    let is_skill_md =
        |name: &std::ffi::OsStr| name.to_string_lossy().eq_ignore_ascii_case("SKILL.md");
    let is_markdown = |name: &std::ffi::OsStr| {
        Path::new(name).extension().and_then(|ext| ext.to_str()) == Some("md")
    };
    let is_skills_dir =
        |name: &std::ffi::OsStr| name.to_string_lossy().eq_ignore_ascii_case("skills");

    match parts.as_slice() {
        [file] => is_markdown(file),
        [_skill_dir, file] => is_skill_md(file),
        [_package, skills_dir, file] => is_skills_dir(skills_dir) && is_markdown(file),
        [_package, skills_dir, _skill_dir, file] => is_skills_dir(skills_dir) && is_skill_md(file),
        _ => false,
    }
}

/// 由 LLM 一轮结果构造 assistant 消息（含 text / reasoning / tool_use 块）。
///
/// 任一 tool_use 的 input 不是合法 JSON 时返回 `Err`——调用方据此放弃持久化本轮
/// （绝不能把畸形入参静默当 {} 写进会话历史）。
pub(super) fn build_assistant_message(
    outcome: &rclaw_core::ChatOutcome,
) -> std::result::Result<Message, String> {
    let mut blocks = Vec::new();
    if !outcome.text.is_empty() {
        blocks.push(ContentBlock::text(outcome.text.clone()));
    }
    if let Some(r) = &outcome.reasoning {
        if !r.is_empty() {
            blocks.push(ContentBlock::reasoning(r));
        }
    }
    for tc in &outcome.tool_calls {
        let input: Value = serde_json::from_str(&tc.input)
            .map_err(|e| format!("工具 {} 入参不是合法 JSON: {e}", tc.name))?;
        blocks.push(ContentBlock::ToolUse {
            id: tc.id.clone(),
            name: tc.name.clone(),
            input,
        });
    }
    Ok(Message {
        id: 0,
        role: Role::Assistant,
        content: blocks,
        tool_call_id: None,
        ts: 0,
    })
}

/// 循环熔断合成结果的正文前缀（工具调用因重复指纹被整批拦下、并未真正执行；
/// `slice_executed_web_search` 据此排除熔断结果，不能把它误判成已执行联网搜索）。
pub(crate) const LOOP_CIRCUIT_OPEN_PREFIX: &str = "LOOP_CIRCUIT_OPEN:";

pub(crate) fn build_loop_circuit_result(
    outcome: &rclaw_core::ChatOutcome,
    fingerprints: &[String],
) -> Message {
    let detail = format!(
        "{} 同一规范化工具调用已重复达到 {} 次（{}）。本轮未执行工具。停止原样重试，改用不同参数或策略；若缺少必要信息，请明确请求。",
        LOOP_CIRCUIT_OPEN_PREFIX,
        REPEATED_TOOL_CALL_LIMIT,
        fingerprints.join(", ")
    );
    Message {
        id: 0,
        role: Role::User,
        content: outcome
            .tool_calls
            .iter()
            .map(|call| ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                content: detail.clone(),
                is_error: true,
            })
            .collect(),
        tool_call_id: None,
        ts: 0,
    }
}

/// 给带身份的 Cron 最终结果加任务标签。旧式无 job metadata 的内部 Cron 保持原文兼容。
pub(super) fn cron_report(msg: &BusMessage, body: &str, succeeded: bool) -> String {
    let Some(raw_name) = msg.cron_job_name() else {
        return body.to_string();
    };
    let name = raw_name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return body.to_string();
    }
    let status = if succeeded { "✅" } else { "⚠️" };
    format!("{status}【定时任务：{name}】\n{body}")
}

/// 给 cron_add 入参补上当前 turn 的 channel/chat_id（缺失或非法时）。
pub(super) fn patch_cron_add_input(input: &mut Value, msg: &BusMessage) {
    // channel 缺失 → 当前通道。
    let need_channel = input
        .get("channel")
        .and_then(|v| v.as_str())
        .is_none_or(|s| s.is_empty());
    if need_channel && !msg.channel.is_empty() {
        input["channel"] = json!(msg.channel);
    }
    // chat_id 缺失或 "cron" 且 channel 匹配当前 → 当前 chat_id。
    let channel_matches = input
        .get("channel")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s == msg.channel);
    if channel_matches && !msg.chat_id.is_empty() {
        let bad = input
            .get("chat_id")
            .and_then(|v| v.as_str())
            .is_none_or(|s| s.is_empty() || s == "cron");
        if bad {
            input["chat_id"] = json!(msg.chat_id);
        }
    }
}

/// 给 shell/Agent 工具注入仅供运行时使用的当前来源通道。
///
/// 所有外部 channel 共用媒体沙箱，不能靠目录反推出回执应属于哪个 channel。
/// 该字段不暴露在工具 schema 中；shell 执行时只将它映射为子进程环境变量
/// `RCLAW_SOURCE_CHANNEL`。这样无需修改进程级环境变量，并发 turn 也不会串线。
pub(super) fn patch_shell_turn_context(input: &mut Value, msg: &BusMessage) {
    patch_runtime_source_channel(input, &msg.channel);
}

pub(crate) fn patch_runtime_source_channel(input: &mut Value, source_channel: &str) {
    let Some(input) = input.as_object_mut() else {
        return;
    };
    // 即使当前来源为空也先移除该字段，避免模型输入或复用参数中的旧值冒充本轮来源。
    input.remove("_rclaw_source_channel");
    if !source_channel.is_empty() {
        input.insert("_rclaw_source_channel".to_string(), json!(source_channel));
    }
}

/// 给 Agent/Task 工具注入仅供运行时使用的发起会话 chat_id（后台完成唤醒的路由目标）。
/// 与 `_rclaw_source_channel` 同范式：运行时私有元数据，不暴露在工具 schema，
/// 模型输入中的旧值一律清除。
pub(crate) fn patch_runtime_source_chat(input: &mut Value, source_chat: &str) {
    let Some(input) = input.as_object_mut() else {
        return;
    };
    input.remove("_rclaw_source_chat");
    if !source_chat.is_empty() {
        input.insert("_rclaw_source_chat".to_string(), json!(source_chat));
    }
}

pub(super) fn is_parallel_agent_tool(name: &str) -> bool {
    matches!(name, "Agent" | "Task" | "PlanRun")
}

/// 把主任务本轮已经按需激活的包级 Skill 规则传给 Agent/Task 子任务。
///
/// 子 agent 使用独立的对话上下文，主任务临时注入的消息不会自然传播；因此在工具执行时
/// 追加到 `context`，既保留调用方原有共享上下文，也避免把包级规则常驻到所有子 agent。
pub(super) fn inject_package_skill_context(
    input: &mut Value,
    loaded_package_skills: &HashMap<PathBuf, String>,
) {
    if loaded_package_skills.is_empty() {
        return;
    }
    let Some(input) = input.as_object_mut() else {
        return;
    };

    let mut packages = loaded_package_skills.iter().collect::<Vec<_>>();
    packages.sort_by_key(|(path, _)| *path);
    let inherited = packages
        .into_iter()
        .map(|(path, content)| {
            format!(
                "### Package rules from {}\n\n{}",
                path.display(),
                content.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let inherited = format!("## Active Package Skill Rules (inherited)\n\n{inherited}");

    let context = input
        .get("context")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|context| !context.is_empty())
        .map(|context| format!("{context}\n\n{inherited}"))
        .unwrap_or(inherited);
    input.insert("context".into(), Value::String(context));
}
