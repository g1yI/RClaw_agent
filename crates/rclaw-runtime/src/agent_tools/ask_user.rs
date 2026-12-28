//! ask_user：模型向**用户**发起结构化提问（对标 ZCode AskUserQuestion）。
//!
//! 设计：docs/ask-user-design.md v3。要点：
//! - **纯结构化澄清工具**，不构成授权——危险/不可逆操作的强制防护由既有权限门禁承担；
//! - 桌面 GUI 可交互会话专属（子代理被 [`is_subagent_blocked_tool`] 拒绝；`grp-` 内部会话、
//!   `system/heartbeat`、无交互宿主在 execute 时门控拒绝）；
//! - 等待期间问题经 `ask_events` 广播通道推给宿主（卡片渲染 / 安卓通知），应答经
//!   `ask_user_resolve` Tauri 命令回流；
//! - **settle 原子裁决**：应答 / 超时 / 取消三条路径在同一把注册锁内完成「摘 sender →
//!   tombstone → 事件发布」；工具 future 被取消丢弃时由守卫落 `Aborted`
//!   （/cancel 不留悬挂 waiter）；终态后重放按 tombstone 幂等返回；
//! - 超时返回 `{status:"timeout"}`（is_error=false）——模型声明假设后继续；本工具不承诺
//!   阻断任何后续动作；
//! - 凭据不支持（答案过既有 redact 管线；描述明令引导设置页）；
//! - 审计：每次提问向 journal 追加**元数据**记录（题面随工具链自然落库，此处不重复）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot};

use rclaw_tools::{Tool, ToolResult};

use super::AgentToolRuntime;

pub(crate) const ASK_USER_TOOL_NAME: &str = "ask_user";

const MAX_QUESTIONS: usize = 4;
const MAX_OPTIONS: usize = 4;
const MAX_HEADER_CHARS: usize = 12;
const MAX_QUESTION_CHARS: usize = 500;
const MAX_LABEL_CHARS: usize = 40;
const MAX_DESCRIPTION_CHARS: usize = 200;
const MAX_VALUE_CHARS: usize = 64;
const MAX_OTHER_CHARS: usize = 1000;
const MAX_ANSWERS_BYTES: usize = 16 * 1024;
/// 终态 tombstone 保留时长：覆盖「超时瞬间与迟到应答」的竞态窗口；过期后按 unknown。
const TOMBSTONE_TTL: Duration = Duration::from_secs(5 * 60);
/// 未获应答问题的持久取代记录 kv 前缀（codex R8 #34）：按会话持久保存未获应答的
/// 问题及其目标/决策作用域与显式取代关系，跨重启保留（取代此前 24 小时内存 TTL；
/// 持久待办账本不会随 TTL/重启消失，取代关系也不能消失）。
const ASK_UNANSWERED_KEY_PREFIX: &str = "ask-user-unanswered/";
/// 每会话保留的未获应答条目 / 取代关系上限（只需覆盖近期决策）。
const ASK_UNANSWERED_ENTRY_CAP: usize = 64;
const ASK_UNANSWERED_REPLACEMENT_CAP: usize = 128;

/// 提问登记时的目标快照（channel/chat 维度）：取代关系只在同一目标代次内成立
/// （codex R8 #34）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AskGoalScope {
    pub(crate) objective: String,
    pub(crate) created_at: i64,
    #[serde(deserialize_with = "deserialize_goal_generation")]
    pub(crate) generation: i64,
}

fn deserialize_goal_generation<'de, D: serde::Deserializer<'de>>(de: D) -> Result<i64, D::Error> {
    let generation = i64::deserialize(de)?;
    if generation < 0 {
        return Err(serde::de::Error::custom("问答目标代次不能为负"));
    }
    Ok(generation)
}

/// 一条已收口但未获应答（超时/取消/中止）的决策记录。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct UnansweredDecision {
    question_id: String,
    #[serde(default)]
    settled_at_ms: u64,
    /// 终态生命周期元数据（timed_out / cancelled / aborted）：取消恢复与持久状态
    /// 对账必须保留「这条决策是怎么收口的」，不能只留一个 question_id（codex R9 #42/#43）。
    #[serde(default)]
    terminal: String,
    #[serde(default)]
    record_id: Option<i64>,
    #[serde(default)]
    goal: Option<AskGoalScope>,
    /// 决策签名：问题 header + 正文 + 选项值/标签/描述 + 作答模式（codex R9 #41）。
    #[serde(default)]
    decision: String,
}

/// 显式取代关系：`superseded_id` 被同会话、同目标、同决策的 `replacement_id` 取代。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AskReplacement {
    superseded_id: String,
    replacement_id: String,
    #[serde(default)]
    record_id: Option<i64>,
    #[serde(default)]
    goal: Option<AskGoalScope>,
    #[serde(default)]
    decision: String,
    /// 后继问题的终态（codex R9 #42）：只有后继真正被回答（answered）时才允许
    /// 取代前驱；超时/取消/中止的替换不得把前一个未决审批从账本里抹掉。旧 R8
    /// 持久记录缺省为空串，按「未证实已作答」忽略（fail closed）。
    #[serde(default)]
    replacement_terminal: String,
    #[serde(default)]
    resolved_at_ms: u64,
}

/// 持久化的未决/取代状态（`ask-user-unanswered/<channel>/<chat_id>` 的 kv 值）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct DurableUnanswered {
    entries: Vec<UnansweredDecision>,
    replacements: Vec<AskReplacement>,
}

fn ask_unanswered_key(channel: &str, chat_id: &str) -> String {
    format!("{ASK_UNANSWERED_KEY_PREFIX}{channel}/{chat_id}")
}

/// 问题决策签名（codex R9 #41）：同一 header + 相同正文但选项/作答模式不同的两个
/// 提示不是同一决策，不得互相取代。签名把选项 value / label / description 与
/// allowFreeText / multiSelect 一并纳入，操作数保持大小写敏感（不做 lowercase）。
fn question_decision_signature(questions: &[AskQuestion]) -> String {
    let mut parts: Vec<String> = questions
        .iter()
        .map(|question| {
            let options: Vec<Value> = question
                .options
                .iter()
                .map(|option| {
                    json!({
                        "value": option.value.as_str(),
                        "label": option.label.as_str(),
                        "description": option.description.as_str(),
                    })
                })
                .collect();
            serde_json::to_string(&json!({
                "header": question.header.trim(),
                "question": question.question.trim(),
                "options": options,
                "allow_free_text": question.allow_free_text,
                "multi_select": question.multi_select,
            }))
            .unwrap_or_default()
        })
        .collect();
    parts.sort();
    parts.join("\u{1f}")
}

/// 当前会话目标快照（读不到/无目标 = None）。
fn current_ask_goal_scope(
    journal: &rclaw_store::JournalStore,
    channel: &str,
    chat_id: &str,
) -> Option<AskGoalScope> {
    // 同一个问题和它产生的待办必须归属同一代目标，包括明确无目标的普通轮次。
    if let Ok(bound) = ASK_TURN_GOAL.try_with(Clone::clone) {
        return bound;
    }
    let goal = journal.session_goal(channel, chat_id).ok()??;
    if goal.paused_at.is_some() {
        return None;
    }
    Some(AskGoalScope {
        objective: goal.objective,
        created_at: goal.created_at,
        generation: goal.generation,
    })
}

/// 严格读取持久未决状态（codex R10 #54）：读失败 / KV 畸形值返回 `Err`，绝不伪装成
/// 空状态。写入路径必须用它在同一条件事务内解码+合并，否则「读失败 → 空派生状态」
/// 会把旧未决决策与取代别名从持久状态里擦掉。
fn load_durable_unanswered_state_checked(
    journal: &rclaw_store::JournalStore,
    channel: &str,
    chat_id: &str,
) -> std::result::Result<DurableUnanswered, String> {
    let key = ask_unanswered_key(channel, chat_id);
    match journal.kv_get_strict(&key) {
        Ok(None) => Ok(DurableUnanswered::default()),
        Ok(Some(value)) => serde_json::from_value::<DurableUnanswered>(value)
            .map_err(|error| format!("未决状态畸形: {error}")),
        Err(error) => Err(format!("未决状态读取失败: {error}")),
    }
}

/// 只读路径的容错读取：读失败 / 畸形值告警后按空状态处理（这些调用方只做查询/
/// 取代匹配，从不把结果写回 KV）。写入路径走
/// [`sync_durable_unanswered_state`] 的事务内严格解码。
fn load_durable_unanswered_state(
    journal: &rclaw_store::JournalStore,
    channel: &str,
    chat_id: &str,
) -> DurableUnanswered {
    match load_durable_unanswered_state_checked(journal, channel, chat_id) {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!("ask_user 持久未决状态不可读，按空状态只读处理: {error}");
            DurableUnanswered::default()
        }
    }
}

