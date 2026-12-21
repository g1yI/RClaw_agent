use super::*;

use crate::turn::tool_events::ToolBatchBegun;
use rclaw_core::TokenUsage;
use rclaw_store::session::SessionStore;
use tokio::sync::broadcast;

pub(super) const DEFAULT_MAX_TOOL_ITER: usize = 256;
pub(super) const MAX_TOOL_ITER: usize = 256;
pub(super) const DEFAULT_MAX_OUTPUT_CHARS: usize = 48_000;
pub(super) const MAX_OUTPUT_CHARS: usize = 120_000;
pub(super) const EXECUTION_EVENT_TAIL: usize = 64;
/// 启动恢复时最多把多少条【已终态】的历史执行装进内存登记表（最近的优先）；更早的只留在
/// 库里。每条执行的事件里都整份带着 spec，长寿命安装如果把全部历史都装载，启动内存按
/// 历史总量线性增长（APK 上直接 OOM）。
const RECOVERED_TERMINAL_EXECUTIONS_MAX: usize = 256;
/// 库里保留的已终态执行流上限：超出的最旧流在启动时删除。未终态（可 AgentResume）的流
/// 不在此列。
const RETAINED_TERMINAL_EXECUTION_STREAMS: usize = 1_000;

pub(super) type RegistryLink = Arc<OnceLock<Arc<ToolRegistry>>>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExecutionState {
    Queued,
    Running,
    Waiting,
    Cancelling,
    Succeeded,
    Failed,
    Cancelled,
}