fn matching_unanswered_ids(
    entries: &[UnansweredDecision],
    record_id: Option<i64>,
    goal: Option<&AskGoalScope>,
    decision: &str,
) -> Vec<String> {
    let mut ids: Vec<String> = entries
        .iter()
        .filter(|entry| {
            entry.record_id == record_id
                && entry.goal.as_ref() == goal
                && entry.decision == decision
        })
        .map(|entry| entry.question_id.clone())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// 把内存未决清单与持久记录合并后写回 kv（best-effort，失败只记日志）。
///
/// codex R9 #42/#43 修正：
/// - 会话身份见证：读取/写入都在当前会话行存在且等于 `record_id`（若提供）时进行，
///   通过 `kv_set_if_session` 把行核对与 KV 写入放进同一事务；删除/重建会话后迟到的
///   结算绝不会把旧问答/目标文本写回；
/// - 只保留当前会话行的内存条目（顺带惰性清理已删除/换代会话的残留在内存里的
///   未决条目）；
/// - `superseded_ids` 指定的前驱条目与 replacement 关系在同一份状态对象、同一次
///   KV 写入中原子提交：不会出现「取代关系已落盘但后继状态/账本没入账」的半截态。
fn sync_durable_unanswered_state(
    journal: &rclaw_store::JournalStore,
    registry: &AskUserRegistry,
    channel: &str,
    chat_id: &str,
    record_id: Option<i64>,
    superseded_ids: &[String],
    new_replacements: &[AskReplacement],
) {
    let current_session =
        match rclaw_store::session::journal_session_row_id(journal, channel, chat_id) {
            Ok(value) => value,
            Err(error) => {
                tracing::debug!("ask_user 未决状态持久化前无法核对会话身份: {error}");
                return;
            }
        };
    // 会话已删除（或尚未建立）：清理内存残留条目与遗留 KV，绝不写回（#43）。
    let Some(current_row) = current_session else {
        registry.purge_unanswered_not_for_session(channel, chat_id, None);
        let _ = journal.kv_delete_if_session(
            &ask_unanswered_key(channel, chat_id),
            channel,
            chat_id,
            None,
            true,
        );
        return;
    };
    // 本轮登记的会话行与当前库中行不一致：旧轮次的迟到结算不得写入（#43）。
    if let Some(expected) = record_id {
        if expected != current_row {
            registry.purge_unanswered_not_for_session(channel, chat_id, Some(current_row));
            return;
        }
    }
    // 清掉不属于当前会话行的内存条目（同键删除/重建后旧轮的未决条目不得复活）。
    registry.purge_unanswered_not_for_session(channel, chat_id, Some(current_row));
    if !superseded_ids.is_empty() {
        registry.remove_unanswered_ids(channel, chat_id, superseded_ids);
    }
    // 快照当前内存未决条目（purge/remove 之后）；随后在同一条件事务里与持久状态
    // 严格解码、合并、写回（codex R10 #54）。
    let memory_entries = registry.unanswered_entries_for_chat(channel, chat_id);
    let key = ask_unanswered_key(channel, chat_id);
    let db = journal.db();
    let outcome = db.transaction(|tx| {
        use rusqlite::OptionalExtension as _;
        // 同一事务内重新核对会话行见证：调用开始时的核对与写事务之间可能已被删除/
        // 重建；失配则不写任何内容。
        let current: Option<i64> = tx
            .query_row(
                "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                rusqlite::params![channel, chat_id],
                |row| row.get(0),
            )
            .optional()?;
        if current != Some(current_row) {
            return Ok(false);
        }
        // 持久状态在该事务内严格解码：读失败/畸形值不得当成空状态覆盖旧记录
        // （旧未决决策与只存在于持久状态的取代别名会因此丢失）。
        let raw: Option<String> = tx
            .query_row(
                "SELECT value FROM kv WHERE key = ?1",
                rusqlite::params![&key],
                |row| row.get(0),
            )
            .optional()?;
        let mut state: DurableUnanswered = match raw {
            None => DurableUnanswered::default(),
            Some(text) => serde_json::from_str::<DurableUnanswered>(&text).map_err(|error| {
                rclaw_store::StoreError::Other(format!(
                    "ask_user 持久未决状态畸形，拒绝覆盖: {error}"
                ))
            })?,
        };
        // 持久状态同样按当前会话行过滤，防止旧键残留把旧会话数据挂到新会话。
        let belongs = |entry_record: Option<i64>| match entry_record {
            Some(id) => id == current_row,
            None => true,
        };
        state.entries.retain(|entry| belongs(entry.record_id));
        state.replacements.retain(|replacement| {
            belongs(replacement.record_id) && replacement.replacement_terminal == "answered"
        });
        state
            .entries
            .retain(|entry| !superseded_ids.iter().any(|id| id == &entry.question_id));
        for entry in &memory_entries {
            if !belongs(entry.record_id) {
                continue;
            }
            if entry.record_id.is_some() && entry.record_id != Some(current_row) {
                continue;
            }
            if let Some(existing) = state
                .entries
                .iter_mut()
                .find(|existing| existing.question_id == entry.question_id)
            {
                *existing = entry.clone();
            } else {
                state.entries.push(entry.clone());
            }
        }
        for replacement in new_replacements {
            if replacement.replacement_terminal != "answered" {
                // 只有已被用户实际回答的后继才允许携带取代关系（#42）。
                continue;
            }
            if let Some(existing) = state.replacements.iter_mut().find(|existing| {
                existing.superseded_id == replacement.superseded_id
                    && existing.replacement_id == replacement.replacement_id
            }) {
                *existing = replacement.clone();
            } else {
                state.replacements.push(replacement.clone());
            }
        }
        state.entries.sort_by_key(|entry| entry.settled_at_ms);
        if state.entries.len() > ASK_UNANSWERED_ENTRY_CAP {
            let excess = state.entries.len() - ASK_UNANSWERED_ENTRY_CAP;
            state.entries.drain(0..excess);
        }
        if state.replacements.len() > ASK_UNANSWERED_REPLACEMENT_CAP {
            let excess = state.replacements.len() - ASK_UNANSWERED_REPLACEMENT_CAP;
            state.replacements.drain(0..excess);
        }
        let value = serde_json::to_value(&state).map_err(|error| {
            rclaw_store::StoreError::Other(format!("ask_user 未决状态序列化失败: {error}"))
        })?;
        let text = serde_json::to_string(&value)?;
        tx.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            rusqlite::params![&key, text, rclaw_store::db::now_ms()],
        )?;
        Ok(true)
    });
    match outcome {
        Ok(true) => {}
        Ok(false) => {
            tracing::debug!("ask_user 未决取代记录未写入（会话记录已变化或删除）")
        }
        Err(error) => {
            // 包括：事务内读到畸形 KV / 读失败 → 已拒绝写入并保留原持久值。
            tracing::debug!("ask_user 未决取代记录未写入（持久状态不可读/畸形，保留原值）: {error}")
        }
    }
}

/// 从同一份持久状态恢复本会话、本目标的已取代和仍未获答的问题。
pub(crate) fn question_ids_for_goal_checked(
    journal: &rclaw_store::JournalStore,
    channel: &str,
    chat_id: &str,
    objective: &str,
    created_at: i64,
    generation: i64,
) -> std::result::Result<(Vec<String>, Vec<String>), String> {
    let current = rclaw_store::session::journal_session_row_id(journal, channel, chat_id)
        .map_err(|error| error.to_string())?;
    let belongs = |row: Option<i64>| current.is_some() && (row.is_none() || row == current);
    let state = load_durable_unanswered_state_checked(journal, channel, chat_id)?;
    let matches = |scope: &Option<AskGoalScope>| {
        scope.as_ref().is_some_and(|goal| {
            goal.objective == objective
                && goal.created_at == created_at
                && goal.generation == generation
        })
    };
    let mut superseded: Vec<String> = state
        .replacements
        .into_iter()
        .filter(|item| {
            belongs(item.record_id)
                && matches(&item.goal)
                && item.replacement_terminal == "answered"
        })
        .map(|item| item.superseded_id)
        .collect();
    superseded.sort();
    superseded.dedup();
    let mut unresolved: Vec<String> = state
        .entries
        .into_iter()
        .filter(|entry| {
            belongs(entry.record_id)
                && matches(&entry.goal)
                && superseded.binary_search(&entry.question_id).is_err()
        })
        .map(|entry| entry.question_id)
        .collect();
    unresolved.sort();
    unresolved.dedup();
    Ok((superseded, unresolved))
}

/// 取消路径用持久问题补充本轮内存记录。
pub fn unresolved_question_ids_for_goal(
    journal: &rclaw_store::JournalStore,
    channel: &str,
    chat_id: &str,
    objective: &str,
    created_at: i64,
    generation: i64,
) -> Vec<String> {
    question_ids_for_goal_checked(journal, channel, chat_id, objective, created_at, generation)
        .map(|(_, unresolved)| unresolved)
        .unwrap_or_default()
}
/// 等待时长上限（docs §3；构造时钳制，codex r1 P1-13）。
const ASK_USER_WAIT_SECS_MAX: u64 = 86_400;

// ---------------------------------------------------------------------------
// 强类型入参 / 出参
// ---------------------------------------------------------------------------

/// `register` 的返回载荷（question_id / 应答接收端 / 单调 deadline / 绝对毫秒）。
type AskRegistration = (
    String,
    oneshot::Receiver<Vec<AskAnswer>>,
    tokio::time::Instant,
    u64,
);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AskOption {
    pub value: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AskQuestion {
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<AskOption>,
    #[serde(default, rename = "allowFreeText")]
    pub allow_free_text: bool,
    #[serde(default, rename = "multiSelect")]
    pub multi_select: bool,
    #[serde(default)]
    pub dialog: bool,
}

/// 单题应答：`selected` 是选项 value（多选可多个、去重）；`other` 是自由文本
/// （仅 `allow_free_text` 题允许；单选题与 selected 互斥）。按数组序与题目对齐。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AskAnswer {
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default, rename = "other")]
    pub other: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AskTerminal {
    Answered,
    TimedOut,
    Cancelled,
    Aborted,
}

/// 推给宿主的事件（`ask_events` 广播通道；桌面/APK 桥装配期订阅）。
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AskUserEvent {
    Pending {
        question_id: String,
        channel: String,
        chat_id: String,
        /// 会话行身份（R11-P2-01）：UI 与当前 chats 行的 record_id 比对，
        /// 不一致 = 旧代提问（含 WebView 重载后的快照），一律拒收。
        #[serde(default)]
        record_id: Option<i64>,
        questions: Vec<AskQuestion>,
        /// 绝对毫秒时间戳（UI 展示用；运行时判定一律用单调时钟）。
        deadline_epoch_ms: u64,
        /// 注册时刻墙钟（R4-P2-03）：UI 换代判据（见 PendingAsk::registered_at_ms）。
        created_at_ms: u64,
        /// 注册表单调序号（codex r2 P1-03）：UI 据此区分「比快照新」的条目，
        /// 替换式合并不再丢掉快照读取之后到达的 Pending。
        seq: u64,
    },
    Settled {
        question_id: String,
        terminal: AskTerminal,
        #[serde(skip_serializing_if = "Option::is_none")]
        answers: Option<Vec<AskAnswer>>,
        /// 注册表序号（settle 时刻）。
        seq: u64,
    },
}

tokio::task_local! {
    /// 当前轮次所属的会话行身份（R11-P2-01）：由 turn 外壳按本轮消息的
    /// `expected_record_id` 初始化；占位会话的首条消息在派发时还没有行身份，
    /// 准入写入后用事务返回的会话行主键回填（[`bind_turn_record_id`]）。
    /// 会话同键换代 = 新记录行 = 新 id；注册项、事件与快照都携带它——UI 据此
    /// 拒收旧代提问（含 WebView 重载后的快照），resolve 据此拒绝旧 waiter
    /// （同键新会话无法应答旧代问题）。用 Cell 支持准入后的回填；轮内一旦
    /// 绑定即固定（中途换代也不会漂移到新行）。
    static ASK_CHAT_RECORD_ID: std::cell::Cell<Option<i64>>;
    pub(crate) static ASK_TURN_GOAL: Option<AskGoalScope>;
}

/// 在给定会话行身份作用域内执行一轮（turn.rs 包住工具执行 future）。
pub(crate) fn scope_ask_chat_record<F>(
    record_id: Option<i64>,
    fut: F,
) -> impl std::future::Future<Output = F::Output>
where
    F: std::future::Future,
{
    ASK_CHAT_RECORD_ID.scope(std::cell::Cell::new(record_id), fut)
}

/// 准入写入后回填会话行主键（仅当尚未绑定；Some 不被 None 覆盖）。
///
/// 无作用域（非 turn 路径/测试）时静默忽略。
pub(crate) fn bind_turn_record_id(record_id: Option<i64>) {
    let _ = ASK_CHAT_RECORD_ID.try_with(|cell| {
        if cell.get().is_none() {
            cell.set(record_id);
        }
    });
}

/// 当前作用域的会话行身份（无作用域/无 id = None，按旧行为不绑代次）。
fn current_ask_chat_record_id() -> Option<i64> {
    ASK_CHAT_RECORD_ID
        .try_with(|cell| cell.get())
        .ok()
        .flatten()
}

struct PendingAsk {
    channel: String,
    chat_id: String,
    /// 注册时的会话行身份（R11-P2-01）：换代绑定用；None = 该轮没有行身份
    /// （非桌面发送路径），退回墙钟/序号防线。
    record_id: Option<i64>,
    /// 注册时的目标快照（codex R8 #34）：未获应答记录的取代作用域。
    goal: Option<AskGoalScope>,
    /// 本次提问的决策签名（codex R8 #34）。
    decision: String,
    questions: Vec<AskQuestion>,
    deadline: tokio::time::Instant,
    sender: Option<oneshot::Sender<Vec<AskAnswer>>>,
    /// 注册时刻的序号（R4-P2-03）：pending_list 项携带它，供 UI 快照合并判
    /// 「比快照新」的增量。
    registered_seq: u64,
    /// 注册时刻的墙钟（R4-P2-03）：与同进程 UI 共用同一时钟——UI 在会话换代时
    /// 记下时间戳，注册于该时刻之前的旧问题（事件与快照项都携带本字段）不得
    /// 进入换代后的新会话。这是「未知序号」窗口的确定性判据。
    registered_at_ms: u64,
}

/// 墓碑条目：(终态, 记录时刻, 应答载荷)——载荷供超时分支败诉时恢复工具结果。
type TombstoneEntry = (AskTerminal, Instant, Option<Vec<AskAnswer>>);

/// 幂等裁决结果（settle / resolve 的内部语义）。
#[derive(Debug, PartialEq, Eq)]
enum SettleOutcome {
    /// 本次调用完成了终态转换（携带实际记录的终态——并发应答送达失败会降级为
    /// Aborted，调用方据此组装与广播一致的结果）。
    Settled(AskTerminal),
    /// 已被应答（重复应答：幂等成功）。
    AlreadyAnswered,
    /// 已超时 / 已取消 / 已中止。
    Expired(AskTerminal),
    /// 未知 question_id（tombstone 也已过期）。
    Unknown,
}

/// ask_user 注册表：pending 表 + 终态 tombstone + 事件广播。容量检查与终态裁决
/// 都在同一把注册锁内原子完成（docs §3/§4）。
pub(crate) struct AskUserRegistry {
    /// 事件序号发生器（Pending/Settled 每发一次 +1；pending_list 携带当前值）。
    seq: std::sync::atomic::AtomicU64,
    asks: Mutex<HashMap<String, PendingAsk>>,
    tombstones: Mutex<HashMap<String, TombstoneEntry>>,
    /// 每会话「未获应答」的问题清单（codex R7 #33 / R8 #34）：(channel, chat) →
    /// [UnansweredDecision]（含目标、会话行身份与决策签名）。只有针对同一目标代次、
    /// 同一 session 行、同一决策的后续提问才会显式取代旧条目；记录同时持久化到
    /// journal kv，跨重启保留。
    unanswered: Mutex<HashMap<(String, String), Vec<UnansweredDecision>>>,
    events: broadcast::Sender<AskUserEvent>,
    wait: Duration,
    max_per_chat: usize,
    max_global: usize,
}

impl AskUserRegistry {
    /// `wait_secs = 0` = 宿主禁用（工具 unavailable）；正值钳到 86400 上限。
    /// 容量 0 = 无空位（`max_global` 与 max_concurrent_turns−2 联动后可能为 0，
    /// codex r1 P1-13：`max(1)` 会把「明确禁用」伪造成「还有 1 个名额」）。
    pub(crate) fn new(wait_secs: u64, max_per_chat: usize, max_global: usize) -> Self {
        // 装配期一次性创建；没有订阅者时 publish 返回 Err（无人在线），忽略。
        let (events, _) = broadcast::channel(64);
        Self {
            seq: std::sync::atomic::AtomicU64::new(0),
            asks: Mutex::new(HashMap::new()),
            tombstones: Mutex::new(HashMap::new()),
            unanswered: Mutex::new(HashMap::new()),
            events,
            wait: Duration::from_secs(wait_secs.min(ASK_USER_WAIT_SECS_MAX)),
            max_per_chat,
            max_global,
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<AskUserEvent> {
        self.events.subscribe()
    }

    fn publish(&self, event: AskUserEvent) {
        let _ = self.events.send(event);
    }

    fn prune_tombstones(&self, now: Instant) {
        self.tombstones
            .lock()
            .expect("tombstone 锁中毒")
            .retain(|_, (_, at, _)| now.duration_since(*at) < TOMBSTONE_TTL);
    }

    /// 登记（测试专用）：等价于 `register_with_record(..., None, ...)`。
    #[cfg(test)]
    fn register(
        &self,
        channel: &str,
        chat_id: &str,
        questions: Vec<AskQuestion>,
    ) -> Result<AskRegistration, String> {
        self.register_with_record(channel, chat_id, None, questions)
    }

    /// 登记（测试专用；生产路径走 `register_with_scope`）：容量（每 chat / 全局）
    /// 与查重在同一临界区原子完成；发布 Pending。
    /// 返回 (question_id, 应答接收端, 单调 deadline, deadline 绝对毫秒)。
    /// `record_id` = 本轮会话行身份（R11-P2-01；见 [`ASK_CHAT_RECORD_ID`]）。
    #[cfg(test)]
    fn register_with_record(
        &self,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
        questions: Vec<AskQuestion>,
    ) -> Result<AskRegistration, String> {
        let decision = question_decision_signature(&questions);
        self.register_with_scope(channel, chat_id, record_id, None, decision, questions)
    }

    /// 带目标/决策作用域的登记（codex R8 #34）：未获应答记录沿用这些作用域，
    /// 后续提问只取代同作用域的旧决策。
    #[allow(clippy::too_many_arguments)]
    fn register_with_scope(
        &self,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
        goal: Option<AskGoalScope>,
        decision: String,
        questions: Vec<AskQuestion>,
    ) -> Result<AskRegistration, String> {
        let mut asks = self.asks.lock().expect("ask_user 注册锁中毒");
        self.prune_tombstones(Instant::now());
        // 禁用态（P1-13）：wait=0（宿主禁用）或全局容量 0（并发上限联动钳到 0）。
        if self.wait.is_zero() {
            return Err(
                "ASK_DISABLED: 本宿主已禁用向用户提问（ask_user_wait_secs = 0）".to_string(),
            );
        }
        if self.max_global == 0 {
            return Err(
                "ASK_DISABLED: 提问容量为 0（并发上限过低，无法为等待应答留出槽位）".to_string(),
            );
        }
        let per_chat = asks
            .values()
            .filter(|entry| entry.channel == channel && entry.chat_id == chat_id)
            .count();
        if per_chat >= self.max_per_chat {
            return Err(format!(
                "该会话已有 {per_chat} 个待应答提问（上限 {}）",
                self.max_per_chat
            ));
        }
        if asks.len() >= self.max_global {
            return Err(format!(
                "待应答提问总数已达上限 {}，请先处理现有提问",
                self.max_global
            ));
        }
        let deadline = tokio::time::Instant::now() + self.wait;
        let deadline_epoch_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64 + self.wait.as_millis() as u64)
            .unwrap_or(0);
        let question_id = loop {
            let mut bytes = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut bytes);
            let id = format!(
                "aus-{}",
                bytes
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            );
            if !asks.contains_key(&id) {
                break id;
            }
        };
        // R3-P1-03 + R4-P2-03：seq 分配、表写入与 Pending 广播收进同一注册锁——
        // 表变更与序号原子对齐，订阅端不可能在「表已有条目」之后才收到它的
        // Pending（否则安卓端会先撤销迟到的 Settled、再登记 Pending，且永远等
        // 不到第二次终态来撤销）；条目同时记下注册序号，快照项据此可判「该问题
        // 是否注册于某次换代之前」。broadcast send 非阻塞，持锁发布安全；
        // JNI/异步处理仍在桥侧锁外。
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let (sender, rx) = oneshot::channel();
        asks.insert(
            question_id.clone(),
            PendingAsk {
                channel: channel.to_string(),
                chat_id: chat_id.to_string(),
                record_id,
                goal,
                decision,
                questions: questions.clone(),
                deadline,
                sender: Some(sender),
                registered_seq: seq,
                registered_at_ms: deadline_epoch_ms.saturating_sub(self.wait.as_millis() as u64),
            },
        );
        let created_at_ms = deadline_epoch_ms.saturating_sub(self.wait.as_millis() as u64);
        self.publish(AskUserEvent::Pending {
            question_id: question_id.clone(),
            channel: channel.to_string(),
            chat_id: chat_id.to_string(),
            record_id,
            questions,
            deadline_epoch_ms,
            created_at_ms,
            seq,
        });
        drop(asks);
        Ok((question_id, rx, deadline, deadline_epoch_ms))
    }