impl ExecutionState {
    pub(super) fn is_terminal(&self) -> bool {
        matches!(
            self,
            ExecutionState::Succeeded | ExecutionState::Failed | ExecutionState::Cancelled
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ExecutionProgress {
    pub(super) completed_steps: usize,
    pub(super) total_steps: usize,
    pub(super) stage: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct StructuredHandoff {
    pub(super) goal: String,
    pub(super) summary: String,
    pub(super) evidence: Vec<String>,
    pub(super) artifacts: Vec<String>,
    pub(super) open_risks: Vec<String>,
    pub(super) validation: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ExecutionSnapshot {
    pub(super) agent_id: String,
    pub(super) spec: AgentTaskSpec,
    pub(super) state: ExecutionState,
    pub(super) progress: ExecutionProgress,
    pub(super) handoff: Option<StructuredHandoff>,
    pub(super) error: Option<String>,
    /// 子 Agent 发布器产生并在共享媒体沙箱中验证过的 marker。
    #[serde(default)]
    pub(super) validated_media_markers: Vec<String>,
    /// 即使发布失败也要保留尝试状态，避免父 Agent 随后声称附件已经发送。
    #[serde(default)]
    pub(super) media_publish_attempted: bool,
    /// 发起方 turn 的文件工具权限是否为 Unrestricted（max 权限会话）。恢复（AgentResume）
    /// 按它还原沙箱，而不是继承恢复者所在会话的权限；缺省 false = 沙箱（安全方向）。
    #[serde(default)]
    pub(super) unrestricted: bool,
    /// 子代理仍未解决的副作用工具错误的运行时披露块（空串 = 无）。随快照走
    /// AgentStatus／AgentWait——无团队的后台任务不发团队邮箱，这是父代理看到披露
    /// 的唯一通道（codex 第 3 轮 P1）。
    #[serde(default)]
    pub(super) unresolved_disclosure: String,
    pub(super) created_at: String,
    pub(super) updated_at: String,
    pub(super) recovered: bool,
    /// 本次运行首次进入 Running 的时刻（RFC3339）；排队中为 None，AgentResume 重跑时
    /// 重置——「运行了多长时间」只算真正在跑的这一段，不含重启前后的空档。
    #[serde(default)]
    pub(super) started_at: Option<String>,
    /// 进入终态的时刻（RFC3339）；非终态为 None。
    #[serde(default)]
    pub(super) finished_at: Option<String>,
    /// 累计 token 用量 / 模型调用次数（按每次模型结果累加）。
    #[serde(default)]
    pub(super) usage: ExecutionUsage,
}

/// 子代理累计 token 用量：provider 上报的真实 usage 逐次模型调用累加；provider 没报
/// usage 的调用只计次数（`unreported_calls` > 0 时 token 数只是下限）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    /// 已拿到结果的模型调用次数（含未上报 usage 的）。
    pub model_calls: u32,
    /// 其中未上报 usage 的调用次数。
    pub unreported_calls: u32,
}

impl ExecutionUsage {
    fn add(&mut self, usage: Option<TokenUsage>) {
        self.model_calls = self.model_calls.saturating_add(1);
        match usage {
            Some(usage) => {
                self.prompt_tokens = self.prompt_tokens.saturating_add(usage.prompt_tokens);
                self.completion_tokens = self
                    .completion_tokens
                    .saturating_add(usage.completion_tokens);
                self.total_tokens = self.total_tokens.saturating_add(usage.total_tokens);
            }
            None => self.unreported_calls = self.unreported_calls.saturating_add(1),
        }
    }
}

/// 执行登记表的直播更新（宿主订阅后转成 UI 事件）。
///
/// 只是加速通道：事实源仍是登记表（[`AgentToolRuntime::executions_payload`] /
/// [`AgentToolRuntime::execution_detail`]）与 transcript 库；订阅方漏掉事件（广播队列
/// 滞后）时重新拉全量即可对齐。
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionUpdate {
    /// 某条执行的列表级快照变化（与 `executions_payload` 的 `executions[]` 条目同形）。
    Snapshot { execution: Value },
    /// 执行记录被清除（清除历史 / 会话删除级联）。
    Removed { agent_ids: Vec<String> },
    /// 一批工具即将执行（在跑的工具行直播；落库后由 `Transcript` 接替为持久化条目）。
    ToolsBegun {
        agent_id: String,
        batch: ToolBatchBegun,
    },
    /// transcript 有新行落库，`cursor` = 最新行 id（UI 按游标增量拉取）。
    Transcript { agent_id: String, cursor: i64 },
}

/// 广播队列容量：订阅方（UI 事件桥）消费很快，滞后只会发生在它完全卡住时——届时丢
/// 旧事件并由订阅方按 `Lagged` 重拉全量，不在运行时侧攒无界队列。
const EXECUTION_UPDATE_CAPACITY: usize = 512;
/// 每条执行的用户插话收件箱上限（子代理只在安全点消费；堆积说明它卡在长工具里）。
const EXECUTION_INBOX_LIMIT: usize = 32;
/// 单条用户插话的字符上限（进入子代理上下文的是原文；过长直接拒绝而不是静默截断）。
pub const EXECUTION_INBOX_MESSAGE_MAX_CHARS: usize = 8_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ExecutionLogEntry {
    pub(super) event: String,
    pub(super) timestamp: String,
    pub(super) snapshot: ExecutionSnapshot,
}

/// [`ExecutionLogEntry`] 的扫库探针：清理窗口外终态流时只需要「终态了没有、源自哪个
/// 会话」，整份快照（`spec.context` 可达数十 KB）在 Rust 侧不建 `Value` 树、不物化，
/// 每行解析完即丢。字段名与 serde 属性必须与 [`ExecutionLogEntry`] / [`ExecutionSnapshot`]
/// / [`AgentTaskSpec`] 保持一致：探针只硬性要求 `snapshot.state`（须是认识的状态值）与
/// `snapshot.spec` 存在，两个会话字段缺省为空串，所以本版本写出的任何流都解析得了（比
/// 启动恢复的全量解析更宽松——别的版本改了探针不读的字段、恢复装不进登记表的终态流，
/// 这里仍会按终态清掉；「清除历史」/ 会话删除本就是全库语义。别的版本新增了状态值的流
/// 则解析失败被跳过，不误删）。反过来，会话字段名漂移会被 `#[serde(default)]` 吞成空串
/// 而不是解析失败，表现为会话级联「清不掉」——
/// `execution_log_probe_reads_the_same_fields_as_the_full_entry` 与会话级联测试盯着这点。
#[derive(Deserialize)]
pub(super) struct ExecutionLogProbe {
    pub(super) snapshot: ExecutionSnapshotProbe,
}

#[derive(Deserialize)]
pub(super) struct ExecutionSnapshotProbe {
    pub(super) state: ExecutionState,
    pub(super) spec: ExecutionSpecProbe,
}

#[derive(Deserialize)]
pub(super) struct ExecutionSpecProbe {
    #[serde(default)]
    pub(super) source_channel: String,
    #[serde(default)]
    pub(super) origin_chat_id: String,
}

/// 执行清理的范围：全部，或只清源自某个会话（通道 + chat_id）的。登记表内（内存快照）
/// 与登记表外（扫库探针）两条路径共用同一判定，不会走散。
enum CleanupScope {
    All,
    Session { channel: String, chat_id: String },
}

impl CleanupScope {
    fn covers(&self, source_channel: &str, origin_chat_id: &str) -> bool {
        match self {
            CleanupScope::All => true,
            CleanupScope::Session { channel, chat_id } => {
                source_channel == channel && origin_chat_id == chat_id
            }
        }
    }
}

pub(super) struct ExecutionRecord {
    pub(super) snapshot: ExecutionSnapshot,
    pub(super) events: Vec<ExecutionLogEntry>,
    pub(super) cancel: Option<CancellationToken>,
    pub(super) notify: Arc<Notify>,
    /// 用户（宿主 UI）发给该子代理、尚未被它在安全点消费的插话。
    pub(super) inbox: Vec<String>,
}

impl ExecutionRecord {
    pub(super) fn new(
        snapshot: ExecutionSnapshot,
        events: Vec<ExecutionLogEntry>,
        cancel: Option<CancellationToken>,
    ) -> Self {
        ExecutionRecord {
            snapshot,
            events,
            cancel,
            notify: Arc::new(Notify::new()),
            inbox: Vec::new(),
        }
    }

    /// 本进程正在跑（持有取消句柄且未终态）——可取消、可插话。
    fn live(&self) -> bool {
        self.cancel.is_some() && !self.snapshot.state.is_terminal()
    }
}

#[derive(Clone)]
pub(super) struct ExecutionControl {
    pub(super) agent_id: String,
    pub(super) cancel: CancellationToken,
}

#[derive(Default)]
pub(super) struct ExecutionOutcomeUpdate {
    pub(super) handoff: Option<StructuredHandoff>,
    pub(super) error: Option<String>,
    pub(super) validated_media_markers: Vec<String>,
    pub(super) media_publish_attempted: bool,
    pub(super) unresolved_disclosure: String,
}

pub(super) fn controlled_transition_failure(
    control: &ExecutionControl,
    error: String,
    completed_steps: usize,
    media_publish_attempted: bool,
) -> RunTaskFailure {
    if control.cancel.is_cancelled() {
        RunTaskFailure::Cancelled {
            reason: "任务在状态切换期间收到取消请求".to_string(),
            completed_steps,
            media_publish_attempted,
        }
    } else {
        RunTaskFailure::Failed {
            error,
            completed_steps,
            media_publish_attempted,
        }
    }
}

tokio::task_local! {
    pub(super) static CURRENT_AGENT: AgentIdentity;
    /// 当前计划步骤上下文 (plan_id, step_id)（Layer 3：escalate 定位 journal 用）。
    pub(super) static CURRENT_PLAN: Option<(String, String)>;
}

/// 当前计划步骤上下文；非计划步骤 / 作用域外返回 None。
pub(crate) fn current_plan_context() -> Option<(String, String)> {
    CURRENT_PLAN
        .try_with(std::clone::Clone::clone)
        .ok()
        .flatten()
}

#[derive(Clone, Debug)]
pub(super) struct AgentIdentity {
    pub(super) team_name: Option<String>,
    pub(super) name: String,
    pub(super) agent_id: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct TeamRuntimeState {
    pub(super) active_team: Option<String>,
    pub(super) teams: HashMap<String, TeamRecord>,
}

/// 每成员邮箱一个的显式唤醒句柄表（键 = (team, member)）。
type MailboxNotifyMap = HashMap<(String, String), Arc<Notify>>;

/// 协作域的唯一持久状态所有者。
///
/// 团队、任务、mailbox 与后台执行记录的锁和事件目录不再泄漏给运行时或工具适配器；
/// 所有写入都先追加事件日志，再提交内存快照，恢复也只在这里发生。
#[derive(Clone)]
pub(super) struct CollaborationState {
    teams: Arc<Mutex<TeamRuntimeState>>,
    executions: Arc<Mutex<HashMap<String, ExecutionRecord>>>,
    /// M2 显式唤醒：每 (team, member) 一个 Notify。SendMessage(wake=true) 唤醒
    /// 正在 `AgentWait` / `TaskList(wait_timeout_ms)` 上等待邮箱的成员，替代旧的
    /// 200ms 轮询。唤醒只作用于【自己选择等待中】的工具调用——没有任何机制能让
    /// SendMessage 中断或调度主循环（root 的邮箱只在它自然的轮次边界被读取）。
    mailbox_notifies: Arc<Mutex<MailboxNotifyMap>>,
    /// `state.sqlite` journal：团队运行态快照流 + 每个子 agent 的执行事件流。
    journal: JournalStore,
    /// 子代理 transcript 所在的会话库（与 journal 同一连接；通道 [`SUBAGENT_CHANNEL`]、
    /// chat_id = agent_id）。这里只负责随执行记录一起删除，写入在运行时循环里。
    transcript: SessionStore,
    /// 执行登记表直播广播（宿主 UI 订阅）。无订阅者时 send 失败是正常态，忽略。
    updates: broadcast::Sender<ExecutionUpdate>,
    /// 测试注入：模拟持久化失败（旧实现靠把事件目录换成文件触发 IO 错误）。
    #[cfg(test)]
    fail_persistence: Arc<std::sync::atomic::AtomicBool>,
}

impl CollaborationState {
    pub(super) fn open(journal: JournalStore, transcript: SessionStore) -> Self {
        let teams = recover_team_state(&journal);
        let (executions, pruned) = recover_execution_records_inner(&journal);
        // 启动时被裁掉的最旧终态执行流：它们的 transcript 一并删除，否则会话库里会无限
        // 积累再也无人能打开的子代理记录。
        for agent_id in &pruned {
            if let Err(error) = transcript.delete_session(SUBAGENT_CHANNEL, agent_id) {
                tracing::warn!("清理子 agent transcript {agent_id} 失败: {error}");
            }
        }
        let (updates, _) = broadcast::channel(EXECUTION_UPDATE_CAPACITY);
        Self {
            teams: Arc::new(Mutex::new(teams)),
            executions: Arc::new(Mutex::new(executions)),
            mailbox_notifies: Arc::new(Mutex::new(HashMap::new())),
            journal,
            transcript,
            updates,
            #[cfg(test)]
            fail_persistence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// 订阅执行登记表直播（见 [`ExecutionUpdate`]）。
    pub(super) fn subscribe_updates(&self) -> broadcast::Receiver<ExecutionUpdate> {
        self.updates.subscribe()
    }

    fn publish(&self, update: ExecutionUpdate) {
        // 没有订阅者（CLI / 无头 APK 服务期）时 send 返回 Err，属正常态。
        let _ = self.updates.send(update);
    }

    fn publish_snapshot(&self, record: &ExecutionRecord) {
        self.publish(ExecutionUpdate::Snapshot {
            execution: execution_list_item(&record.snapshot, record.live(), record.inbox.len()),
        });
    }

    /// transcript 新行落库后的游标广播（运行时写完行调用）。
    pub(super) fn publish_transcript(&self, agent_id: &str, cursor: i64) {
        self.publish(ExecutionUpdate::Transcript {
            agent_id: agent_id.to_string(),
            cursor,
        });
    }

    /// 一批工具即将执行（在跑的工具行直播）。
    pub(super) fn publish_tools_begun(&self, agent_id: &str, batch: ToolBatchBegun) {
        self.publish(ExecutionUpdate::ToolsBegun {
            agent_id: agent_id.to_string(),
            batch,
        });
    }

    /// 团队状态变更落 journal（先写后提交内存态；写失败则状态不变）。
    fn persist_team_state(&self, event: &str, state: &TeamRuntimeState) -> Result<(), String> {
        self.check_persistence_injection()?;
        append_team_state_log(&self.journal, event, state)
    }

    /// 执行事件落 journal（同上：持久化成功才提交内存态）。
    fn persist_execution(&self, entry: &ExecutionLogEntry) -> Result<(), String> {
        self.check_persistence_injection()?;
        append_execution_log(&self.journal, entry)
    }

    #[cfg(test)]
    fn check_persistence_injection(&self) -> Result<(), String> {
        if self
            .fail_persistence
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err("测试注入：事件持久化失败".to_string());
        }
        Ok(())
    }

    #[cfg(not(test))]
    fn check_persistence_injection(&self) -> Result<(), String> {
        Ok(())
    }

    /// 之后所有事件持久化都失败（验证「写失败不提交状态」的测试用）。
    #[cfg(test)]
    pub(super) fn fail_persistence_for_test(&self) {
        self.fail_persistence
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn journal(&self) -> &JournalStore {
        &self.journal
    }

    /// 取（或建）某成员邮箱的 Notify 句柄（等待方先注册 `notified()`，再复查邮箱）。
    pub(super) async fn mailbox_notify(&self, team_name: &str, name: &str) -> Arc<Notify> {
        self.mailbox_notifies
            .lock()
            .await
            .entry((team_name.to_string(), name.to_string()))
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    /// 唤醒某成员邮箱的全部等待者（无等待者时为 no-op）。
    pub(super) async fn wake_mailbox(&self, team_name: &str, name: &str) {
        let notify = self.mailbox_notify(team_name, name).await;
        notify.notify_waiters();
    }

    async fn mutate_team<R>(
        &self,
        event: &str,
        mutate: impl FnOnce(&mut TeamRuntimeState) -> Result<(R, bool), String>,
    ) -> Result<R, String> {
        let mut state = self.teams.lock().await;
        let mut next = state.clone();
        let (result, changed) = mutate(&mut next)?;
        if changed {
            self.persist_team_state(event, &next)?;
            *state = next;
        }
        Ok(result)
    }

    pub(super) async fn active_team_name(&self) -> Option<String> {
        self.teams.lock().await.active_team.clone()
    }

    pub(super) async fn team_snapshot(&self, team_name: &str) -> Option<TeamRecord> {
        self.teams.lock().await.teams.get(team_name).cloned()
    }

    pub(super) async fn team_exists(&self, team_name: &str) -> bool {
        self.teams.lock().await.teams.contains_key(team_name)
    }

    pub(super) async fn register_member(
        &self,
        team_name: String,
        member: TeamMember,
        identity: AgentIdentity,
    ) -> Result<Option<AgentIdentity>, String> {
        self.mutate_team("member_registered", move |state| {
            let team = state
                .teams
                .get_mut(&team_name)
                .ok_or_else(|| format!("Team not found: {team_name}"))?;
            if team
                .members
                .get(&member.name)
                .is_some_and(|existing| existing.is_active)
            {
                return Err(format!(
                    "Team member \"{}\" is already active; wait for it to finish or use a unique name",
                    member.name
                ));
            }
            if let Some(existing) = team.members.values().find(|existing| {
                existing.name != member.name && existing.agent_id == member.agent_id
            }) {
                return Err(format!(
                    "Team member \"{}\" conflicts with existing member \"{}\" after name normalization; use a distinct name",
                    member.name, existing.name
                ));
            }
            team.members.insert(member.name.clone(), member);
            Ok((Some(identity), true))
        })
        .await
    }

    pub(super) async fn mark_member_inactive(&self, team_name: String, name: String) {
        if let Err(error) = self
            .mutate_team("member_inactive", move |state| {
                let Some(member) = state
                    .teams
                    .get_mut(&team_name)
                    .and_then(|team| team.members.get_mut(&name))
                else {
                    return Ok(((), false));
                };
                let changed = member.is_active;
                member.is_active = false;
                Ok(((), changed))
            })
            .await
        {
            tracing::warn!("持久化成员 inactive 状态失败: {error}");
        }
    }

    pub(super) async fn drain_mailbox(
        &self,
        team_name: String,
        name: String,
        explicit_agent_id: Option<String>,
    ) -> Vec<TeamMessage> {
        match self
            .mutate_team("mailbox_drained", move |state| {
                let Some(team) = state.teams.get_mut(&team_name) else {
                    return Ok((Vec::new(), false));
                };
                let mut messages = team.mailboxes.remove(&name).unwrap_or_default();
                let agent_id = explicit_agent_id.or_else(|| {
                    team.members
                        .get(&name)
                        .map(|member| member.agent_id.clone())
                });
                if let Some(agent_id) = agent_id.filter(|agent_id| agent_id != &name) {
                    messages.extend(team.mailboxes.remove(&agent_id).unwrap_or_default());
                }
                let changed = !messages.is_empty();
                Ok((messages, changed))
            })
            .await
        {
            Ok(messages) => messages,
            Err(error) => {
                tracing::warn!("读取并持久化 mailbox 失败: {error}");
                Vec::new()
            }
        }
    }

    pub(super) async fn publish_background_completion(
        &self,
        team_name: String,
        member_name: String,
        message: TeamMessage,
    ) {
        let team_name_for_wake = team_name.clone();
        if let Err(error) = self
            .mutate_team("background_completion_published", move |state| {
                let Some(team) = state.teams.get_mut(&team_name) else {
                    return Ok(((), false));
                };
                if let Some(member) = team.members.get_mut(&member_name) {
                    member.is_active = false;
                }
                team.mailboxes
                    .entry("team-lead".to_string())
                    .or_default()
                    .push(message);
                Ok(((), true))
            })
            .await
        {
            tracing::warn!("持久化后台完成消息失败: {error}");
            return;
        }
        // 若 lead 正在自己的工具调用里等待邮箱（TaskList wait），立即送达；
        // 这不是唤醒主循环——跨 turn 的唤醒另由 Layer 4 的 background_wake 合批投递。
        self.wake_mailbox(&team_name_for_wake, "team-lead").await;
    }

    pub(super) async fn create_team(
        &self,
        team_name: String,
        description: Option<String>,
        agent_type: Option<String>,
    ) -> Result<TeamRecord, String> {
        self.mutate_team("team_created", move |state| {
            if let Some(existing_team) = state.active_team.as_deref() {
                return Err(format!(
                    "Already leading team \"{existing_team}\". Use TeamDelete to end the current team before creating a new one."
                ));
            }
            state.active_team = Some(team_name.clone());
            let team = TeamRecord::new(team_name.clone(), description, agent_type);
            state.teams.insert(team_name, team.clone());
            Ok((team, true))
        })
        .await
    }

    pub(super) async fn delete_team(&self, team_name: String) -> Result<Value, String> {
        self.mutate_team("team_deleted", move |state| {
            if let Some(team) = state.teams.get(&team_name) {
                let active_members = team
                    .members
                    .values()
                    .filter(|member| member.name != "team-lead" && member.is_active)
                    .map(|member| {
                        member
                            .agent_type
                            .as_deref()
                            .map(|agent_type| format!("{} ({agent_type})", member.name))
                            .unwrap_or_else(|| member.name.clone())
                    })
                    .collect::<Vec<_>>();
                if !active_members.is_empty() {
                    return Ok((
                        json!({
                            "success": false,
                            "message": format!(
                                "Cannot cleanup team with {} active member(s): {}. Send shutdown_request first and wait for them to finish.",
                                active_members.len(),
                                active_members.join(", ")
                            ),
                            "team_name": team_name
                        }),
                        false,
                    ));
                }
            }
            let removed = state.teams.remove(&team_name).is_some();
            let cleared_active = state.active_team.as_deref() == Some(team_name.as_str());
            if cleared_active {
                state.active_team = None;
            }
            let success = removed || cleared_active;
            Ok((
                json!({
                    "success": success,
                    "message": if success {
                        format!("Cleaned up team \"{}\"", team_name)
                    } else {
                        format!("Team not found: {team_name}")
                    },
                    "team_name": team_name
                }),
                success,
            ))
        })
        .await
    }

    pub(super) async fn create_task(
        &self,
        team_name: String,
        subject: String,
        description: String,
        active_form: Option<String>,
        metadata: Option<Value>,
    ) -> Result<(String, String), String> {
        self.mutate_team("task_created", move |state| {
            let team = state
                .teams
                .get_mut(&team_name)
                .ok_or_else(|| format!("Team not found: {team_name}. Call TeamCreate first."))?;
            let id = team.next_task_id.to_string();
            team.next_task_id += 1;
            team.tasks.insert(
                id.clone(),
                TeamTask {
                    id: id.clone(),
                    subject: subject.clone(),
                    description,
                    active_form,
                    status: "queued".to_string(),
                    owner: None,
                    blocks: Vec::new(),
                    blocked_by: Vec::new(),
                    metadata,
                },
            );
            Ok(((id, subject), true))
        })
        .await
    }

    pub(super) async fn update_task(
        &self,
        team_name: String,
        task_id: String,
        input: Value,
    ) -> Result<Value, String> {
        self.mutate_team("task_updated", move |state| {
            let team = state
                .teams
                .get_mut(&team_name)
                .ok_or_else(|| format!("Team not found: {team_name}"))?;
            if get_str(&input, "status") == Some("deleted") {
                let removed = team.tasks.remove(&task_id).is_some();
                return Ok((
                    json!({
                        "success": removed,
                        "taskId": task_id,
                        "updatedFields": ["deleted"]
                    }),
                    removed,
                ));
            }
            let Some(task) = team.tasks.get_mut(&task_id) else {
                return Ok((
                    json!({
                        "success": false,
                        "taskId": task_id,
                        "updatedFields": [],
                        "error": "Task not found"
                    }),
                    false,
                ));
            };
            let mut updated = Vec::new();
            if let Some(subject) = get_str(&input, "subject") {
                task.subject = subject.to_string();
                updated.push("subject");
            }
            if let Some(description) = get_str(&input, "description") {
                task.description = description.to_string();
                updated.push("description");
            }
            if let Some(active_form) = get_str(&input, "activeForm") {
                task.active_form = Some(active_form.to_string());
                updated.push("activeForm");
            }
            if let Some(status) = get_str(&input, "status") {
                let normalized = match status {
                    "queued" | "running" | "waiting" | "cancelling" | "succeeded" | "failed"
                    | "cancelled" => Some(status),
                    "pending" => Some("queued"),
                    "in_progress" => Some("running"),
                    "completed" => Some("succeeded"),
                    _ => None,
                };
                let Some(normalized) = normalized else {
                    return Err(format!("invalid status for TaskUpdate: {status}"));
                };
                if !valid_task_state_transition(&task.status, normalized) {
                    return Err(format!(
                        "invalid task lifecycle transition: {} -> {}",
                        task.status, normalized
                    ));
                }
                task.status = normalized.to_string();
                updated.push("status");
                if normalized == "running" && task.owner.is_none() {
                    if let Ok(identity) = CURRENT_AGENT.try_with(Clone::clone) {
                        task.owner = Some(identity.name);
                        updated.push("owner");
                    }
                }
            }
            if let Some(owner) = get_str(&input, "owner") {
                let owner = owner.trim();
                if owner.is_empty() {
                    return Err("owner must not be empty".to_string());
                }
                task.owner = Some(owner.to_string());
                updated.push("owner");
            }
            if let Some(items) = input.get("addBlocks").and_then(Value::as_array) {
                for item in items.iter().filter_map(Value::as_str) {
                    if !task.blocks.iter().any(|existing| existing == item) {
                        task.blocks.push(item.to_string());
                    }
                }
                updated.push("blocks");
            }
            if let Some(items) = input.get("addBlockedBy").and_then(Value::as_array) {
                for item in items.iter().filter_map(Value::as_str) {
                    if !task.blocked_by.iter().any(|existing| existing == item) {
                        task.blocked_by.push(item.to_string());
                    }
                }
                updated.push("blockedBy");
            }
            if input.get("metadata").is_some() {
                task.metadata = input.get("metadata").cloned();
                updated.push("metadata");
            }
            let changed = !updated.is_empty();
            Ok((
                json!({
                    "success": changed,
                    "taskId": task_id,
                    "updatedFields": updated,
                    "statusChange": null,
                    "error": if changed {
                        Value::Null
                    } else {
                        Value::String("No update fields provided".to_string())
                    }
                }),
                changed,
            ))
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_message(
        &self,
        team_name: String,
        sender: String,
        sender_agent_id: String,
        to: String,
        content: String,
        summary: Option<String>,
        timestamp: String,
        wake: bool,
    ) -> Result<Value, String> {
        let team_name_for_wake = team_name.clone();
        let response = self
            .mutate_team("message_sent", move |state| {            let team = state
                .teams
                .get_mut(&team_name)
                .ok_or_else(|| format!("Team not found: {team_name}"))?;
            let sender_inserted = if !team.members.contains_key(&sender) {
                team.members.insert(
                    sender.clone(),
                    TeamMember {
                        agent_id: sender_agent_id,
                        name: sender.clone(),
                        agent_type: None,
                        is_active: true,
                    },
                );
                true
            } else {
                false
            };
            let recipients = if to == "*" {
                team.members
                    .values()
                    .filter(|member| member.name != sender && member.is_active)
                    .map(|member| member.name.clone())
                    .collect::<Vec<_>>()
            } else if let Some(member_name) = team
                .members
                .values()
                .find(|member| member.name == to || member.agent_id == to)
                .map(|member| member.name.clone())
            {
                vec![member_name]
            } else {
                return Err(format!("Team member not found: {to}"));
            };
            if recipients.is_empty() {
                return Ok((
                    json!({
                        "success": true,
                        "skipped": true,
                        "message": "No active teammates to broadcast to",
                        "recipients": []
                    }),
                    sender_inserted,
                ));
            }
            for recipient in &recipients {
                team.mailboxes
                    .entry(recipient.clone())
                    .or_default()
                    .push(TeamMessage {
                        from: sender.clone(),
                        to: recipient.clone(),
                        summary: summary.clone(),
                        content: content.clone(),
                        ts: timestamp.clone(),
                        validated_media_markers: Vec::new(),
                        media_publish_attempted: false,
                    });
            }
            let observed_by_team_lead = sender != "team-lead"
                && !recipients.iter().any(|recipient| recipient == "team-lead");
            if observed_by_team_lead {
                let observed_target = if to == "*" {
                    "*".to_string()
                } else {
                    recipients.join(",")
                };
                team.mailboxes
                    .entry("team-lead".to_string())
                    .or_default()
                    .push(TeamMessage {
                        from: sender.clone(),
                        to: observed_target,
                        summary: summary.clone(),
                        content: content.clone(),
                        ts: timestamp,
                        validated_media_markers: Vec::new(),
                        media_publish_attempted: false,
                    });
            }
            Ok((
                json!({
                    "success": true,
                    "message": if to == "*" {
                        format!("Message broadcast to {} teammate(s): {}", recipients.len(), recipients.join(", "))
                    } else {
                        format!("Message sent to {}'s inbox", to)
                    },
                    "recipients": recipients,
                    "observed_by_team_lead": observed_by_team_lead,
                    "routing": {
                        "sender": sender,
                        "target": if to == "*" { "@team".to_string() } else { format!("@{to}") },
                        "summary": summary,
                        "content": content
                    }
                }),
                true,
            ))
        })
        .await?;
        // M2 显式唤醒：wake=true 时唤醒【收件人】的邮箱等待者（AgentWait /
        // TaskList wait 的等待）。只唤醒收件人，不唤醒 team-lead 的观察副本——
        // 硬规则：子 agent 不能唤醒主循环，root 的邮箱只在它自己自然的轮次边界
        // （或它主动调用 TaskList(wait) 时）被读取。
        if wake && response["success"].as_bool() == Some(true) {
            if let Some(recipients) = response["recipients"].as_array() {
                let recipients = recipients
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>();
                for recipient in recipients {
                    self.wake_mailbox(&team_name_for_wake, &recipient).await;
                }
            }
        }
        Ok(response)
    }

    pub(super) async fn transition_execution(
        &self,
        agent_id: &str,
        state: ExecutionState,
        completed_steps: usize,
        stage: impl Into<String>,
        outcome: ExecutionOutcomeUpdate,
        event: &str,
    ) -> Result<ExecutionSnapshot, String> {
        let (snapshot, notify) = {
            let mut executions = self.executions.lock().await;
            let record = executions
                .get_mut(agent_id)
                .ok_or_else(|| format!("unknown agent execution: {agent_id}"))?;
            if !valid_execution_state_transition(&record.snapshot.state, &state) {
                return Err(format!(
                    "invalid execution lifecycle transition: {:?} -> {:?}",
                    record.snapshot.state, state
                ));
            }
            let mut snapshot = record.snapshot.clone();
            snapshot.state = state;
            snapshot.progress.completed_steps = completed_steps.min(snapshot.progress.total_steps);
            snapshot.progress.stage = stage.into();
            snapshot.handoff = outcome.handoff;
            snapshot.error = outcome.error;
            snapshot.validated_media_markers = outcome.validated_media_markers;
            snapshot.media_publish_attempted = outcome.media_publish_attempted;
            snapshot.unresolved_disclosure = outcome.unresolved_disclosure;
            snapshot.updated_at = chrono::Utc::now().to_rfc3339();
            // 计时锚点：离开 Queued 即开跑（Queued 只能转 Running / Cancelling）；终态盖
            // 结束时刻。取消请求本身不算开跑（排队中被取消的执行没有运行时长）。
            if snapshot.started_at.is_none() && snapshot.state == ExecutionState::Running {
                snapshot.started_at = Some(snapshot.updated_at.clone());
            }
            if snapshot.state.is_terminal() {
                snapshot.finished_at = Some(snapshot.updated_at.clone());
            }
            let entry = ExecutionLogEntry {
                event: event.to_string(),
                timestamp: snapshot.updated_at.clone(),
                snapshot: snapshot.clone(),
            };
            self.persist_execution(&entry)?;
            record.snapshot = snapshot.clone();
            if record.snapshot.state.is_terminal() {
                record.cancel = None;
                // 终态后没人再消费插话；留着只会在下次 live 判定前误导「有待读消息」。
                record.inbox.clear();
            }
            record.events.push(entry);
            trim_execution_events(&mut record.events);
            self.publish_snapshot(record);
            (snapshot, Arc::clone(&record.notify))
        };
        notify.notify_waiters();
        Ok(snapshot)
    }

    /// 一次模型调用的 token 用量累加到执行快照（内存态 + 直播；随下一次状态切换落盘——
    /// 模型结果紧接着就是 `model_result` 切换，不单独写 journal）。
    pub(super) async fn record_model_usage(&self, agent_id: &str, usage: Option<TokenUsage>) {
        let mut executions = self.executions.lock().await;
        let Some(record) = executions.get_mut(agent_id) else {
            return;
        };
        record.snapshot.usage.add(usage);
        // updated_at 同步推进：UI 以它判定事件快照与全量列表谁更新。
        record.snapshot.updated_at = chrono::Utc::now().to_rfc3339();
        self.publish_snapshot(record);
    }

    /// 用户（宿主 UI）向正在跑的子代理插话：进入该执行的收件箱，子代理在下一个安全点
    /// （模型推理前后）把它作为 user 消息读入上下文。只接受本进程在跑的执行——重启后
    /// 恢复的 waiting 记录没有执行者，先 AgentResume；终态 / 取消中的不再接收。
    pub(super) async fn post_execution_message(
        &self,
        agent_id: &str,
        text: &str,
    ) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("消息为空".to_string());
        }
        if text.chars().count() > EXECUTION_INBOX_MESSAGE_MAX_CHARS {
            return Err(format!(
                "消息过长（上限 {EXECUTION_INBOX_MESSAGE_MAX_CHARS} 字符）"
            ));
        }
        let mut executions = self.executions.lock().await;
        let record = executions
            .get_mut(agent_id)
            .ok_or_else(|| format!("unknown agent execution: {agent_id}"))?;
        if record.snapshot.state.is_terminal() {
            return Err("该子 Agent 已结束，不再接收消息".to_string());
        }
        if record.snapshot.state == ExecutionState::Cancelling {
            return Err("该子 Agent 正在取消，不再接收消息".to_string());
        }
        if record.cancel.is_none() {
            return Err(
                "该子 Agent 不在本进程运行（重启后恢复的记录需先 AgentResume）".to_string(),
            );
        }
        if record.inbox.len() >= EXECUTION_INBOX_LIMIT {
            return Err(format!(
                "该子 Agent 还有 {} 条消息未读（它正在长时间的工具执行中），请稍后再发",
                record.inbox.len()
            ));
        }
        record.inbox.push(text.to_string());
        record.snapshot.updated_at = chrono::Utc::now().to_rfc3339();
        self.publish_snapshot(record);
        Ok(())
    }

    /// 子代理在安全点取走全部待读插话（取走即清空）。
    pub(super) async fn drain_execution_inbox(&self, agent_id: &str) -> Vec<String> {
        let mut executions = self.executions.lock().await;
        let Some(record) = executions.get_mut(agent_id) else {
            return Vec::new();
        };
        if record.inbox.is_empty() {
            return Vec::new();
        }
        let drained = std::mem::take(&mut record.inbox);
        record.snapshot.updated_at = chrono::Utc::now().to_rfc3339();
        self.publish_snapshot(record);
        drained
    }

    /// 终态持久化失败后的兜底：后台 future 已经结束，记录却停在非终态且仍持有取消句柄——
    /// 会被 [`Self::active_execution_count`] 一直当作在飞，磁盘满一阵攒够上限后就再也发不出
    /// 新子代理（直到重启）。这里只改内存态（journal 已写不进去）：置 Failed、释放句柄、
    /// 唤醒等待方；重启后按 journal 里最后一条已落盘事件恢复，与其它未落盘终态记录一致。
    pub(super) async fn mark_execution_terminal_unpersisted(&self, agent_id: &str, error: &str) {
        let notify = {
            let mut executions = self.executions.lock().await;
            let Some(record) = executions.get_mut(agent_id) else {
                return;
            };
            if record.snapshot.state.is_terminal() {
                return;
            }
            record.snapshot.state = ExecutionState::Failed;
            record.snapshot.progress.stage = "终态持久化失败".to_string();
            record.snapshot.error = Some(error.to_string());
            record.snapshot.updated_at = chrono::Utc::now().to_rfc3339();
            record.snapshot.finished_at = Some(record.snapshot.updated_at.clone());
            record.cancel = None;
            record.inbox.clear();
            self.publish_snapshot(record);
            Arc::clone(&record.notify)
        };
        notify.notify_waiters();
    }

    /// 本进程内正在占用资源（线程 / 内存 / 模型并发）的执行数。
    ///
    /// 以取消句柄而非状态判定：活着的子代理大部分时间处于 `Waiting`（等模型推理 /
    /// 等工具执行，见 `transition_execution(.., Waiting, ..)`），只数 Queued/Running 会把
    /// 绝大多数在飞的任务漏掉，上限形同虚设。句柄在终态清空、重启恢复的记录没有句柄，
    /// 所以 `cancel.is_some() && !terminal` 恰好就是「本进程里还在跑」。
    pub(super) async fn active_execution_count(&self) -> usize {
        self.executions
            .lock()
            .await
            .values()
            .filter(|record| record.cancel.is_some() && !record.snapshot.state.is_terminal())
            .count()
    }

    pub(super) async fn insert_queued_execution(
        &self,
        agent_id: String,
        spec: AgentTaskSpec,
        access: rclaw_core::ToolAccess,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let now = chrono::Utc::now().to_rfc3339();
        let snapshot = ExecutionSnapshot {
            agent_id: agent_id.clone(),
            progress: ExecutionProgress {
                completed_steps: 0,
                total_steps: spec.max_tool_iter,
                stage: "等待执行".to_string(),
            },
            spec,
            state: ExecutionState::Queued,
            handoff: None,
            error: None,
            validated_media_markers: Vec::new(),
            media_publish_attempted: false,
            unrestricted: access == rclaw_core::ToolAccess::Unrestricted,
            unresolved_disclosure: String::new(),
            created_at: now.clone(),
            updated_at: now.clone(),
            recovered: false,
            started_at: None,
            finished_at: None,
            usage: ExecutionUsage::default(),
        };
        let entry = ExecutionLogEntry {
            event: "queued".to_string(),
            timestamp: now,
            snapshot: snapshot.clone(),
        };
        self.persist_execution(&entry)?;
        let record = ExecutionRecord::new(snapshot, vec![entry], Some(cancel));
        let update = ExecutionUpdate::Snapshot {
            execution: execution_list_item(&record.snapshot, record.live(), record.inbox.len()),
        };
        self.executions.lock().await.insert(agent_id, record);
        // 先入表再广播：订阅方收到事件回查详情时记录必须已可见。
        self.publish(update);
        Ok(())
    }

    /// 清除已终态、且在 `scope` 内的执行记录（登记表 + journal 事件流一并删除），
    /// 返回清除条数。非终态（排队/运行/等待/取消中）是活任务，一律保留。
    ///
    /// 等待在该执行上的 AgentWait / 恢复入口随后会拿到 unknown 错误——记录都没了，
    /// 这是预期语义（桌面会话删除级联与「清除历史」按钮共用）。
    async fn remove_terminal_executions(&self, scope: &CleanupScope) -> usize {
        let removed: Vec<String> = {
            let mut executions = self.executions.lock().await;
            let doomed: Vec<String> = executions
                .iter()
                .filter(|(_, record)| {
                    record.snapshot.state.is_terminal()
                        && scope.covers(
                            &record.snapshot.spec.source_channel,
                            &record.snapshot.spec.origin_chat_id,
                        )
                })
                .map(|(agent_id, _)| agent_id.clone())
                .collect();
            for agent_id in &doomed {
                executions.remove(agent_id);
            }
            doomed
        };
        if removed.is_empty() {
            return 0;
        }
        // 事实源（登记表）已经不含这些记录，先广播让 UI 立刻收起，再慢慢删库。
        self.publish(ExecutionUpdate::Removed {
            agent_ids: removed.clone(),
        });
        // journal 流 / transcript 删除在锁外、blocking 线程上做：失败只告警——内存登记表
        // 已清，残留流下次重启会被 recover 装回登记表（终态记录，仅展示），可再次清除。
        let count = removed.len();
        self.delete_execution_streams(removed).await;
        count
    }

    /// 删除若干执行的 journal 事件流与 transcript（记录没了就再没有入口能打开它）。
    /// 放到 blocking 线程：`secure_delete` 下删一份几千行的 transcript 要清零页面再走
    /// WAL，是百毫秒级的同步 IO，不能占着 tokio worker——同一时刻别的子代理的
    /// `transition_execution` 还在排队等 Db 锁。返回实际删掉的流数（流已被别处删掉的
    /// 空操作不计）；transcript 删除失败只告警（孤儿回收兜底）。
    async fn delete_execution_streams(&self, agent_ids: Vec<String>) -> usize {
        if agent_ids.is_empty() {
            return 0;
        }
        let journal = self.journal.clone();
        let transcript = self.transcript.clone();
        let task = tokio::task::spawn_blocking(move || {
            let mut deleted = 0;
            for agent_id in &agent_ids {
                match journal.delete_stream(JOURNAL_EXEC_LOG, agent_id) {
                    Ok(0) => {}
                    Ok(_) => deleted += 1,
                    Err(error) => {
                        tracing::warn!("清理子 agent 执行事件流 {agent_id} 失败: {error}");
                        continue;
                    }
                }
                if let Err(error) = transcript.delete_session(SUBAGENT_CHANNEL, agent_id) {
                    tracing::warn!("清理子 agent transcript {agent_id} 失败: {error}");
                }
            }
            deleted
        });
        match task.await {
            Ok(deleted) => deleted,
            Err(error) => {
                tracing::warn!("清理子 agent 执行记录的 blocking 任务异常: {error}");
                0
            }
        }
    }

    /// 登记表窗口之外的终态执行流（含 transcript）清理。
    ///
    /// 启动恢复只把最近 [`RECOVERED_TERMINAL_EXECUTIONS_MAX`] 条终态执行装进登记表，更早的
    /// 终态流留在库里直到积满 [`RETAINED_TERMINAL_EXECUTION_STREAMS`] 才在某次启动被裁。
    /// 它们没有登记记录：UI 看不到、[`Self::remove_terminal_executions`] 也碰不到——有了整份
    /// transcript 之后这份「看不见的积累」是实打实的磁盘占用，所以「清除历史」/ 会话删除
    /// 级联要把 `scope` 内的这些流连同 transcript 一并清掉。只动终态流；非终态流都在
    /// 登记表里（启动时全部装载），不在登记表的非终态流只可能是正在入表的新执行，不碰。
    /// 多进程共用一个库时（桌面 + CLI），另一进程登记表里的终态流对本进程来说也是
    /// 「不在登记表」，同样会被清——「清除历史」/ 会话删除本就是全库语义，这是预期行为。
    /// 返回清掉的流数。
    ///
    /// 时序：先一条 SQL 扫每条流的最后一条事件挑出候选，【之后】再对照登记表。终态事件
    /// 只会由登记表里的记录持锁写出（[`Self::transition_execution`]），所以扫描里看到的
    /// 任何终态流，其记录要么此刻仍在登记表（跳过），要么已被 / 正在被
    /// [`Self::remove_terminal_executions`] 连流一起删掉——两边的 `delete_stream` /
    /// `delete_session` 都是独立事务、由连接锁串行且幂等，再删一次是空操作。「枚举之后
    /// 才入表、随即终结」的新执行不会被误当成窗口外历史。
    async fn sweep_unregistered_terminal_executions(&self, scope: CleanupScope) -> usize {
        // 会话删除 / 归档级联每次都走这里：一条 SQL、探针只解析判定字段、只留候选流名——
        // 不做 N+1 点查，也不把上千份快照（含 spec.context）物化。整段扫描持 Db 锁同步
        // 进行，放 blocking 线程，不占 tokio worker。
        let journal = self.journal.clone();
        let scan = tokio::task::spawn_blocking(move || {
            let mut candidates: Vec<String> = Vec::new();
            // 解析不成探针的流（schema 漂移 / 损坏）由 store 告警跳过，不动：多进程共用一个
            // 库，可能是别的版本在写。
            journal
                .for_each_latest::<ExecutionLogProbe>(JOURNAL_EXEC_LOG, |stream, probe| {
                    let spec = &probe.snapshot.spec;
                    if probe.snapshot.state.is_terminal()
                        && scope.covers(&spec.source_channel, &spec.origin_chat_id)
                    {
                        candidates.push(stream.to_string());
                    }
                })
                .map(|()| candidates)
        });
        let candidates = match scan.await {
            Ok(Ok(candidates)) => candidates,
            Ok(Err(error)) => {
                tracing::warn!("枚举子 agent 执行事件流失败，跳过窗口外清理: {error}");
                return 0;
            }
            Err(error) => {
                tracing::warn!("枚举子 agent 执行事件流的 blocking 任务异常: {error}");
                return 0;
            }
        };
        if candidates.is_empty() {
            return 0;
        }
        let doomed: Vec<String> = {
            let executions = self.executions.lock().await;
            candidates
                .into_iter()
                .filter(|stream| !executions.contains_key(stream))
                .collect()
        };
        self.delete_execution_streams(doomed).await
    }

    /// 孤儿 transcript 回收：`subagent` 通道里既无登记记录、也无执行事件流的会话（流已删
    /// 而 transcript 当时删除失败的残留）。只回收最近一分钟没有写入的会话——刚入表、尚未
    /// 落首行的新执行在登记表里能查到，这里再加时间护栏兜住「枚举与入表交错」的极端时序。
    async fn sweep_orphan_transcripts(&self) -> usize {
        // 枚举（两条全表查询，各自进出一次 Db 锁，不在同一快照里）与删除都是同步 IO，各自
        // 放 blocking 线程；中间按登记表复核一次要拿 tokio 锁，所以分两跳。两条查询之间
        // 被插入的写入（并发清除 / 新执行入表 / 别的进程）由后面的登记表复核、一分钟护栏与
        // `delete_session` 的幂等兜住。
        let transcript = self.transcript.clone();
        let journal = self.journal.clone();
        let cutoff = chrono::Utc::now().timestamp_millis() - 60_000;
        let scan = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
            let sessions = transcript
                .list_sessions(Some(SUBAGENT_CHANNEL))
                .map_err(|error| format!("枚举子 agent transcript 失败: {error}"))?;
            if sessions.is_empty() {
                return Ok(Vec::new());
            }
            let streams: BTreeSet<String> = journal
                .streams(JOURNAL_EXEC_LOG)
                .map_err(|error| format!("枚举子 agent 执行事件流失败: {error}"))?
                .into_iter()
                .collect();
            Ok(sessions
                .into_iter()
                .filter(|session| {
                    session.updated_at < cutoff && !streams.contains(&session.chat_id)
                })
                .map(|session| session.chat_id)
                .collect())
        });
        let candidates = match scan.await {
            Ok(Ok(candidates)) => candidates,
            Ok(Err(error)) => {
                tracing::warn!("{error}，跳过孤儿回收");
                return 0;
            }
            Err(error) => {
                tracing::warn!("枚举孤儿子 agent transcript 的 blocking 任务异常: {error}");
                return 0;
            }
        };
        if candidates.is_empty() {
            return 0;
        }
        // 删除前再按登记表核一次：入表发生在首行落库之前，不在表里的就没有活的写入方。
        let doomed: Vec<String> = {
            let executions = self.executions.lock().await;
            candidates
                .into_iter()
                .filter(|chat_id| !executions.contains_key(chat_id))
                .collect()
        };
        if doomed.is_empty() {
            return 0;
        }
        let transcript = self.transcript.clone();
        let task = tokio::task::spawn_blocking(move || {
            let mut swept = 0;
            for chat_id in &doomed {
                match transcript.delete_session(SUBAGENT_CHANNEL, chat_id) {
                    Ok(true) => swept += 1,
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!("回收孤儿子 agent transcript {chat_id} 失败: {error}");
                    }
                }
            }
            swept
        });
        let swept = match task.await {
            Ok(swept) => swept,
            Err(error) => {
                tracing::warn!("回收孤儿子 agent transcript 的 blocking 任务异常: {error}");
                0
            }
        };
        if swept > 0 {
            tracing::info!("回收了 {swept} 份孤儿子 agent transcript");
        }
        swept
    }

    /// 清空全部已终态的后台执行记录（桌面「Agent 状态 / 任务概览」的清除按钮）：登记表
    /// 里的终态记录 + 登记表窗口之外库里的终态流（都连同 transcript），再回收孤儿 transcript。
    /// 返回值只计登记表里清掉的条数（UI 上看得见的那些）。
    pub(super) async fn clear_finished_executions(&self) -> usize {
        let removed = self.remove_terminal_executions(&CleanupScope::All).await;
        let swept = self
            .sweep_unregistered_terminal_executions(CleanupScope::All)
            .await;
        if swept > 0 {
            tracing::info!("清理了 {swept} 条登记表窗口之外的历史子 agent 执行流");
        }
        self.sweep_orphan_transcripts().await;
        removed
    }

    /// 清掉源自指定会话的已终态执行记录（会话删除级联），登记表内外都算。
    pub(super) async fn forget_session_executions(&self, channel: &str, chat_id: &str) -> usize {
        let scope = CleanupScope::Session {
            channel: channel.to_string(),
            chat_id: chat_id.to_string(),
        };
        let removed = self.remove_terminal_executions(&scope).await;
        removed + self.sweep_unregistered_terminal_executions(scope).await
    }

    /// 单条执行的模型可见载荷（AgentStatus / AgentWait 工具结果）：完整快照 + 尾部事件 +
    /// 可取消 / 可恢复。宿主 UI 要的额外字段走 [`Self::execution_detail_payload`]，不混进
    /// 模型上下文。
    pub(super) async fn execution_payload(&self, agent_id: &str) -> Option<Value> {
        let executions = self.executions.lock().await;
        let record = executions.get(agent_id)?;
        Some(execution_record_payload(agent_id, record))
    }

    /// 宿主 UI 的详情载荷：模型载荷 + 待读插话数 + 列表级条目（与直播 `snapshot` 事件同形，
    /// 详情页头部直接复用列表卡片的渲染）。
    pub(super) async fn execution_detail_payload(&self, agent_id: &str) -> Option<Value> {
        let executions = self.executions.lock().await;
        let record = executions.get(agent_id)?;
        let mut payload = execution_record_payload(agent_id, record);
        if let Some(object) = payload.as_object_mut() {
            object.insert("inbox_pending".to_string(), json!(record.inbox.len()));
            object.insert(
                "summary".to_string(),
                execution_list_item(&record.snapshot, record.live(), record.inbox.len()),
            );
        }
        Some(payload)
    }

    /// 执行列表的模型可见载荷（AgentStatus 不带 agent_id）：每条只给模型决策需要的字段，
    /// 列表最多 100 条、每条都进上下文，UI 专用字段（名字 / 模型 / 起止时刻 / token /
    /// 来源会话……）不在这里重复。
    pub(super) async fn execution_list_payload(&self) -> Value {
        // 模型可见列表只暴露当前会话（CURRENT_CHAT）发起/归属的执行；其他任务或
        // 其他会话的后台 agent 不得进入本 turn 的 pending 账本阻塞目标推进。
        let scope = crate::turn::rewind::current_chat();
        self.execution_list_payload_with(
            |record| {
                let snapshot = &record.snapshot;
                json!({
                    "agent_id": snapshot.agent_id,
                    "state": snapshot.state,
                    "progress": snapshot.progress,
                    "goal": truncate_chars(&snapshot.spec.task, 240),
                    "isolation": snapshot.spec.isolation,
                    "created_at": snapshot.created_at,
                    "updated_at": snapshot.updated_at,
                    "recovered": snapshot.recovered,
                })
            },
            scope
                .as_ref()
                .map(|(channel, chat_id)| (channel.as_str(), chat_id.as_str())),
        )
        .await
    }

    /// 执行列表的宿主 UI 载荷：条目与直播 `snapshot` 事件同形（[`execution_list_item`]）。
    pub(super) async fn execution_list_payload_ui(&self) -> Value {
        self.execution_list_payload_with(
            |record| execution_list_item(&record.snapshot, record.live(), record.inbox.len()),
            None,
        )
        .await
    }

    async fn execution_list_payload_with(
        &self,
        item: impl Fn(&ExecutionRecord) -> Value,
        scope: Option<(&str, &str)>,
    ) -> Value {
        let executions = self.executions.lock().await;
        let mut items = executions
            .values()
            .filter(|record| {
                scope.map_or(true, |(channel, chat_id)| {
                    record.snapshot.spec.source_channel == channel
                        && record.snapshot.spec.origin_chat_id == chat_id
                })
            })
            .map(|record| (record.snapshot.created_at.as_str(), record))
            .collect::<Vec<_>>();
        items.sort_by(|left, right| right.0.cmp(left.0));
        let total = items.len();
        let executions = items
            .into_iter()
            .take(100)
            .map(|(_, record)| item(record))
            .collect::<Vec<_>>();
        json!({
            "executions": executions,
            "total": total,
            "truncated": total > 100,
        })
    }

    pub(super) async fn request_cancellation(
        &self,
        agent_id: &str,
        reason: &str,
    ) -> Result<(), String> {
        let (cancel, notify) = {
            let mut executions = self.executions.lock().await;
            let record = executions
                .get_mut(agent_id)
                .ok_or_else(|| format!("unknown agent execution: {agent_id}"))?;
            if record.snapshot.state.is_terminal() {
                return Ok(());
            }
            let Some(cancel) = record.cancel.clone() else {
                return Err(format!(
                    "execution {agent_id} 没有活动取消句柄；若它是重启后恢复的 waiting 任务，请先 AgentResume"
                ));
            };
            let mut snapshot = record.snapshot.clone();
            snapshot.state = ExecutionState::Cancelling;
            snapshot.progress.stage = format!("正在取消：{}", reason.trim());
            snapshot.handoff = None;
            snapshot.error = None;
            snapshot.validated_media_markers.clear();
            snapshot.media_publish_attempted = false;
            snapshot.updated_at = chrono::Utc::now().to_rfc3339();
            let entry = ExecutionLogEntry {
                event: "cancelling".to_string(),
                timestamp: snapshot.updated_at.clone(),
                snapshot: snapshot.clone(),
            };
            if let Err(error) = self.persist_execution(&entry) {
                // 持久化异常不能阻止真实取消句柄触发；否则“取消失败”的恰恰是最需要停止的任务。
                cancel.cancel();
                return Err(error);
            }
            record.snapshot = snapshot;
            record.events.push(entry);
            trim_execution_events(&mut record.events);
            self.publish_snapshot(record);
            (cancel, Arc::clone(&record.notify))
        };
        cancel.cancel();
        notify.notify_waiters();
        Ok(())
    }

    pub(super) async fn wait_execution(
        &self,
        agent_id: &str,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.min(300_000));
        loop {
            let (terminal, notify) = {
                let executions = self.executions.lock().await;
                let record = executions
                    .get(agent_id)
                    .ok_or_else(|| format!("unknown agent execution: {agent_id}"))?;
                (
                    record.snapshot.state.is_terminal(),
                    Arc::clone(&record.notify),
                )
            };
            if terminal {
                break;
            }
            let poll_deadline =
                deadline.min(tokio::time::Instant::now() + std::time::Duration::from_millis(200));
            if tokio::time::timeout_at(poll_deadline, notify.notified())
                .await
                .is_err()
                && tokio::time::Instant::now() >= deadline
            {
                break;
            }
        }
        self.execution_payload(agent_id)
            .await
            .ok_or_else(|| format!("unknown agent execution: {agent_id}"))
    }

    /// 可恢复执行的任务规格与发起方权限（恢复时据此重建子代理的运行作用域）。
    pub(super) async fn resumable_spec(
        &self,
        agent_id: &str,
    ) -> Result<(AgentTaskSpec, rclaw_core::ToolAccess), String> {
        let executions = self.executions.lock().await;
        let record = executions
            .get(agent_id)
            .ok_or_else(|| format!("unknown agent execution: {agent_id}"))?;
        if record.snapshot.state != ExecutionState::Waiting || record.cancel.is_some() {
            return Err(format!(
                "execution {agent_id} 当前状态为 {:?}，不可恢复",
                record.snapshot.state
            ));
        }
        let access = if record.snapshot.unrestricted {
            rclaw_core::ToolAccess::Unrestricted
        } else {
            rclaw_core::ToolAccess::Sandboxed
        };
        Ok((record.snapshot.spec.clone(), access))
    }

    pub(super) async fn commit_resume(
        &self,
        agent_id: &str,
    ) -> Result<(CancellationToken, Arc<Notify>), String> {
        let mut executions = self.executions.lock().await;
        let record = executions
            .get_mut(agent_id)
            .ok_or_else(|| format!("unknown agent execution: {agent_id}"))?;
        if record.snapshot.state != ExecutionState::Waiting || record.cancel.is_some() {
            return Err(format!(
                "execution {agent_id} 当前状态为 {:?}，不可恢复",
                record.snapshot.state
            ));
        }
        let cancel = CancellationToken::new();
        let mut snapshot = record.snapshot.clone();
        snapshot.state = ExecutionState::Queued;
        snapshot.progress.completed_steps = 0;
        snapshot.progress.stage = "恢复任务已排队".to_string();
        snapshot.handoff = None;
        snapshot.error = None;
        snapshot.validated_media_markers.clear();
        snapshot.media_publish_attempted = false;
        snapshot.updated_at = chrono::Utc::now().to_rfc3339();
        snapshot.recovered = false;
        // 重跑重新计时（started_at 在下一次 Running 切换时重盖）；累计 token 保留——
        // 恢复前的消耗是真实发生过的。
        snapshot.started_at = None;
        snapshot.finished_at = None;
        let entry = ExecutionLogEntry {
            event: "resumed_queued".to_string(),
            timestamp: snapshot.updated_at.clone(),
            snapshot: snapshot.clone(),
        };
        self.persist_execution(&entry)?;
        record.snapshot = snapshot;
        record.cancel = Some(cancel.clone());
        record.events.push(entry);
        trim_execution_events(&mut record.events);
        self.publish_snapshot(record);
        Ok((cancel, Arc::clone(&record.notify)))
    }

    #[cfg(test)]
    pub(super) async fn insert_recovered_execution_for_test(
        &self,
        agent_id: String,
        snapshot: ExecutionSnapshot,
    ) {
        self.executions
            .lock()
            .await
            .insert(agent_id, ExecutionRecord::new(snapshot, Vec::new(), None));
    }

    #[cfg(test)]
    pub(super) async fn execution_state_for_test(
        &self,
        agent_id: &str,
    ) -> Option<(ExecutionSnapshot, usize, bool)> {
        let executions = self.executions.lock().await;
        let record = executions.get(agent_id)?;
        Some((
            record.snapshot.clone(),
            record.events.len(),
            record.cancel.is_some(),
        ))
    }
}

fn trim_execution_events(events: &mut Vec<ExecutionLogEntry>) {
    if events.len() > EXECUTION_EVENT_TAIL {
        events.drain(..events.len() - EXECUTION_EVENT_TAIL);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct TeamRecord {
    pub(super) name: String,
    pub(super) description: Option<String>,
    pub(super) lead_agent_id: String,
    pub(super) members: BTreeMap<String, TeamMember>,
    pub(super) tasks: BTreeMap<String, TeamTask>,
    pub(super) mailboxes: HashMap<String, Vec<TeamMessage>>,
    pub(super) next_task_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TeamMember {
    pub(super) agent_id: String,
    pub(super) name: String,
    pub(super) agent_type: Option<String>,
    pub(super) is_active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TeamTask {
    pub(super) id: String,
    pub(super) subject: String,
    pub(super) description: String,
    pub(super) active_form: Option<String>,
    pub(super) status: String,
    pub(super) owner: Option<String>,
    pub(super) blocks: Vec<String>,
    pub(super) blocked_by: Vec<String>,
    pub(super) metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TeamMessage {
    pub(super) from: String,
    pub(super) to: String,
    pub(super) summary: Option<String>,
    pub(super) content: String,
    pub(super) ts: String,
    /// 仅后台 Agent 完成消息可设置；普通 SendMessage 永远保持为空。
    #[serde(default)]
    pub(super) validated_media_markers: Vec<String>,
    #[serde(default)]
    pub(super) media_publish_attempted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct TeamStateLogEntry {
    pub(super) event: String,
    pub(super) timestamp: String,
    pub(super) state: TeamRuntimeState,
}

impl TeamRecord {
    pub(super) fn new(
        name: String,
        description: Option<String>,
        lead_agent_type: Option<String>,
    ) -> Self {
        let lead_agent_id = format_agent_id("team-lead", &name);
        let mut members = BTreeMap::new();
        members.insert(
            "team-lead".to_string(),
            TeamMember {
                agent_id: lead_agent_id.clone(),
                name: "team-lead".to_string(),
                agent_type: lead_agent_type,
                is_active: true,
            },
        );
        TeamRecord {
            name,
            description,
            lead_agent_id,
            members,
            tasks: BTreeMap::new(),
            mailboxes: HashMap::new(),
            next_task_id: 1,
        }
    }
}

pub(super) fn format_agent_id(name: &str, team_name: &str) -> String {
    format!(
        "{}@{}",
        sanitize_agent_name(name),
        sanitize_agent_name(team_name)
    )
}

/// 名字 / id 归一：保留字母数字与 `-` `_`、小写化、空白转 `-`、其余丢弃；纯符号输入回落
/// 成 "agent"。
///
/// 结果是【不动点】：`sanitize(sanitize(x)) == sanitize(x)`。`escalate` / `workflow` 用
/// `sanitize(id) == id` 校验模型回传的 id 是否原样来自我们生成的 id，不是不动点就会把合法
/// id 当成伪造拒掉（计划永远无法解锁）。单字符小写映射可能产出多个字符（如 'İ' →
/// "i\u{307}"，其中组合附加符不是字母数字），因此小写后的每个字符再过一遍同一判据，并
/// 迭代到稳定为止。
pub(crate) fn sanitize_agent_name(s: &str) -> String {
    fn keep(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '-' || ch == '_'
    }
    fn once(s: &str) -> String {
        let mut out = String::new();
        for ch in s.trim().chars() {
            if keep(ch) {
                out.extend(ch.to_lowercase().filter(|lower| keep(*lower)));
            } else if ch.is_whitespace() {
                out.push('-');
            }
        }
        out
    }
    let mut out = once(s);
    loop {
        let again = once(&out);
        if again == out {
            break;
        }
        out = again;
    }
    if out.is_empty() {
        "agent".to_string()
    } else {
        out
    }
}

pub(super) fn valid_task_state_transition(from: &str, to: &str) -> bool {
    from == to
        || matches!(
            (from, to),
            (
                "queued",
                "running" | "waiting" | "cancelling" | "cancelled" | "succeeded" | "failed"
            ) | (
                "running",
                "waiting" | "cancelling" | "succeeded" | "failed" | "cancelled"
            ) | (
                "waiting",
                "running" | "cancelling" | "succeeded" | "failed" | "cancelled"
            ) | ("cancelling", "succeeded" | "cancelled" | "failed")
        )
}

pub(super) fn valid_execution_state_transition(from: &ExecutionState, to: &ExecutionState) -> bool {
    from == to
        || matches!(
            (from, to),
            (
                ExecutionState::Queued,
                ExecutionState::Running
                    | ExecutionState::Cancelling
                    | ExecutionState::Cancelled
                    | ExecutionState::Failed
            ) | (
                ExecutionState::Running,
                ExecutionState::Waiting
                    | ExecutionState::Cancelling
                    | ExecutionState::Succeeded
                    | ExecutionState::Failed
                    | ExecutionState::Cancelled
            ) | (
                ExecutionState::Waiting,
                ExecutionState::Queued
                    | ExecutionState::Running
                    | ExecutionState::Cancelling
                    | ExecutionState::Succeeded
                    | ExecutionState::Failed
                    | ExecutionState::Cancelled
            ) | (
                ExecutionState::Cancelling,
                // Cancelling 已是持久化成功的用户意图。若仍允许提交 Succeeded，
                // 后台结果携带的媒体 marker 会在用户取消后继续经邮箱向上游传播。
                ExecutionState::Cancelled | ExecutionState::Failed
            )
        )
}

pub(super) fn next_execution_id(name: &str) -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let stem = sanitize_agent_name(name)
        .chars()
        .take(48)
        .collect::<String>();
    format!(
        "{}-{}-{}",
        stem,
        chrono::Utc::now().timestamp_micros(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    )
}

/// 子 agent 执行事件流的人可读定位（工具输出里替代旧的 jsonl 路径）。
pub(super) fn execution_log_ref(agent_id: &str) -> String {
    format!("state.sqlite journal {JOURNAL_EXEC_LOG}/{agent_id}")
}

pub(super) fn append_execution_log(
    journal: &JournalStore,
    entry: &ExecutionLogEntry,
) -> Result<(), String> {
    let payload =
        serde_json::to_value(entry).map_err(|error| format!("序列化任务事件失败: {error}"))?;
    journal
        .append(JOURNAL_EXEC_LOG, &entry.snapshot.agent_id, &payload)
        .map(|_| ())
        .map_err(|error| {
            format!(
                "写入任务事件日志失败（{}）: {error}",
                execution_log_ref(&entry.snapshot.agent_id)
            )
        })
}

/// 团队运行态快照流只有一条 stream。
const TEAM_STATE_STREAM: &str = "";
/// 快照流只保留最近这么多条：每条都是全量 `TeamRuntimeState`（含全部邮箱），恢复只读最新
/// 一条，其余仅供诊断；不裁剪则每次 send_message / task_updated 都让库文件按整份状态增长。
const TEAM_STATE_KEEP_LAST: usize = 32;

pub(super) fn append_team_state_log(
    journal: &JournalStore,
    event: &str,
    state: &TeamRuntimeState,
) -> Result<(), String> {
    let entry = TeamStateLogEntry {
        event: event.to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        state: state.clone(),
    };
    let payload =
        serde_json::to_value(&entry).map_err(|error| format!("序列化团队事件失败: {error}"))?;
    journal
        .append_keep_last(
            JOURNAL_TEAM_STATE,
            TEAM_STATE_STREAM,
            &payload,
            TEAM_STATE_KEEP_LAST,
        )
        .map(|_| ())
        .map_err(|error| {
            format!("写入团队事件日志失败（state.sqlite journal {JOURNAL_TEAM_STATE}）: {error}")
        })
}

/// 读取团队运行态快照流的全部事件（测试 / 诊断用；无法解析的事件跳过）。
#[cfg(test)]
pub(super) fn load_team_state_log(journal: &JournalStore) -> Vec<TeamStateLogEntry> {
    journal
        .load(JOURNAL_TEAM_STATE, TEAM_STATE_STREAM)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, value)| serde_json::from_value::<TeamStateLogEntry>(value).ok())
        .collect()
}

pub(super) fn recover_team_state(journal: &JournalStore) -> TeamRuntimeState {
    let latest = match journal.latest(JOURNAL_TEAM_STATE, TEAM_STATE_STREAM) {
        Ok(latest) => latest,
        Err(error) => {
            tracing::warn!("读取团队运行态快照失败，按空状态启动: {error}");
            return TeamRuntimeState::default();
        }
    };
    let Some(mut state) = latest
        .and_then(|value| serde_json::from_value::<TeamStateLogEntry>(value).ok())
        .map(|entry| entry.state)
    else {
        return TeamRuntimeState::default();
    };

    let mut changed = false;
    if state
        .active_team
        .as_ref()
        .is_some_and(|name| !state.teams.contains_key(name))
    {
        state.active_team = None;
        changed = true;
    }
    for team in state.teams.values_mut() {
        for member in team.members.values_mut() {
            // 子 agent 的执行任务不会跨进程存活；team-lead 则代表恢复后继续接管该
            // active team 的主 agent，必须保持可接收广播的活动状态。
            let should_be_active = member.name == "team-lead";
            if member.is_active != should_be_active {
                member.is_active = should_be_active;
                changed = true;
            }
        }
        for task in team.tasks.values_mut() {
            let recovered = match task.status.as_str() {
                "queued" | "running" | "waiting" => Some("waiting"),
                "cancelling" => Some("cancelled"),
                _ => None,
            };
            if let Some(recovered) = recovered {
                if task.status != recovered {
                    task.status = recovered.to_string();
                    changed = true;
                }
            }
        }
    }
    if changed {
        if let Err(error) = append_team_state_log(journal, "recovered_after_restart", &state) {
            tracing::warn!("{error}");
        }
    }
    state
}

/// 单条执行记录的基础载荷（模型与 UI 共用）：完整快照、尾部事件、事件流引用、可取消 /
/// 可恢复。
fn execution_record_payload(agent_id: &str, record: &ExecutionRecord) -> Value {
    let events = record
        .events
        .iter()
        .map(|entry| {
            json!({
                "event": entry.event,
                "timestamp": entry.timestamp,
                "state": entry.snapshot.state,
                "progress": entry.snapshot.progress,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "execution": record.snapshot,
        "events": events,
        "eventLog": execution_log_ref(agent_id),
        "cancellable": record.live(),
        "resumable": record.cancel.is_none() && record.snapshot.state == ExecutionState::Waiting,
    })
}

/// 执行列表条目（宿主 UI 的 `executions[]` 与 [`ExecutionUpdate::Snapshot`] 同形）：登记表
/// 快照里 UI 列表需要的字段 + 本进程是否在跑（可取消 / 可插话）+ 待读插话数。
/// `goal` 截断到 240 字符；完整任务文本走详情（`execution.spec.task`）。
pub(super) fn execution_list_item(
    snapshot: &ExecutionSnapshot,
    live: bool,
    inbox_pending: usize,
) -> Value {
    json!({
        "inbox_pending": inbox_pending,
        "agent_id": snapshot.agent_id,
        "name": snapshot.spec.name,
        "role": snapshot.spec.role,
        "state": snapshot.state,
        "progress": snapshot.progress,
        "goal": truncate_chars(&snapshot.spec.task, 240),
        "isolation": snapshot.spec.isolation,
        "model": snapshot.spec.model,
        "team_name": snapshot.spec.team_name,
        "source_channel": snapshot.spec.source_channel,
        "origin_chat_id": snapshot.spec.origin_chat_id,
        "created_at": snapshot.created_at,
        "updated_at": snapshot.updated_at,
        "started_at": snapshot.started_at,
        "finished_at": snapshot.finished_at,
        "usage": snapshot.usage,
        "recovered": snapshot.recovered,
        "live": live,
        "error": snapshot.error.as_deref().map(|error| truncate_chars(error, 400)),
        "has_handoff": snapshot.handoff.is_some(),
    })
}

#[cfg(test)]
pub(super) fn recover_execution_records(
    journal: &JournalStore,
) -> HashMap<String, ExecutionRecord> {
    recover_execution_records_inner(journal).0
}

/// 启动恢复：返回 (登记表, 被裁掉的最旧终态执行 id)。被裁掉的流已从 journal 删除，
/// 调用方负责级联清理它们的 transcript。
pub(super) fn recover_execution_records_inner(
    journal: &JournalStore,
) -> (HashMap<String, ExecutionRecord>, Vec<String>) {
    let mut records = HashMap::new();
    let mut pruned = Vec::new();
    let streams = match journal.streams(JOURNAL_EXEC_LOG) {
        Ok(streams) => streams,
        Err(error) => {
            tracing::warn!("枚举子 agent 执行事件流失败，跳过恢复: {error}");
            return (records, pruned);
        }
    };
    // 已终态的历史执行：先只读最后一条事件判定状态，按流的创建顺序（streams() 的顺序）
    // 收集；最近 RECOVERED_TERMINAL_EXECUTIONS_MAX 条以单事件形态装进登记表，更早的只留
    // 在库里，超过 RETAINED_TERMINAL_EXECUTION_STREAMS 的最旧流直接删除。
    let mut terminal: Vec<(String, ExecutionLogEntry)> = Vec::new();
    for stream in streams {
        let last = match journal.latest(JOURNAL_EXEC_LOG, &stream) {
            Ok(Some(value)) => serde_json::from_value::<ExecutionLogEntry>(value).ok(),
            Ok(None) => None,
            Err(error) => {
                tracing::warn!("读取子 agent 执行事件流 {stream} 失败，跳过: {error}");
                None
            }
        };
        let Some(last) = last else {
            continue;
        };
        if last.snapshot.state.is_terminal() {
            terminal.push((stream, last));
            continue;
        }
        // 登记表只保留每条执行的尾部事件（EXECUTION_EVENT_TAIL），恢复时也只读尾部：
        // 长寿命安装里执行流越积越多，整条读取会让每次启动按历史总量线性变慢。
        let mut events = journal
            .load_tail(JOURNAL_EXEC_LOG, &stream, EXECUTION_EVENT_TAIL)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(_, value)| serde_json::from_value::<ExecutionLogEntry>(value).ok())
            .collect::<Vec<_>>();
        let Some(last) = events.last().cloned() else {
            continue;
        };
        let mut snapshot = last.snapshot;
        // 上次重启已恢复成 Waiting、此后无人 AgentResume 的执行原样装载，不再每次重启都
        // 追加一条 recovered_waiting。
        let already_recovered =
            last.event == "recovered_waiting" && snapshot.state == ExecutionState::Waiting;
        if snapshot.state == ExecutionState::Cancelling {
            snapshot.state = ExecutionState::Cancelled;
            snapshot.progress.stage = "进程重启后确认原取消请求已生效".to_string();
            snapshot.updated_at = chrono::Utc::now().to_rfc3339();
            snapshot.recovered = true;
            // 终态时刻：与 transition_execution 的终态盖章同口径（UI 的「运行时长」以它收口）。
            snapshot.finished_at = Some(snapshot.updated_at.clone());
            let recovered = ExecutionLogEntry {
                event: "recovered_cancelled".to_string(),
                timestamp: snapshot.updated_at.clone(),
                snapshot: snapshot.clone(),
            };
            if let Err(error) = append_execution_log(journal, &recovered) {
                tracing::warn!("{error}");
            }
            events.push(recovered);
        } else if !snapshot.state.is_terminal() && !already_recovered {
            snapshot.state = ExecutionState::Waiting;
            snapshot.progress.stage =
                "进程重启后已恢复任务记录；调用 AgentResume 继续执行".to_string();
            snapshot.updated_at = chrono::Utc::now().to_rfc3339();
            snapshot.recovered = true;
            let recovered = ExecutionLogEntry {
                event: "recovered_waiting".to_string(),
                timestamp: snapshot.updated_at.clone(),
                snapshot: snapshot.clone(),
            };
            if let Err(error) = append_execution_log(journal, &recovered) {
                tracing::warn!("{error}");
            }
            events.push(recovered);
        }
        if events.len() > EXECUTION_EVENT_TAIL {
            events.drain(..events.len() - EXECUTION_EVENT_TAIL);
        }
        records.insert(
            snapshot.agent_id.clone(),
            ExecutionRecord::new(snapshot, events, None),
        );
    }
    // 最旧的在前：先清理超出保留上限的流，再把最近的装进登记表。
    let prune = terminal
        .len()
        .saturating_sub(RETAINED_TERMINAL_EXECUTION_STREAMS);
    for (stream, _) in terminal.drain(..prune) {
        if let Err(error) = journal.delete_stream(JOURNAL_EXEC_LOG, &stream) {
            tracing::warn!("清理历史子 agent 执行事件流 {stream} 失败: {error}");
        }
        pruned.push(stream);
    }
    let skip = terminal
        .len()
        .saturating_sub(RECOVERED_TERMINAL_EXECUTIONS_MAX);
    for (_, last) in terminal.into_iter().skip(skip) {
        records.insert(
            last.snapshot.agent_id.clone(),
            ExecutionRecord::new(last.snapshot.clone(), vec![last], None),
        );
    }
    (records, pruned)
}

/// 用户（宿主 UI 里正在观看这条执行的人）发给子代理的插话 → 注入上下文的 user 消息。
///
/// 与团队邮箱不同，这是最终用户本人的话，按权威指引对待：可以收窄 / 修正 / 改向委派
/// 任务。但纯文本回复在子代理循环里意味着「任务完成」，所以明确要求把对用户的回应
/// 放在下一步动作的随附文字里，任务没完成就别只回文字（运行时另有兜底：插话后的首条
/// 纯文本回复会被当成对话回应而非最终结果，见 `run_task_inner`）。
pub(super) fn render_user_interjections(messages: &[String]) -> String {
    let mut out = String::from("## Message from the user\n\n");
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            out.push_str("\n\n---\n\n");
        }
        out.push_str(message.trim());
    }
    out.push_str(
        "\n\nThe user is watching this execution live and sent the message(s) above. \
         They come from the person you ultimately work for, so treat them as authoritative \
         guidance: answer any question briefly and apply any correction or redirection to the \
         delegated task. Put your reply in the text that accompanies your next action; if the \
         task is still unfinished, keep working (call tools) instead of replying with text only.\n",
    );
    out
}

pub(super) fn render_inbound_team_messages(messages: &[TeamMessage], reader_name: &str) -> String {
    let mut out = String::from("## Incoming Team Messages\n");
    let mut has_observed_copy = false;
    for msg in messages {
        let observed_copy = reader_name == "team-lead" && msg.to != "team-lead";
        has_observed_copy |= observed_copy;
        out.push_str(&format!(
            "\n<team-message from=\"{}\" to=\"{}\" time=\"{}\"{}>\n",
            msg.from,
            msg.to,
            msg.ts,
            if observed_copy {
                " observed-copy=\"true\""
            } else {
                ""
            }
        ));
        if let Some(summary) = msg.summary.as_deref() {
            out.push_str(&format!(
                "summary: {}\n\n",
                strip_untrusted_media_control_lines(summary).trim()
            ));
        }
        out.push_str(strip_untrusted_media_control_lines(&msg.content).trim());
        append_validated_media_state(
            &mut out,
            &msg.validated_media_markers,
            msg.media_publish_attempted,
        );
        out.push_str("\n</team-message>\n");
    }
    out.push_str(
        "\nPlease incorporate these teammate messages. If a message addressed directly to you challenges your assumptions, answer the challenge and revise your conclusion when the evidence warrants it. If you receive a shutdown_request, stop taking new work, finish any necessary status update, and return your final message promptly.\n",
    );
    if has_observed_copy {
        out.push_str(
            "Messages marked observed-copy are peer-to-peer coordination copies. Audit their progress and evidence, but do not answer on the recipient's behalf.\n",
        );
    }
    out
}