    /// 原子终态裁决（应答 / 超时 / 取消 / 中止共用，codex r1 P1-12）：仍在表内 =
    /// Pending → 摘 sender（应答就地投递；接收端已死 = 应答无人消费，按 Aborted
    /// 收口）、写 tombstone（含 answers，供超时分支败诉时恢复应答）、发布 Settled
    /// ——**全部在同一临界区完成**，不存在「表已摘、墓碑未写」的空窗。
    /// 不在表内 → 按 tombstone 幂等返回。返回实际记录的终态。
    ///
    /// deadline 进裁决（codex r2 P1-01）：定时器被调度延迟时（Tokio 负载/长同步段），
    /// `resolve` 可能在 deadline 已过、sleep 未触发的窗口里抢先到——此时应答不得
    /// 采纳，按 TimedOut 收口（不投递、不进墓碑载荷），与「超时后 waiter 摘除」
    /// 的设计语义一致。
    fn settle(
        &self,
        question_id: &str,
        terminal: AskTerminal,
        answers: Option<Vec<AskAnswer>>,
    ) -> SettleOutcome {
        let now = Instant::now();
        let mut asks = self.asks.lock().expect("ask_user 注册锁中毒");
        let Some(mut entry) = asks.remove(question_id) else {
            return self.terminal_outcome(question_id);
        };
        // deadline 裁决（R2-P1-01）：迟到的应答降级为 TimedOut。
        // R3-P1-02：单调钟在**锁内**取——等待注册锁期间（并发 settle/resolve/
        // 快照拉取拖长临界区）跨过 deadline 的应答同样按 TimedOut 收口，
        // 不得沿用锁前的旧时刻放行。
        let answer_accepted =
            terminal == AskTerminal::Answered && tokio::time::Instant::now() < entry.deadline;
        let mut recorded = if terminal == AskTerminal::Answered && !answer_accepted {
            AskTerminal::TimedOut
        } else {
            terminal
        };
        let delivered = if answer_accepted {
            answers.clone()
        } else {
            None
        };
        // 临界区内完成墓碑写入（锁序 asks → tombstones，与 prune 一致）。
        let mut tombstones = self.tombstones.lock().expect("tombstone 锁中毒");
        if let Some(sender) = entry.sender.take() {
            if let Some(answers) = delivered.clone() {
                // 接收端存活 = 工具 future 仍在等待（select 用 &mut 轮询，超时分支
                // 也不丢接收端）；send 失败 = future 已死，应答无人消费——按 Aborted
                // 收口而不是伪装成成功（P1-12：广播与工具结果必须同源）。
                if sender.send(answers).is_err() {
                    recorded = AskTerminal::Aborted;
                }
            }
        }
        tombstones.insert(question_id.to_string(), (recorded, now, delivered.clone()));
        drop(tombstones);
        if recorded != AskTerminal::Answered {
            // codex R7 #33 / R8 #34：未获应答的终态（超时/取消/中止）进「未决清单」——
            // 同会话、同目标、同决策的后续提问才据此显式取代旧条目；记录保留目标/
            // 决策/会话行作用域并持久化（见 sync_durable_unanswered_state）。
            let settled_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_millis() as u64)
                .unwrap_or(0);
            let record = UnansweredDecision {
                question_id: question_id.to_string(),
                settled_at_ms,
                terminal: match recorded {
                    AskTerminal::TimedOut => "timed_out",
                    AskTerminal::Cancelled => "cancelled",
                    AskTerminal::Aborted => "aborted",
                    AskTerminal::Answered => "answered",
                }
                .to_string(),
                record_id: entry.record_id,
                goal: entry.goal.clone(),
                decision: entry.decision.clone(),
            };
            let mut unanswered = self.unanswered.lock().expect("ask_user 未决清单锁中毒");
            let entries = unanswered
                .entry((entry.channel.clone(), entry.chat_id.clone()))
                .or_default();
            entries.retain(|existing| existing.question_id != record.question_id);
            entries.push(record);
            if entries.len() > ASK_UNANSWERED_ENTRY_CAP {
                let excess = entries.len() - ASK_UNANSWERED_ENTRY_CAP;
                entries.drain(0..excess);
            }
        }
        // R3-P1-03：Settled 的 seq 分配与广播同锁完成（与 register 对称）——
        // seq 与表状态原子对齐，任何序号不会对应两份不同的成员集合；
        // 同一 ID 的事件序必然 Pending 先于 Settled。
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.publish(AskUserEvent::Settled {
            question_id: question_id.to_string(),
            terminal: recorded,
            answers: delivered,
            seq,
        });
        drop(asks);
        SettleOutcome::Settled(recorded)
    }

    /// 超时分支专用：先尝试 settle(TimedOut)；若并发应答已抢先收口（工具的
    /// sleep 与 resolve 之间的窗口），从 tombstone 恢复实际终态与应答——工具据此
    /// 返回与广播一致的裁决结果（P1-12：超时分支不得忽略自己输掉的事实）。
    fn settle_timeout(&self, question_id: &str) -> SettleOutcome {
        match self.settle(question_id, AskTerminal::TimedOut, None) {
            SettleOutcome::Settled(_) => SettleOutcome::Settled(AskTerminal::TimedOut),
            other => other,
        }
    }

    /// tombstone 查询：终态幂等语义（docs §4）。
    fn terminal_outcome(&self, question_id: &str) -> SettleOutcome {
        let tombstones = self.tombstones.lock().expect("tombstone 锁中毒");
        match tombstones.get(question_id) {
            Some((AskTerminal::Answered, _, _)) => SettleOutcome::AlreadyAnswered,
            Some((terminal, _, _)) => SettleOutcome::Expired(*terminal),
            None => SettleOutcome::Unknown,
        }
    }

    /// tombstone 里记录的应答（超时分支败诉时恢复工具结果用）。
    fn tombstone_answers(&self, question_id: &str) -> Option<Vec<AskAnswer>> {
        self.tombstones
            .lock()
            .expect("tombstone 锁中毒")
            .get(question_id)
            .and_then(|(_, _, answers)| answers.clone())
    }

    /// 本会话已收口但【未获应答】且与给定作用域（会话行 + 目标快照 + 决策签名）
    /// 完全一致的问题 ID（codex R8 #34，超时/取消/中止）。后续提问只取代同一决策
    /// 的旧条目，不再清空同会话其它无关的未决决策。
    fn unanswered_ids_for_scope(
        &self,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
        goal: Option<&AskGoalScope>,
        decision: &str,
    ) -> Vec<String> {
        let unanswered = self.unanswered.lock().expect("ask_user 未决清单锁中毒");
        let Some(entries) = unanswered.get(&(channel.to_string(), chat_id.to_string())) else {
            return Vec::new();
        };
        matching_unanswered_ids(entries, record_id, goal, decision)
    }

    /// 本会话全部内存未获应答记录（持久化合并用）。
    fn unanswered_entries_for_chat(&self, channel: &str, chat_id: &str) -> Vec<UnansweredDecision> {
        self.unanswered
            .lock()
            .expect("ask_user 未决清单锁中毒")
            .get(&(channel.to_string(), chat_id.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    /// 清理不属于当前会话行的未决条目（codex R9 #43）：会话删除/同键重建后旧轮次
    /// 留在注册表里的问答文本不得在新会话里被合并写回持久状态。`current = None`
    /// 表示会话已不存在，清空该 chat 全部条目。
    fn purge_unanswered_not_for_session(&self, channel: &str, chat_id: &str, current: Option<i64>) {
        let key = (channel.to_string(), chat_id.to_string());
        let mut map = self.unanswered.lock().expect("ask_user 未决清单锁中毒");
        let Some(entries) = map.get_mut(&key) else {
            return;
        };
        entries.retain(|entry| match (entry.record_id, current) {
            (Some(id), Some(current)) => id == current,
            (Some(_), None) => false,
            (None, Some(_)) => true,
            (None, None) => false,
        });
        if entries.is_empty() {
            map.remove(&key);
        }
    }

    /// 从内存未决清单移除已被实际作答的后继所取代的前驱条目（codex R9 #42）。
    fn remove_unanswered_ids(&self, channel: &str, chat_id: &str, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let key = (channel.to_string(), chat_id.to_string());
        let mut map = self.unanswered.lock().expect("ask_user 未决清单锁中毒");
        let Some(entries) = map.get_mut(&key) else {
            return;
        };
        entries.retain(|entry| !ids.iter().any(|id| id == &entry.question_id));
        if entries.is_empty() {
            map.remove(&key);
        }
    }

    /// 注册项的会话作用域（R12-P2-01）：channel + 注册时的行身份。
    /// 命令层用它做**权威当前行**核对——调用方自报的 record_id 可能来自
    /// 旧快照（旧 ID 与注册项相同，能通过注册表自身的比对）。
    pub(crate) fn pending_scope(&self, question_id: &str) -> Option<(String, Option<i64>)> {
        let asks = self.asks.lock().expect("ask_user 注册锁中毒");
        asks.get(question_id)
            .map(|entry| (entry.channel.clone(), entry.record_id))
    }

    /// 用户应答入口（测试专用）：等价于 `resolve_with_record(..., None, ...)`。
    #[cfg(test)]
    pub(crate) fn resolve(
        &self,
        question_id: &str,
        chat_id: &str,
        answers: &[AskAnswer],
    ) -> Result<Value, String> {
        self.resolve_with_record(question_id, chat_id, None, answers)
    }

    /// 用户应答入口（Tauri `ask_user_resolve`）：归属核对 + 答案强校验（失败**不摘
    /// waiter**，可改正重试）→ settle(Answered)。
    ///
    /// R11-P2-01：注册项带会话行身份时，调用方必须携带相同身份——同键换代后的
    /// 新会话（新 record_id）不能向旧代 waiter 提交答案；缺行身份按旧行为。
    pub(crate) fn resolve_with_record(
        &self,
        question_id: &str,
        chat_id: &str,
        record_id: Option<i64>,
        answers: &[AskAnswer],
    ) -> Result<Value, String> {
        {
            let asks = self.asks.lock().expect("ask_user 注册锁中毒");
            let Some(entry) = asks.get(question_id) else {
                // 已终态：幂等查询（重复应答 / 迟到应答 / 未知）。
                return Ok(match self.terminal_outcome(question_id) {
                    SettleOutcome::AlreadyAnswered => json!({"status": "already_answered"}),
                    SettleOutcome::Expired(terminal) => {
                        json!({"status": "expired", "terminal": terminal})
                    }
                    // terminal_outcome 只查 tombstone，不会返回 Settled；防御性归 unknown。
                    SettleOutcome::Settled(_) | SettleOutcome::Unknown => {
                        json!({"status": "unknown"})
                    }
                });
            };
            if entry.chat_id != chat_id {
                return Err("提问归属的会话不匹配".to_string());
            }
            // R11-P2-01：行身份绑定——同键换代后的新会话（新 record_id）不得
            // 向旧代 waiter 提交答案。注册项无行身份（非桌面发送路径）时保留
            // 旧的 chat_id 单判据。
            if let Some(expected_record) = entry.record_id {
                if record_id != Some(expected_record) {
                    return Err("提问所属的会话记录已换代；请等待新会话的提问".to_string());
                }
            }
            validate_answers(&entry.questions, answers)?;
        }
        match self.settle(question_id, AskTerminal::Answered, Some(answers.to_vec())) {
            // 送达失败已被 settle 降级为 Aborted；deadline 已过的迟到应答被降级为
            // TimedOut（R2-P1-01）——两种情况都如实报告，不伪装成成功。
            SettleOutcome::Settled(AskTerminal::Answered) => Ok(json!({"status": "ok"})),
            SettleOutcome::Settled(AskTerminal::TimedOut)
            | SettleOutcome::Expired(AskTerminal::TimedOut) => {
                Ok(json!({"status": "expired", "terminal": "timed_out"}))
            }
            SettleOutcome::Settled(_) => Ok(json!({"status": "unknown"})),
            SettleOutcome::AlreadyAnswered => Ok(json!({"status": "already_answered"})),
            SettleOutcome::Expired(terminal) => {
                Ok(json!({"status": "expired", "terminal": terminal}))
            }
            SettleOutcome::Unknown => Ok(json!({"status": "unknown"})),
        }
    }

    /// 当前 pending 快照（宿主重载/重连后重建卡片与徽标用）。返回体携带
    /// `{seq, items}`——seq 是注册表当前序号，UI 替换式合并据此保留
    /// 「比快照新」的事件条目（codex r2 P1-03）。
    pub(crate) fn pending_list(&self) -> Value {
        // R3-P1-03：表与 seq 在同一把注册锁内读取——快照序号与成员集合原子对齐
        //（UI 据此做「seq ≤ 快照序号的事件已被覆盖」判定的前提）。
        let asks = self.asks.lock().expect("ask_user 注册锁中毒");
        let now = tokio::time::Instant::now();
        let now_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_millis() as u64)
            .unwrap_or(0);
        let items: Vec<Value> = asks
            .iter()
            .map(|(id, entry)| {
                json!({
                    "question_id": id,
                    "channel": entry.channel,
                    "chat_id": entry.chat_id,
                    // 会话行身份（R11-P2-01）：UI 快照合并与当前 chats 行比对。
                    "record_id": entry.record_id,
                    "questions": entry.questions,
                    // 注册序号（R4-P2-03）：UI 快照合并判「比快照新」的增量。
                    "seq": entry.registered_seq,
                    // 注册墙钟（R4-P2-03）：UI 换代判据（同进程同钟）。
                    "created_at_ms": entry.registered_at_ms,
                    "deadline_epoch_ms": now_epoch.saturating_add(
                        entry.deadline.saturating_duration_since(now).as_millis() as u64
                    ),
                })
            })
            .collect();
        let seq = self.seq.load(std::sync::atomic::Ordering::SeqCst);
        json!({"seq": seq, "items": items})
    }
}

/// 校验单题应答（docs §4）：selected ⊆ 选项 value 且去重；other 仅 allow_free_text；
/// 单选恰一项（选项或 other 二选一）；多选可为空；总量 ≤16KB。
fn validate_answers(questions: &[AskQuestion], answers: &[AskAnswer]) -> Result<(), String> {
    if answers.len() != questions.len() {
        return Err(format!(
            "应答数量（{}）与问题数量（{}）不一致",
            answers.len(),
            questions.len()
        ));
    }
    let total_bytes = serde_json::to_vec(answers)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX);
    if total_bytes > MAX_ANSWERS_BYTES {
        return Err(format!("应答总大小超过 {MAX_ANSWERS_BYTES} 字节上限"));
    }
    for (index, (question, answer)) in questions.iter().zip(answers).enumerate() {
        let option_values: Vec<&str> = question
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect();
        if answer
            .selected
            .iter()
            .any(|value| !option_values.contains(&value.as_str()))
        {
            return Err(format!("第 {} 题的应答包含未知选项", index + 1));
        }
        let unique = {
            let mut seen = std::collections::HashSet::new();
            answer
                .selected
                .iter()
                .all(|value| seen.insert(value.as_str()))
        };
        if !unique {
            return Err(format!("第 {} 题的应答包含重复选项", index + 1));
        }
        let other = answer.other.as_deref().map(str::trim).unwrap_or("");
        if !other.is_empty() && !question.allow_free_text {
            return Err(format!("第 {} 题不支持自由文本应答", index + 1));
        }
        if other.chars().count() > MAX_OTHER_CHARS {
            return Err(format!("第 {} 题的自由文本超过上限", index + 1));
        }
        let picked = answer.selected.len() + usize::from(!other.is_empty());
        if !question.multi_select && picked != 1 {
            return Err(format!(
                "第 {} 题为单选：应恰好选择一个选项或填写自由文本",
                index + 1
            ));
        }
    }
    Ok(())
}

/// 校验模型入参的 questions（docs §2 约束）；失败返回给模型可修正的文案。
fn parse_questions(input: &Value) -> Result<Vec<AskQuestion>, String> {
    let Some(list) = input.get("questions").and_then(Value::as_array) else {
        return Err("questions is required for ask_user".to_string());
    };
    if list.is_empty() || list.len() > MAX_QUESTIONS {
        return Err(format!("ask_user 需要 1-{MAX_QUESTIONS} 个问题"));
    }
    let mut questions = Vec::with_capacity(list.len());
    for (index, item) in list.iter().enumerate() {
        let question: AskQuestion = serde_json::from_value(item.clone())
            .map_err(|error| format!("第 {} 题的字段不合法：{error}", index + 1))?;
        let header = question.header.trim();
        if header.is_empty() || header.chars().count() > MAX_HEADER_CHARS {
            return Err(format!(
                "第 {} 题的 header 需要非空且不超过 {MAX_HEADER_CHARS} 字",
                index + 1
            ));
        }
        if question.question.trim().is_empty()
            || question.question.chars().count() > MAX_QUESTION_CHARS
        {
            return Err(format!(
                "第 {} 题的 question 需要非空且不超过 {MAX_QUESTION_CHARS} 字",
                index + 1
            ));
        }
        if question.options.len() > MAX_OPTIONS {
            return Err(format!("第 {} 题的选项最多 {MAX_OPTIONS} 个", index + 1));
        }
        let mut seen_values = std::collections::HashSet::new();
        for option in &question.options {
            let value = option.value.trim();
            if value.is_empty() || value.chars().count() > MAX_VALUE_CHARS {
                return Err(format!("第 {} 题的选项 value 非法", index + 1));
            }
            if !seen_values.insert(value) {
                return Err(format!("第 {} 题存在重复的选项 value", index + 1));
            }
            if option.label.trim().is_empty() || option.label.chars().count() > MAX_LABEL_CHARS {
                return Err(format!("第 {} 题的选项 label 非法", index + 1));
            }
            if option.description.chars().count() > MAX_DESCRIPTION_CHARS {
                return Err(format!("第 {} 题的选项 description 超过上限", index + 1));
            }
        }
        if question.options.is_empty() && !question.allow_free_text {
            return Err(format!(
                "第 {} 题没有选项，必须允许自由文本（allowFreeText）",
                index + 1
            ));
        }
        questions.push(AskQuestion {
            header: header.to_string(),
            question: question.question.trim().to_string(),
            options: question
                .options
                .into_iter()
                .map(|option| AskOption {
                    value: option.value.trim().to_string(),
                    label: option.label.trim().to_string(),
                    description: option.description.trim().to_string(),
                })
                .collect(),
            allow_free_text: question.allow_free_text,
            multi_select: question.multi_select,
            dialog: question.dialog,
        });
    }
    Ok(questions)
}

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

/// 工具 future 被丢弃（/cancel 取消整轮、panic 等）时收口 pending 的守卫：
/// 仍处 Pending 的提问在 Drop 里结算，不留悬挂 waiter、卡片以 Settled 收口。
/// 终态判定（codex r2 P2-01）：捕获本轮取消令牌——已取消 = Cancelled（用户停止），
/// 否则 = Aborted（异常中止）；Drop 里补终态 journal（唯一胜出的裁决语义由
/// settle 保证，journal 失败只落日志）。
struct AbortGuard {
    registry: Arc<AskUserRegistry>,
    question_id: String,
    /// 会话作用域（Drop 路径持久化未决取代记录用，codex R8 #34）。
    channel: String,
    chat_id: String,
    /// 本轮会话行身份（codex R9 #42/#43）：取消恢复写持久状态时按它做会话见证。
    record_id: Option<i64>,
    /// 本轮取消令牌（execute 入口捕获，Drop 时已不可再取 task_local）。
    cancel: Option<tokio_util::sync::CancellationToken>,
    /// journal 句柄：Drop 路径也要补终态元数据（正常路径由工具收尾写入）。
    journal_label: Option<(rclaw_store::JournalStore, String)>,
}

impl AbortGuard {
    /// 取走 journal 句柄（R3-P2-04）：正常路径在工具收尾处取走并写**唯一一次**
    /// 终态；句柄被取走后 Drop 不再写——终态 journal 全生命周期单写入点。
    fn take_journal(&mut self) -> Option<(rclaw_store::JournalStore, String)> {
        self.journal_label.take()
    }
}

impl Drop for AbortGuard {
    fn drop(&mut self) {
        let cancelled = self
            .cancel
            .as_ref()
            .is_some_and(|token| token.is_cancelled());
        let terminal = if cancelled {
            AskTerminal::Cancelled
        } else {
            AskTerminal::Aborted
        };
        let _outcome = self.registry.settle(&self.question_id, terminal, None);
        // R3-P2-04：只有工具侧没取走句柄（future 中途被丢弃）时才由 Drop 补写；
        // 终态取墓碑里的**实际**裁决——并发应答已收口时不把已送达的答案误标成
        // cancelled/aborted。正常路径（取走了句柄）不经过这里，不重复。
        if let Some((journal, label)) = &self.journal_label {
            // codex R8 #34 / R9 #42/#43：中止/取消若留下未获应答记录，连同终态
            // 生命周期元数据一并持久化；不写任何取代关系（后继未作答不得抹掉前驱）。
            sync_durable_unanswered_state(
                journal,
                &self.registry,
                &self.channel,
                &self.chat_id,
                self.record_id,
                &[],
                &[],
            );
            let recorded = self.registry.terminal_outcome(&self.question_id);
            if let Err(error) = journal.append(
                "ask_user",
                label,
                &serde_json::json!({
                    "question_id": self.question_id,
                    "terminal": terminal_str(&recorded),
                }),
            ) {
                tracing::warn!(
                    question_id = %self.question_id,
                    "ask_user Drop 终态 journal 写入失败: {error}"
                );
            }
        }
    }
}

/// 门控（docs §1）：交互宿主 + 可导航会话。子代理封锁由
/// [`is_subagent_blocked_tool`](crate::turn::tool_execution::is_subagent_blocked_tool)
/// 覆盖（Schema 过滤 + 执行拒绝），此处不重复。
fn gate(channel: &str, chat_id: &str, interactive: bool) -> Result<(), String> {
    if !interactive {
        return Err("当前宿主没有交互界面，无法向用户提问".to_string());
    }
    // 渠道白名单（codex r1 P1-11）：交互宿主 = 桌面 GUI，只有 desktop 渠道有卡片
    // 可应答——wxbot / napcat 等通道即便共享同一 runtime（interactive=true）也被拒，
    // 否则提问会把无人能答的 turn 挂到超时。desktop 渠道内的群成员编排会话
    // （chat_id 前缀 `grp-`，无导航入口）同样排除（heartbeat 在 system 渠道，
    // 已被上面的 desktop 白名单排除——codex r2 P3-01：单独的 system 分支不可达，删）。
    if channel != "desktop" {
        return Err("当前会话不在桌面界面，无法向用户提问".to_string());
    }
    if chat_id.starts_with("grp-") {
        return Err("当前会话不向用户展示，无法提问（请在普通桌面会话中使用）".to_string());
    }
    Ok(())
}

pub struct AskUserTool {
    runtime: AgentToolRuntime,
}

impl AskUserTool {
    pub fn new(runtime: AgentToolRuntime) -> Self {
        Self { runtime }
    }
}

#[async_trait::async_trait]
impl Tool for AskUserTool {
    fn name(&self) -> &str {
        ASK_USER_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Ask THE USER a structured question (1-4 questions, each with up to 4 clickable \
         options and optional free text) and wait for their answer. Use only for decisions \
         only the user can make: approach choice, missing non-credential information, \
         preference confirmation. Rules: (1) This tool is NOT an authorization and grants \
         no permission - irreversible or dangerous operations still go through the normal \
         permission prompts. (2) NEVER collect credentials/secrets/tokens here - direct \
         the user to the settings page. (3) Unavailable inside subagents/PlanRun steps - \
         use escalate to reach the orchestrator instead. (4) The turn blocks while \
         waiting; on timeout you get {status:\"timeout\"} - state your assumption \
         explicitly before continuing. Do not fabricate an answer and do not guess."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_QUESTIONS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "header": {"type": "string", "description": "短标签（≤12 字），卡片标题。"},
                            "question": {"type": "string", "description": "问题正文（≤500 字）。"},
                            "options": {
                                "type": "array",
                                "minItems": 0,
                                "maxItems": MAX_OPTIONS,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "value": {"type": "string", "description": "稳定标识（应答回传）。"},
                                        "label": {"type": "string", "description": "选项文案（≤40 字）。"},
                                        "description": {"type": "string", "description": "可选说明（≤200 字）。"}
                                    },
                                    "required": ["value", "label"]
                                }
                            },
                            "allowFreeText": {"type": "boolean", "description": "允许自由文本（Other）输入；options 为空时必须为 true。"},
                            "multiSelect": {"type": "boolean", "description": "多选。"},
                            "dialog": {"type": "boolean", "description": "单题选模时可请求弹窗显示，默认显示普通问答卡片。"}
                        },
                        "required": ["header", "question"]
                    }
                }
            },
            "required": ["questions"]
        })
    }

    async fn execute(&self, input: Value) -> ToolResult {
        let questions = match parse_questions(&input) {
            Ok(questions) => questions,
            Err(error) => return ToolResult::err(error),
        };
        // 会话身份：attachment 作用域由 turn 外壳注入（无作用域 = 无会话上下文）。
        // 门控失败 = 永久不可用（unavailable，P2-06 机器可读）。
        let Some(scope) = rclaw_tools::files::current_attachment_scope() else {
            return ToolResult::err(
                json!({"status": "unavailable", "message": "ask_user 缺少会话上下文"}).to_string(),
            );
        };
        if let Err(error) = gate(&scope.channel, &scope.chat_id, self.runtime.interactive()) {
            return ToolResult::err(
                json!({"status": "unavailable", "message": format!("ask_user：{error}")})
                    .to_string(),
            );
        }
        // codex R8 #34：取代作用域 = 会话行身份 + 当前目标快照 + 决策签名；后续
        // 提问只取代同一决策的旧未决条目（格式问题不会清掉无关的未批决策）。
        let turn_record_id = current_ask_chat_record_id();
        let goal_scope =
            current_ask_goal_scope(&self.runtime.journal, &scope.channel, &scope.chat_id);
        let decision_signature = question_decision_signature(&questions);
        let (question_id, mut rx, deadline, deadline_epoch_ms) = match self
            .runtime
            .ask_registry()
            .register_with_scope(
                &scope.channel,
                &scope.chat_id,
                turn_record_id,
                goal_scope.clone(),
                decision_signature.clone(),
                questions.clone(),
            ) {
            Ok(ok) => ok,
            Err(error) => {
                // 机器可读失败态（codex r1 P2-06）：unavailable = 永久禁用（wait=0
                // / 容量 0），no_slot = 临时满员（可稍后重试）。仍然 is_error——
                // 模型不得把失败当作「用户已拒绝」。
                if error.starts_with("ASK_DISABLED") {
                    return ToolResult::err(
                        json!({
                            "status": "unavailable",
                            "message": error.trim_start_matches("ASK_DISABLED: ").to_string(),
                        })
                        .to_string(),
                    );
                }
                return ToolResult::err(json!({"status": "no_slot", "message": error}).to_string());
            }
        };
        // 审计 journal（仅元数据；题面随工具链自然落库）：写失败只落日志，不阻塞提问。
        if let Err(error) = self.runtime.journal.append(
            "ask_user",
            &format!("{}:{}", scope.channel, scope.chat_id),
            &json!({
                "question_id": question_id,
                "channel": scope.channel,
                "chat_id": scope.chat_id,
                "deadline_epoch_ms": deadline_epoch_ms,
            }),
        ) {
            tracing::warn!(question_id = %question_id, "ask_user 审计 journal 写入失败: {error}");
        }
        let mut guard = AbortGuard {
            registry: self.runtime.ask_registry_arc(),
            question_id: question_id.clone(),
            channel: scope.channel.clone(),
            chat_id: scope.chat_id.clone(),
            record_id: turn_record_id,
            cancel: rclaw_tools::turn_state::turn_cancel(),
            journal_label: Some((
                self.runtime.journal.clone(),
                format!("{}:{}", scope.channel, scope.chat_id),
            )),
        };
        // select 用 `&mut rx` 轮询（P1-12）：超时分支胜出时接收端**不被丢弃**——
        // sleep 触发与 settle(TimedOut) 之间存在窗口，并发 resolve 可能在窗口内
        // 抢先收口；接收端存活才能让该应答送达，裁决结果从 tombstone 恢复后
        // 工具与广播才能一致。移动式 `answers = rx` 会在超时分支丢掉接收端，
        // 让「用户答了、模型拿到超时」的分裂成为可能。
        // 用户停止（P2-05）：轮取消令牌参与 select——显式取消落 Cancelled（与
        // 异常中止的 Aborted 区分），不再把「/cancel 收口的提问」伪装成超时。
        let cancel = rclaw_tools::turn_state::turn_cancel();
        let wait: std::result::Result<Vec<AskAnswer>, WaitLoss> = tokio::select! {
            biased;
            answers = &mut rx => answers.map_err(|_| WaitLoss::Closed),
            _ = tokio::time::sleep_until(deadline) => Err(WaitLoss::TimedOut),
            _ = async {
                match cancel.as_ref() {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending::<()>().await,
                }
            } => Err(WaitLoss::Cancelled),
        };
        let mut result = match wait {
            // 应答路径：resolve 已 settle(Answered) 并发布 Settled，这里只组装结果。
            Ok(answers) => json!({
                "status": "answered",
                "question_id": question_id,
                "answers": answers,
                "note": "这是用户的输入，与其它工具结果同源；据此继续任务。",
            }),
            Err(WaitLoss::TimedOut) => {
                // 超时分支先裁决再定文案：若并发应答抢先（deadline 边界窗口），
                // 从 tombstone 恢复 Answered + 应答，返回与广播一致的应答结果。
                match self.runtime.ask_registry().settle_timeout(&question_id) {
                    SettleOutcome::Settled(AskTerminal::TimedOut)
                    | SettleOutcome::Expired(AskTerminal::TimedOut) => json!({
                        "status": "timeout",
                        "question_id": question_id,
                        "answered": false,
                        "note": "用户未在时限内应答；继续前请显式声明你采用的假设。不要把超时当作任何形式的授权。",
                    }),
                    SettleOutcome::Settled(_)
                    | SettleOutcome::AlreadyAnswered
                    | SettleOutcome::Expired(AskTerminal::Answered) => {
                        let answers = self
                            .runtime
                            .ask_registry()
                            .tombstone_answers(&question_id)
                            .unwrap_or_default();
                        json!({
                            "status": "answered",
                            "question_id": question_id,
                            "answers": answers,
                            "note": "这是用户的输入（在超时边界收口），与其它工具结果同源；据此继续任务。",
                        })
                    }
                    SettleOutcome::Expired(_) | SettleOutcome::Unknown => json!({
                        "status": "timeout",
                        "question_id": question_id,
                        "answered": false,
                        "terminal_note": "提问已被取消或终止（用户停止/轮次结束）。",
                        "note": "提问未获得应答；继续前请显式声明你采用的假设。不要把超时当作任何形式的授权。",
                    }),
                }
            }
            // 用户显式取消（P2-05）：裁决 Cancelled 与广播一致；模型按「用户停止」
            // 处理而不是超时。R11-P2-02：与超时分支同口径——按 settle 的实际裁决
            // 生成结果；select 选中取消后、settle 前并发 resolve 抢先收口时，
            // 恢复已投递的答案，不能无条件返回 timeout。
            Err(WaitLoss::Cancelled) => settle_cancelled(self.runtime.ask_registry(), &question_id),
            Err(WaitLoss::Closed) => json!({
                "status": "timeout",
                "question_id": question_id,
                "answered": false,
                "terminal_note": "应答通道已关闭（轮次结束）。",
                "note": "提问未获得应答；继续前请显式声明你采用的假设。",
            }),
        };
        // codex R7 #33 / R8 #34 / R9 #42：显式取代——只取代【同会话行 + 同目标代次 +
        // 同一决策】下先前已收口但未获应答的问题（超时/取消/中止）。仅当本次后继
        // 提问**被用户实际回答**时才产生取代关系：后继超时/取消/中止时不得把前驱
        // 未决审批从账本里抹掉（替换和后继状态同一次持久化写入，且旧 R8 别名因缺
        // replacement_terminal 被忽略，fail closed）。当前问题自身也被排除。
        let answered = result.get("status").and_then(Value::as_str) == Some("answered");
        let supersedes: Vec<String> = if answered {
            let durable = load_durable_unanswered_state(
                &self.runtime.journal,
                &scope.channel,
                &scope.chat_id,
            );
            let mut ids = self.runtime.ask_registry().unanswered_ids_for_scope(
                &scope.channel,
                &scope.chat_id,
                turn_record_id,
                goal_scope.as_ref(),
                &decision_signature,
            );
            ids.extend(matching_unanswered_ids(
                &durable.entries,
                turn_record_id,
                goal_scope.as_ref(),
                &decision_signature,
            ));
            ids.retain(|id| id != &question_id);
            ids.sort();
            ids.dedup();
            ids
        } else {
            Vec::new()
        };
        let resolved_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        let replacements: Vec<AskReplacement> = supersedes
            .iter()
            .map(|superseded_id| AskReplacement {
                superseded_id: superseded_id.clone(),
                replacement_id: question_id.clone(),
                record_id: turn_record_id,
                goal: goal_scope.clone(),
                decision: decision_signature.clone(),
                replacement_terminal: "answered".to_string(),
                resolved_at_ms,
            })
            .collect();
        sync_durable_unanswered_state(
            &self.runtime.journal,
            self.runtime.ask_registry(),
            &scope.channel,
            &scope.chat_id,
            turn_record_id,
            &supersedes,
            &replacements,
        );
        if !supersedes.is_empty() {
            if let Some(object) = result.as_object_mut() {
                object.insert("supersedes".to_string(), serde_json::json!(supersedes));
            }
        }
        // 终态审计（P2-05 + R3-P2-04）：唯一写入点在工具收尾——先取走守卫的
        // journal 句柄再写终态（不写题面与应答）；future 中途被丢弃时句柄仍在
        // 守卫里，由 Drop 补写。两条路径互斥，每个 ID 只落一条终态。
        let journal_terminal = guard.take_journal();
        drop(guard);
        if let Some((journal, label)) = journal_terminal {
            if let Err(error) = journal.append(
                "ask_user",
                &label,
                &json!({
                    "question_id": question_id,
                    "terminal": terminal_str(&self.runtime.ask_registry().terminal_outcome(&question_id)),
                }),
            ) {
                tracing::warn!(question_id = %question_id, "ask_user 终态 journal 写入失败: {error}");
            }
        }
        ToolResult::ok(result.to_string())
    }
}

/// 等待结果三分（应答 / 超时 / 用户取消，P2-05）。
enum WaitLoss {
    TimedOut,
    Cancelled,
    Closed,
}

/// 取消分支的实际裁决（R11-P2-02）：select 选中取消分支后、settle 之前，并发
/// resolve 可能已经收口（用户恰好点了提交）。此时 settle(Cancelled) 返回
/// AlreadyAnswered——必须从 tombstone 恢复已投递的答案（与超时分支同口径）；
/// 只有取消真正胜出时才返回取消结果。
fn settle_cancelled(registry: &AskUserRegistry, question_id: &str) -> Value {
    match registry.settle(question_id, AskTerminal::Cancelled, None) {
        SettleOutcome::Settled(AskTerminal::Cancelled)
        | SettleOutcome::Expired(AskTerminal::Cancelled) => json!({
            "status": "timeout",
            "question_id": question_id,
            "answered": false,
            "terminal": "cancelled",
            "note": "提问已随用户停止而取消；如需继续请重新发起提问。",
        }),
        SettleOutcome::Settled(AskTerminal::Answered)
        | SettleOutcome::AlreadyAnswered
        | SettleOutcome::Expired(AskTerminal::Answered) => {
            let answers = registry.tombstone_answers(question_id).unwrap_or_default();
            json!({
                "status": "answered",
                "question_id": question_id,
                "answers": answers,
                "note": "这是用户的输入（在取消边界收口），与其它工具结果同源；据此继续任务。",
            })
        }
        // R12-P3-02：取消分支可能读到并发应答在锁内被 deadline 降级的真实
        // 终态——说明文字按实际终态生成，不把超时/中止说成「用户停止」。
        SettleOutcome::Settled(AskTerminal::TimedOut)
        | SettleOutcome::Expired(AskTerminal::TimedOut) => json!({
            "status": "timeout",
            "question_id": question_id,
            "answered": false,
            "terminal": "timed_out",
            "note": "用户未在时限内应答；继续前请显式声明你采用的假设。不要把超时当作任何形式的授权。",
        }),
        SettleOutcome::Settled(AskTerminal::Aborted)
        | SettleOutcome::Expired(AskTerminal::Aborted) => json!({
            "status": "timeout",
            "question_id": question_id,
            "answered": false,
            "terminal": "aborted",
            "terminal_note": "提问已随轮次结束而终止。",
            "note": "提问未获得应答；继续前请显式声明你采用的假设。不要把超时当作任何形式的授权。",
        }),
        SettleOutcome::Unknown => json!({
            "status": "timeout",
            "question_id": question_id,
            "answered": false,
            "terminal": "unknown",
            "terminal_note": "提问已被取消或终止（用户停止/轮次结束）。",
            "note": "提问未获得应答；继续前请显式声明你采用的假设。不要把超时当作任何形式的授权。",
        }),
    }
}

/// 裁决结果的终态字符串（journal/结果载荷用）。
fn terminal_str(outcome: &SettleOutcome) -> &'static str {
    match outcome {
        SettleOutcome::Settled(terminal) | SettleOutcome::Expired(terminal) => match terminal {
            AskTerminal::Answered => "answered",
            AskTerminal::TimedOut => "timed_out",
            AskTerminal::Cancelled => "cancelled",
            AskTerminal::Aborted => "aborted",
        },
        SettleOutcome::AlreadyAnswered => "answered",
        SettleOutcome::Unknown => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(options: &[&str], allow_free_text: bool) -> AskQuestion {
        AskQuestion {
            header: "标题".to_string(),
            question: "问题正文".to_string(),
            options: options
                .iter()
                .map(|value| AskOption {
                    value: (*value).to_string(),
                    label: (*value).to_string(),
                    description: String::new(),
                })
                .collect(),
            allow_free_text,
            multi_select: false,
            dialog: false,
        }
    }

    fn registry(wait_secs: u64, per_chat: usize, global: usize) -> AskUserRegistry {
        AskUserRegistry::new(wait_secs, per_chat, global)
    }

    fn answer(selected: &[&str], other: Option<&str>) -> AskAnswer {
        AskAnswer {
            selected: selected.iter().map(|value| (*value).to_string()).collect(),
            other: other.map(|value| value.to_string()),
        }
    }

    #[test]
    fn model_question_requests_a_dialog_without_changing_other_questions() {
        let mut input = json!({"questions": [{
            "header":"研报模型", "question":"用哪个模型看图？",
            "options":[{"value":"glm-5.3-flash","label":"GLM-5.3-Flash"}]
        }]});
        assert!(!parse_questions(&input).unwrap()[0].dialog);
        input["questions"][0]["dialog"] = json!(true);
        let parsed = parse_questions(&input).unwrap();
        assert_eq!(serde_json::to_value(&parsed[0]).unwrap()["dialog"], true);
    }

    #[test]
    fn parse_rejects_bad_shapes() {
        assert!(parse_questions(&json!({"questions": []})).is_err());
        assert!(parse_questions(&json!(
            {"questions": [{"header": "h", "question": "q", "options": [], "allowFreeText": false}]}
        ))
        .is_err(), "无选项且不允许自由文本必须拒绝");
        assert!(
            parse_questions(&json!(
                {"questions": [{"header": "h", "question": "q",
                    "options": [{"value": "a", "label": "A"}, {"value": "a", "label": "A2"}]}]}
            ))
            .is_err(),
            "重复 value 必须拒绝"
        );
        assert!(parse_questions(&json!(
            {"questions": [{"header": "", "question": "q", "options": [{"value": "a", "label": "A"}]}]}
        ))
        .is_err(), "空 header 必须拒绝");
    }

    #[test]
    fn register_enforces_caps_atomically() {
        let reg = registry(60, 1, 2);
        let (id1, _, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        assert!(reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .is_err());
        reg.resolve(&id1, "chat-1", &[answer(&["a"], None)])
            .unwrap();
        assert!(reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .is_ok());
        assert!(reg
            .register("desktop", "chat-2", vec![question(&["a"], false)])
            .is_ok());
        assert!(
            reg.register("desktop", "chat-3", vec![question(&["a"], false)])
                .is_err(),
            "全局上限"
        );
    }

    #[test]
    fn resolve_validates_and_keeps_waiter_on_error() {
        let reg = registry(60, 4, 4);
        // 保留接收端（P1-12 语义：应答成功要求 waiter 存活——接收端已死的应答
        // 无法送达模型，settle 会降级为 Aborted 而不是伪装成功）。
        let (id, rx, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a", "b"], false)])
            .unwrap();
        assert!(
            reg.resolve(&id, "chat-1", &[answer(&["zzz"], None)])
                .is_err(),
            "未知选项"
        );
        assert!(
            reg.resolve(&id, "chat-1", &[answer(&[], Some("自由文本"))])
                .is_err(),
            "不允许自由文本"
        );
        assert!(
            reg.resolve(&id, "chat-2", &[answer(&["a"], None)]).is_err(),
            "chat 归属不匹配"
        );
        assert!(
            reg.resolve(&id, "chat-1", &[answer(&[], None)]).is_err(),
            "单选必须恰一项"
        );
        assert!(
            reg.resolve(&id, "chat-1", &[answer(&["a", "b"], None)])
                .is_err(),
            "单选多选值"
        );
        // 校验失败后 waiter 仍在：正确应答仍可成功。
        assert_eq!(
            reg.resolve(&id, "chat-1", &[answer(&["b"], None)]).unwrap()["status"],
            "ok"
        );
        drop(rx);
        // 重复应答幂等。
        assert_eq!(
            reg.resolve(&id, "chat-1", &[answer(&["a"], None)]).unwrap()["status"],
            "already_answered"
        );
        // 未知 id。
        assert_eq!(
            reg.resolve("aus-none", "chat-1", &[answer(&["a"], None)])
                .unwrap()["status"],
            "unknown"
        );
    }

    #[test]
    fn timeout_then_late_resolve_reports_expired() {
        let reg = registry(60, 4, 4);
        let (id, rx, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        drop(rx);
        assert_eq!(
            reg.settle(&id, AskTerminal::TimedOut, None),
            SettleOutcome::Settled(AskTerminal::TimedOut)
        );
        assert_eq!(
            reg.resolve(&id, "chat-1", &[answer(&["a"], None)]).unwrap()["status"],
            "expired"
        );
        // 重复 settle 幂等（不重复发布语义层面的问题）。
        assert_eq!(
            reg.settle(&id, AskTerminal::TimedOut, None),
            SettleOutcome::Expired(AskTerminal::TimedOut)
        );
    }

    #[test]
    fn resolve_after_deadline_is_rejected_as_timed_out() {
        // R2-P1-01：deadline 进裁决——sleep 未触发的窗口里迟到的 resolve 不采纳。
        let reg = registry(1, 4, 4);
        let (id, rx, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let resolved = reg.resolve(&id, "chat-1", &[answer(&["a"], None)]).unwrap();
        assert_eq!(resolved["status"], "expired");
        assert_eq!(resolved["terminal"], "timed_out");
        // 接收端收不到应答（工具侧按超时收口）。
        assert!(rx.blocking_recv().is_err());
        // tombstone 终态 = TimedOut（广播与 RPC 同源）。
        assert_eq!(
            reg.settle(&id, AskTerminal::TimedOut, None),
            SettleOutcome::Expired(AskTerminal::TimedOut)
        );
    }

    #[test]
    fn concurrent_settle_single_winner() {
        let reg = Arc::new(registry(60, 4, 4));
        let (id, rx, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        let (tx, done) = std::sync::mpsc::channel();
        let reg2 = reg.clone();
        let id2 = id.clone();
        std::thread::spawn(move || {
            tx.send(reg2.settle(&id2, AskTerminal::TimedOut, None))
                .unwrap();
        });
        // 主线程立刻抢答：两条 settle 恰好一条 Settled（原子性），终态唯一。
        let _ = reg.resolve(&id, "chat-1", &[answer(&["a"], None)]);
        let outcome = done.recv().unwrap();
        let answered = reg.resolve(&id, "chat-1", &[answer(&["a"], None)]).unwrap();
        drop(rx);
        assert!(matches!(
            outcome,
            SettleOutcome::Settled(_) | SettleOutcome::AlreadyAnswered | SettleOutcome::Expired(_)
        ));
        assert!(matches!(
            answered["status"].as_str(),
            Some("ok") | Some("already_answered") | Some("expired")
        ));
        // 终态一致：winner 是 Answered → already_answered；是 TimedOut → expired。
        if answered["status"] == "ok" || answered["status"] == "already_answered" {
            assert!(
                matches!(outcome, SettleOutcome::AlreadyAnswered) || {
                    // resolve 赢了：后台 settle 看到 tombstone=Answered。
                    assert_eq!(outcome, SettleOutcome::AlreadyAnswered);
                    true
                }
            );
        }
    }

    #[test]
    fn pending_list_and_gate() {
        let reg = registry(60, 4, 4);
        let _ = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        assert_eq!(reg.pending_list()["items"].as_array().unwrap().len(), 1);
        assert!(gate("desktop", "chat-1", true).is_ok());
        // P1-11：前缀在 chat_id（群成员编排会话），非 desktop 渠道一律拒绝。
        assert!(gate("desktop", "grp-g1-member", true).is_err());
        assert!(gate("wxbot", "chat-1", true).is_err());
        assert!(gate("system", "heartbeat", true).is_err());
        assert!(gate("desktop", "chat-1", false).is_err());
    }

    #[test]
    fn answers_size_cap() {
        let reg = registry(60, 4, 4);
        let big_question = AskQuestion {
            header: "标题".to_string(),
            question: "问".to_string(),
            options: vec![],
            allow_free_text: true,
            multi_select: false,
            dialog: false,
        };
        let (id, _, _, _) = reg
            .register("desktop", "chat-1", vec![big_question])
            .unwrap();
        // 16KB 总量防御针对 IPC 直灌的超大载荷（字段级上限在 size 检查之后，此处绕过
        // 字段上限直接验证总量门）。
        let big_answer = AskAnswer {
            selected: vec![],
            other: Some("x".repeat(MAX_ANSWERS_BYTES + 1)),
        };
        let error = reg.resolve(&id, "chat-1", &[big_answer]).unwrap_err();
        assert!(error.contains("应答总大小"), "实际错误：{error}");
    }

    #[test]
    fn resolve_blocked_past_deadline_by_lock_contention_is_rejected() {
        // R3-P1-02：deadline 时刻在注册锁**内**取——另一线程长时间持有注册锁时，
        // 等锁的应答跨过截止点必须按 TimedOut 收口，不得沿用等锁前的时刻放行。
        let reg = Arc::new(registry(1, 4, 4));
        let (id, rx, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        let blocker = reg.asks.lock().expect("注册锁");
        let (tx, done) = std::sync::mpsc::channel();
        let reg2 = reg.clone();
        let id2 = id.clone();
        let worker = std::thread::spawn(move || {
            let resolved = reg2
                .resolve(&id2, "chat-1", &[answer(&["a"], None)])
                .unwrap();
            tx.send(resolved["status"].as_str().unwrap().to_string())
                .unwrap();
        });
        // 等锁期间跨过 1 秒 deadline。
        std::thread::sleep(std::time::Duration::from_millis(1200));
        drop(blocker);
        let status = done.recv().unwrap();
        worker.join().unwrap();
        assert_eq!(status, "expired", "持锁跨截止点的应答必须按超时收口");
        // 接收端收不到应答（settle 降级 TimedOut，不投递）。
        assert!(rx.blocking_recv().is_err());
        // 墓碑终态 = TimedOut（广播与 RPC 同源）。
        assert_eq!(
            reg.settle(&id, AskTerminal::TimedOut, None),
            SettleOutcome::Expired(AskTerminal::TimedOut)
        );
    }

    #[test]
    fn register_and_settle_publish_seq_aligned_with_table() {
        // R3-P1-03：表变更与 seq/广播原子对齐——register 返回时快照必已包含该条目
        //（seq ≥ 其 Pending 的 seq）；同一 ID 的事件序 Pending 先于 Settled，seq 单调。
        let reg = registry(60, 4, 4);
        let mut events = reg.subscribe();
        let (id, answer_rx, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        let pending_seq = match events.try_recv().unwrap() {
            AskUserEvent::Pending { seq, .. } => seq,
            other => panic!("首事件应为 Pending，实际 {other:?}"),
        };
        let snapshot = reg.pending_list();
        assert_eq!(snapshot["items"].as_array().unwrap().len(), 1);
        assert!(
            snapshot["seq"].as_u64().unwrap() >= pending_seq,
            "快照 seq 必须已覆盖 Pending 的 seq"
        );
        drop(answer_rx);
        reg.settle(&id, AskTerminal::TimedOut, None);
        match events.try_recv().unwrap() {
            AskUserEvent::Settled { seq, terminal, .. } => {
                assert_eq!(terminal, AskTerminal::TimedOut);
                assert!(seq > pending_seq, "Settled 的 seq 必须晚于 Pending");
            }
            other => panic!("次事件应为 Settled，实际 {other:?}"),
        }
    }

    #[test]
    fn terminal_journal_written_once_per_path() {
        // R3-P2-04：终态 journal 全生命周期单写入点——正常路径先取走守卫句柄再写
        // 一次；句柄被取走后 Drop 不补写。Drop 只在 future 中途被丢弃（句柄仍在）
        // 时补写唯一一条，且终态取墓碑的实际裁决。
        let dir = tempfile::tempdir().unwrap();
        let journal =
            rclaw_store::JournalStore::open(&rclaw_store::Layout::new(dir.path().join("agent")))
                .unwrap();
        let reg = Arc::new(registry(60, 4, 4));
        let (id, rx, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        journal
            .append("ask_user", "desktop:chat-1", &json!({"question_id": id}))
            .unwrap();
        // 正常应答路径：settle → 取走句柄 → Drop（不再写）→ 工具写唯一终态。
        reg.settle(&id, AskTerminal::Answered, Some(vec![answer(&["a"], None)]));
        let mut guard = AbortGuard {
            registry: reg.clone(),
            question_id: id.clone(),
            channel: "desktop".to_string(),
            chat_id: "chat-1".to_string(),
            record_id: None,
            cancel: None,
            journal_label: Some((journal.clone(), "desktop:chat-1".to_string())),
        };
        let handle = guard.take_journal();
        drop(guard);
        if let Some((journal, label)) = handle {
            journal
                .append(
                    "ask_user",
                    &label,
                    &json!({"question_id": id, "terminal": "answered"}),
                )
                .unwrap();
        }
        // 异常路径：future 直接被丢弃，句柄仍在 → Drop 补写唯一一条。
        let (id2, rx2, _, _) = reg
            .register("desktop", "chat-2", vec![question(&["a"], false)])
            .unwrap();
        let guard2 = AbortGuard {
            registry: reg.clone(),
            question_id: id2.clone(),
            channel: "desktop".to_string(),
            chat_id: "chat-2".to_string(),
            record_id: None,
            cancel: None,
            journal_label: Some((journal.clone(), "desktop:chat-2".to_string())),
        };
        drop(guard2);
        drop(rx);
        drop(rx2);
        let entries = journal.load("ask_user", "desktop:chat-1").unwrap();
        let terminals: Vec<&Value> = entries
            .iter()
            .map(|(_, payload)| payload)
            .filter(|payload| payload.get("terminal").is_some())
            .collect();
        assert_eq!(terminals.len(), 1, "正常路径只落一条终态：{terminals:?}");
        assert_eq!(terminals[0]["terminal"], "answered");
        let entries2 = journal.load("ask_user", "desktop:chat-2").unwrap();
        assert_eq!(entries2.len(), 1, "Drop 路径只落一条终态：{entries2:?}");
        assert_eq!(entries2[0].1["terminal"], "aborted");
    }
    #[test]
    fn settle_deadline_adjudicated_inside_lock() {
        // R4-P3-03：R3-P1-02 修复的确定性回归——直接在 settle 层持锁跨截止点。
        // 旧写法（单调钟在加锁前取）下本测试必失败：等锁 1.2s 后用旧时刻放行；
        // 新写法（锁内取钟）判 TimedOut。
        let reg = Arc::new(registry(1, 4, 4));
        let (id, rx, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        let blocker = reg.asks.lock().expect("注册锁");
        let (tx, done) = std::sync::mpsc::channel();
        let reg2 = reg.clone();
        let id2 = id.clone();
        let worker = std::thread::spawn(move || {
            let outcome = reg2.settle(
                &id2,
                AskTerminal::Answered,
                Some(vec![answer(&["a"], None)]),
            );
            tx.send(outcome).unwrap();
        });
        // 等锁期间跨过 1 秒 deadline。
        std::thread::sleep(std::time::Duration::from_millis(1200));
        drop(blocker);
        let outcome = done.recv().unwrap();
        worker.join().unwrap();
        assert_eq!(
            outcome,
            SettleOutcome::Settled(AskTerminal::TimedOut),
            "持锁跨截止点的应答必须按超时收口"
        );
        assert!(rx.blocking_recv().is_err(), "过期应答不投递");
        assert_eq!(
            reg.settle(&id, AskTerminal::TimedOut, None),
            SettleOutcome::Expired(AskTerminal::TimedOut)
        );
    }

    #[test]
    fn concurrent_register_snapshot_events_stay_aligned() {
        // R4-P3-03：P1-03 原子发布的并发不变量——任何时刻拉到的快照，其成员的
        // 注册序号必 ≤ 快照 seq（表变更与序号分配同锁）。旧写法（解锁后分配
        // seq）存在「表已含条目、快照 seq 未覆盖其注册序号」的窗口，并发读者
        // 可观测到违反。概率型守卫（窗口极小），与上面的确定性测试互补。
        let reg = Arc::new(registry(60, 32, 32));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut writers = Vec::new();
        for w in 0..4usize {
            let reg = reg.clone();
            let stop = stop.clone();
            writers.push(std::thread::spawn(move || {
                for i in 0..25 {
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let chat = format!("chat-{w}-{i}");
                    let (id, rx, _, _) = reg
                        .register("desktop", &chat, vec![question(&["a"], false)])
                        .unwrap();
                    let _ = reg.settle(&id, AskTerminal::TimedOut, None);
                    drop(rx);
                }
            }));
        }
        let reader = {
            let reg = reg.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                for _ in 0..300 {
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let snapshot = reg.pending_list();
                    let seq = snapshot["seq"].as_u64().unwrap();
                    for item in snapshot["items"].as_array().unwrap() {
                        assert!(
                            item["seq"].as_u64().unwrap() <= seq,
                            "快照成员的注册序号被快照 seq 覆盖（原子对齐不变量）"
                        );
                    }
                    std::thread::sleep(std::time::Duration::from_micros(50));
                }
            })
        };
        for writer in writers {
            writer.join().unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        reader.join().unwrap();
    }

    #[tokio::test]
    async fn question_follows_turn_ledger_even_if_goal_changed_during_inference() {
        let dir = tempfile::tempdir().unwrap();
        let journal =
            rclaw_store::JournalStore::open(&rclaw_store::Layout::new(dir.path().join("agent")))
                .unwrap();
        let key = rclaw_store::session::session_goal_key("desktop", "chat");
        journal
            .kv_set(&key, &json!({"objective":"新目标", "created_at":2}))
            .unwrap();
        let current = || current_ask_goal_scope(&journal, "desktop", "chat");
        let old = AskGoalScope {
            objective: "原目标".into(),
            created_at: 1,
            generation: 1,
        };
        assert_eq!(
            ASK_TURN_GOAL
                .scope(Some(old.clone()), async { current() })
                .await,
            Some(old)
        );
        assert_eq!(ASK_TURN_GOAL.scope(None, async { current() }).await, None);
        assert_eq!(current().unwrap().objective, "新目标");
    }

    #[test]
    fn bind_turn_record_fills_once_without_overwrite() {
        // R11-P2-01：占位会话首条消息派发时无行身份，准入写入后回填一次；
        // 已有身份不被覆盖，作用域外静默忽略。
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(scope_ask_chat_record(None, async {
            assert_eq!(current_ask_chat_record_id(), None);
            bind_turn_record_id(Some(9));
            assert_eq!(current_ask_chat_record_id(), Some(9));
            bind_turn_record_id(Some(11));
            assert_eq!(current_ask_chat_record_id(), Some(9), "已绑定不覆盖");
        }));
        bind_turn_record_id(Some(1));
        assert_eq!(current_ask_chat_record_id(), None, "作用域外不得泄漏");
        // 带身份初始化：回填 None 不覆盖。
        rt.block_on(scope_ask_chat_record(Some(7), async {
            bind_turn_record_id(None);
            assert_eq!(current_ask_chat_record_id(), Some(7));
        }));
    }

    #[test]
    fn cancelled_branch_recovers_answer_that_won_the_race() {
        // R11-P2-02：select 选中取消分支后、settle 前并发应答抢先——取消分支
        // 必须按实际裁决返回已投递的答案，而不是无条件 timeout。
        let reg = registry(60, 4, 8);
        let (id, _rx, _, _) = reg
            .register("desktop", "chat-1", vec![question(&["a"], false)])
            .unwrap();
        reg.resolve(&id, "chat-1", &[answer(&["a"], None)]).unwrap();
        let value = settle_cancelled(&reg, &id);
        assert_eq!(value["status"], "answered", "{value}");
        assert_eq!(value["answers"][0]["selected"][0], "a", "{value}");
        // 取消真正胜出：返回取消结果（与广播终态一致）。
        let (id2, _rx2, _, _) = reg
            .register("desktop", "chat-2", vec![question(&["a"], false)])
            .unwrap();
        let value = settle_cancelled(&reg, &id2);
        assert_eq!(value["status"], "timeout", "{value}");
        assert_eq!(value["terminal"], "cancelled", "{value}");
    }

    #[test]
    fn resolve_binds_chat_record_generation() {
        // R11-P2-01：注册项带行身份时，缺身份/不同身份一律拒绝（同键新会话
        // 不能应答旧 waiter）；正确身份照常送达。
        let reg = registry(60, 4, 8);
        let (id, _rx, _, _) = reg
            .register_with_record(
                "desktop",
                "chat-gen",
                Some(7),
                vec![question(&["a"], false)],
            )
            .unwrap();
        assert!(
            reg.resolve_with_record(&id, "chat-gen", Some(8), &[answer(&["a"], None)])
                .is_err(),
            "新代行身份不得应答旧代提问"
        );
        assert!(
            reg.resolve_with_record(&id, "chat-gen", None, &[answer(&["a"], None)])
                .is_err(),
            "缺行身份按不可核验处理（fail-closed）"
        );
        // 失败不摘 waiter：正确身份仍可应答。
        let ok = reg
            .resolve_with_record(&id, "chat-gen", Some(7), &[answer(&["a"], None)])
            .unwrap();
        assert_eq!(ok["status"], "ok", "{ok}");
    }

    #[test]
    fn pending_events_and_snapshot_carry_record_id() {
        // R11-P2-01：事件与快照都必须携带行身份，UI 才能在重载后排除旧代。
        let reg = registry(60, 4, 8);
        let mut events = reg.subscribe();
        let (id, _rx, _, _) = reg
            .register_with_record(
                "desktop",
                "chat-rec",
                Some(42),
                vec![question(&["a"], false)],
            )
            .unwrap();
        match events.try_recv().expect("Pending 事件") {
            AskUserEvent::Pending { record_id, .. } => assert_eq!(record_id, Some(42)),
            other => panic!("期望 Pending，实际 {other:?}"),
        }
        let snapshot = reg.pending_list();
        let item = &snapshot["items"][0];
        assert_eq!(item["question_id"], id.as_str());
        assert_eq!(item["record_id"], 42);
        // 无行身份路径（None）也如实携带 null（UI 退回墙钟/序号防线）。
        let (_id2, _rx2, _, _) = reg
            .register("desktop", "chat-none", vec![question(&["a"], false)])
            .unwrap();
        let snapshot = reg.pending_list();
        let item = snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["chat_id"] == "chat-none")
            .unwrap();
        assert!(item["record_id"].is_null());
    }
}
