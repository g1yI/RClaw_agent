//! Session 持久化（`agent/state.sqlite`）。
//!
//! 会话消息、rewind 文件 checkpoint 与 usage 锚点都落在同一个 SQLite 库里，忠实保留
//! 全部「正确性红线」：
//! - 按 `channel + chat_id` 隔离（`session` 表唯一键，防串档）；
//! - 结构化字段（reasoning_content / tool_calls / tool_call_id）随 `Message` 的 serde JSON
//!   整体入列，满足 DeepSeek 思考模式「跨轮完整回传」要求；
//! - `append_tool_chain` 把 assistant(tool_calls) + tool_result 两条记录放进**同一个事务**，
//!   要么都进去、要么都不进（SQLite 事务是真正的崩溃原子，比旧 JSONL 的单次 write_all 更强）；
//!   需要时 rewind checkpoint 也同事务提交，杜绝「文件已改、链已落、checkpoint 丢」；
//! - 加载时仍做全历史工具链一致性修复（`repair_tool_chains`）与开头孤儿裁剪；
//! - **压缩非破坏**（参考 ZCode）：不删旧消息，只追加一条 compaction boundary 行
//!   （`meta.compaction = {head_until, tail_from}`），加载时按最后一个 boundary 拼出
//!   provider 可见的「活动视图」：`head ++ [boundary] ++ kept ++ after`。完整 transcript
//!   永远保留（`load_transcript` / `/export` / 搜索 / 交接可见）。
//!
//! 每条消息有稳定身份 `message.id`（= `Message::id`，全局单调递增）。所有「定位某条消息」的
//! 逻辑（压缩锚点、usage 锚点、rewind 分组）一律按 id。

use std::collections::HashMap;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Row};

use rclaw_core::{ContentBlock, Message, Role};

/// transcript 行：消息 + compaction boundary 的 meta 原文（R6 P1-02 checked 读取）。
type TranscriptRow = (Message, Option<String>);

/// 检查点行号、路径、写入后哈希、锚点消息号、渠道、会话和会话记录号。
pub type CheckpointScanRow = (
    i64,
    String,
    Option<String>,
    Option<i64>,
    String,
    String,
    i64,
);
/// 消息行号、消息 JSON、渠道、会话和会话记录号。
pub type AssistantScanRow = (i64, String, String, String, i64);

use crate::db::{now_ms, Db};
use crate::fs::Layout;
use crate::journal::JournalStore;
use crate::{Result, StoreError};

/// 会话存储：围绕 `agent/state.sqlite` 的会话 / 消息 / checkpoint / 锚点操作。
#[derive(Debug, Clone)]
pub struct SessionStore {
    db: Db,
    layout: Layout,
}

/// 兼容别名：R9 #53 跨工作者契约里写作 `&Store`，实际即 [`SessionStore`]。
pub type Store = SessionStore;

/// [`SessionStore::preview_compaction_view`] 的结果：同一 boundary 视图的两种读法。
#[derive(Debug, Clone)]
pub struct CompactionPreview {
    /// 对应 `load_active`：parse → 去头部孤儿载体 → 工具链修复（开启压缩时环形读这个）。
    pub active: Vec<Message>,
    /// 对应 `load_history`：先按条数/字节裁剪再修复（关闭压缩时环形读这个形态）。
    pub trimmed: Vec<Message>,
}

/// [`SessionStore::append_compaction_guarded`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionAppend {
    /// 已写入 boundary 行（返回行 id）。
    Inserted(i64),
    /// 写事务内发现已取消（一行都没写）。
    Cancelled,
    /// 水位变化（摘要计划之后有新的行写入），本次放弃、一行没写。
    Superseded,
    /// 会话行在落库前已被删除（或同键重建，行主键已变）：一行都没写。
    SessionMissing,
}

/// 会话身份 + 消息水位：`/compact` 的计划快照与落库守卫共用。
///
/// `row_id` 区分「同键删除后重建」——只比消息水位的话，重建后的首条消息看起来就像
/// 普通的新消息写入，会把「会话已被替换」误报成「有新消息，请重试」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionWatermark {
    /// `session.id`（行主键）。
    pub row_id: i64,
    /// `MAX(message.id)`（只算本会话）。
    pub max_message_id: i64,
    /// `COUNT(*)`（只算本会话）。
    pub message_count: i64,
    /// 会话来源版本（`session.source_version`）：`has_web_origin` 每次写入都自增。
    /// 与消息水位同一读快照，`/compact` 落库时用它识别「只改来源标记」的变化。
    pub source_version: i64,
}

/// 会话列表条目（桌面版多会话管理 / `/export all` / 交接）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// `session.id`（行主键）：删除/重建同一 chat_id 时会变化，用于操作前置校验。
    pub row_id: i64,
    /// 本机最新未读终局的消息行 id，分叉和同步不继承。
    pub unread_reply_id: Option<i64>,
    pub channel: String,
    pub chat_id: String,
    pub archived: bool,
    /// Unix 毫秒。
    pub created_at: i64,
    /// Unix 毫秒；每次追加消息时刷新。
    pub updated_at: i64,
    pub message_count: u32,
}

/// [`SessionStore::fork_session`] 的产物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFork {
    pub new_chat_id: String,
    /// 复制进新会话的消息条数（活动视图前缀，含作为普通行保留的摘要正文）。
    pub copied: usize,
    /// 分叉锚点（源会话的 message id；新分支包含它及之前的全部可见消息）。
    pub anchor_message_id: i64,
}

/// 会话血缘（kv `session-fork/<channel>/<chat_id>` 的解码形态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkLineage {
    pub parent_chat_id: String,
    pub anchor_message_id: i64,
}

/// fork 血缘的 kv 键。
fn fork_lineage_key(channel: &str, chat_id: &str) -> String {
    format!("session-fork/{channel}/{chat_id}")
}

/// 会话目标（/goal）的 kv 键。规则单一事实源在此：runtime 的 goal 读写与 store 的
/// 会话删除 / 全清级联清理用同一规则。
pub fn session_goal_key(channel: &str, chat_id: &str) -> String {
    format!("session-goal/{channel}/{chat_id}")
}

/// 会话目标的本地单调代次键（不参与多端同步）。目标值形状保持
/// `{objective, created_at}`（同步协议按对象整体比较），同目标同毫秒重设靠这个
/// 本地代次区分：旧轮次/旧快照看到的是旧代次，不能拿旧汇报去审新目标。
pub fn session_goal_generation_key(channel: &str, chat_id: &str) -> String {
    format!("session-goal-gen/{channel}/{chat_id}")
}

pub fn session_goal_pause_key(channel: &str, chat_id: &str) -> String {
    format!("session-goal-pause/{channel}/{chat_id}")
}

/// Last verified stage, scoped to the local session record and goal generation.
pub fn session_goal_checkpoint_key(channel: &str, chat_id: &str) -> String {
    format!("session-goal-checkpoint/{channel}/{chat_id}")
}

/// 会话目标的「每阶段等待确认」持久要求（绑定目标快照，随目标/会话生命周期清理）。
pub fn session_goal_confirm_key(channel: &str, chat_id: &str) -> String {
    format!("session-goal-confirm/{channel}/{chat_id}")
}

/// 会话目标的未完成后台执行身份账本（含完整目标快照与执行身份，codex R7 #36）。
/// 与目标键同一生命周期：随会话删除 / 全清一并清理，chat_id 复用时不得让旧执行
/// 身份挂到新会话上。runtime 的 pending 账本读写用同一规则。
pub fn session_goal_pending_key(channel: &str, chat_id: &str) -> String {
    format!("session-goal-pending/{channel}/{chat_id}")
}

/// 会话目标待办账本的「持久化不确定」标记（codex R7 #30）：上一次账本写入失败
/// 时落此标记，读取端据此把账本视为【状态未知】而不是【空】，阻塞自动推进；
/// 下一次成功写入时清除。与账本键同一生命周期（随会话删除 / 全清清理）。
pub fn session_goal_pending_uncertain_key(channel: &str, chat_id: &str) -> String {
    format!("session-goal-pending-uncertain/{channel}/{chat_id}")
}

/// 会话独立模型选择的 kv 键（`{"model": "...", "effort": "..."}`）。
pub fn session_model_key(channel: &str, chat_id: &str) -> String {
    format!("session-model/{channel}/{chat_id}")
}

/// 会话置顶的 kv 键。与 `session-title/…` 同一模式：在库里才能随会话同步，
/// 随会话删除 / 全清一并清理。
pub fn session_pin_key(channel: &str, chat_id: &str) -> String {
    format!("session-pin/{channel}/{chat_id}")
}

/// 会话置顶的「显式操作待登记」标记（值 = `{"v":bool,"w":wall,"c":counter,"at":ms}`，
/// 带动作值与动作发生时的逻辑时钟 / 墙钟）。chat_pin 写入；同步属性基线修复（升级
/// 场景）消费并清掉——没有它，基线修复会把扫描前刚写的置顶当旧版残留纠正掉。随
/// 会话删除 / 全清一并清理。
pub fn session_pin_pending_key(channel: &str, chat_id: &str) -> String {
    format!("session-pin-pending/{channel}/{chat_id}")
}

/// artifact 目录的会话键（与 runtime `turn::artifact` 同一规则，单一事实源在此）：
/// `[A-Za-z0-9._-]` 之外替换成 `_`（防 chat_id 里的路径分隔符逃出目录），取前 46 字符
/// 后拼 `-` + 完整原始键的 FNV-1a 64 位摘要（16 hex，总长 ≤63）——纯截断会把只差尾部
/// 的两个长会话 id 合并进同一目录，删其一就端掉另一家的落盘产物；摘要保证不同会话
/// 必不同键。子代理等无源会话场景由调用方传 `chat_id = ""`（归档为 `subagent-<channel>`）。
pub fn artifact_chat_key(channel: &str, chat_id: &str) -> String {
    let raw = if chat_id.is_empty() {
        format!("subagent-{channel}")
    } else {
        format!("{channel}-{chat_id}")
    };
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    // FNV-1a 64：无依赖、跨版本稳定（std 的 DefaultHasher 不保证跨版本一致，
    // 磁盘键要的是「同一输入永远同一输出」）。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in raw.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut key = String::with_capacity(64);
    key.extend(sanitized.chars().take(46));
    key.push('-');
    key.push_str(&format!("{hash:016x}"));
    key
}

/// 目录名是否形如 [`artifact_chat_key`] 的产物（`<1..=46 个 [A-Za-z0-9._-]>-<16 hex>`）。
/// 全清时只删这种目录，用户放进 `artifacts/` 的别的东西不碰。
fn is_artifact_chat_dir_name(name: &str) -> bool {
    let Some((head, hash)) = name.rsplit_once('-') else {
        return false;
    };
    let head_len = head.chars().count();
    (1..=46).contains(&head_len)
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && hash.len() == 16
        && hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// 把某会话的 artifact 目录原子改名到一个唯一墓碑名，返回墓碑路径。
/// 删除事务提交前先移走旧目录；之后即使同键恢复写入新目录，也不会被旧删除清掉。
/// 删除某会话的 artifact 目录（工具结果落盘句柄的实体；内部删除/全清时清理）。
/// best-effort：目录不存在视为成功，删除失败只告警。
fn remove_artifact_dir(layout: &crate::fs::Layout, channel: &str, chat_id: &str) {
    let dir = layout
        .base
        .join("artifacts")
        .join(artifact_chat_key(channel, chat_id));
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!("artifact 目录清理失败（{}）: {error}", dir.display());
        }
    }
}

/// 活动 / 归档会话计数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionStats {
    pub active: u32,
    pub archived: u32,
}

/// rewind 文件 checkpoint 的元数据行（不含 `before` 正文；列表 / 校验链用）。
///
/// `before` 单条可达 2MB 且 checkpoint 从不清理，列最近分组或做 hash 校验链时不该把全部
/// 正文读进内存——回滚集真正需要的正文另按行 id 范围读取（[`SessionStore::load_file_checkpoints_from`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCheckpointMeta {
    pub id: i64,
    pub group_id: i64,
    pub path: String,
    pub before_hash: Option<String>,
    pub after_hash: Option<String>,
    pub is_rewind: bool,
    /// 同事务 tool_result 消息行 id（v2；旧行 / 重锚标记为 None）。
    pub anchor_message_id: Option<i64>,
}

/// rewind 文件 checkpoint 记录（一条 = 某次工具写入前后的单个文件快照）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCheckpointRecord {
    /// 行 id（插入时分配；写入时忽略）。行 id 序即时间序，回滚集按它切分。
    pub id: i64,
    /// rewind 分组 id（纳秒单调；`/rewind <id>` 的输入；同一轮内一组工具写入共享）。
    pub group_id: i64,
    pub path: String,
    /// 写入前内容；`None` = 写入前不存在（回滚即删除）。
    pub before: Option<String>,
    /// 写入前内容 sha256 hex；`None` = 写入前不存在。
    pub before_hash: Option<String>,
    /// 写入后内容 sha256 hex；`None` = 写入后不存在（delete）。
    pub after_hash: Option<String>,
    /// `/rewind` 自身写下的「重锚」标记（不参与回滚集，只刷新最新 hash）。
    pub is_rewind: bool,
    /// 与本 checkpoint 同事务写入的 tool_result 消息行 id（v2 起）；`None` = 旧数据
    /// （迁移前行）或独立落库路径（cron / 取消清理的 flush、rewind 重锚标记）。
    /// 「fork + 文件回滚到锚点」按它判定 checkpoint 属于哪条消息之后。
    pub anchor_message_id: Option<i64>,
}

/// 工具调用侧表记录（`tool_call_meta.meta` 列的 JSON 形态；一条 = 一次 tool_use）。
///
/// 只放 `ToolUse` / `ToolResult` 块里没有、执行期才知道的事实：归属 Skill、起止、成败。
/// 入参与结果正文不复制——它们在消息行里，展开面板按需读
/// （[`SessionStore::load_tool_chain_detail`]）。字段全部 `default`：旧行 / 字段增减
/// 都能解出，不让面板因一条坏 meta 整体失败。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolCallMetaRecord {
    /// 配对 `ToolUse.id`（同一 assistant 行内唯一）。
    pub tool_use_id: String,
    /// 归属 Skill：Manifest 专用入口工具所属的 skill，或 `read` 命中 SKILL.md 时激活的
    /// skill；普通内置工具为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    /// 开始执行时刻（unix 毫秒）；并行批次里各条各自计时。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<i64>,
    /// 执行耗时（毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 结果是否为错误（与同链 `ToolResult.is_error` 一致；列表级状态徽标不必读载体行）。
    #[serde(default)]
    pub is_error: bool,
    /// 调用没有执行完：turn 被取消时链以 aborted 占位结果闭合（`is_error` 同为 true）。
    /// 面板据此显示「已中断」而不是「失败」。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub aborted: bool,
}

impl ToolCallMetaRecord {
    /// 取消中断的调用：没有耗时 / skill，仅标记 aborted + is_error（与占位结果一致）。
    pub fn aborted(tool_use_id: impl Into<String>) -> Self {
        Self {
            tool_use_id: tool_use_id.into(),
            is_error: true,
            aborted: true,
            ..Self::default()
        }
    }

    /// 按结果载体的 `ToolResult` 块生成最简记录（只有成败；熔断合成结果等没有执行期
    /// 计时的链用它，列表级徽标才不会把错误显示成完成）。
    pub fn from_result_blocks(blocks: &[ContentBlock]) -> Vec<Self> {
        blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => Some(Self {
                    tool_use_id: tool_use_id.clone(),
                    is_error: *is_error,
                    ..Self::default()
                }),
                _ => None,
            })
            .collect()
    }
}

/// 消息的模型元数据：这条回复由哪个模型产出（`message_model_meta` 侧表）。
///
/// 轮收尾才知道的事实（provider 快照 + 思考档位 + 是否用过联网搜索），消息行与
/// `Message` 本身不携带。写失败只降级（面板不显示模型信息），不影响消息本身。
/// 消息落库失败的待重试载荷（状态库私有表运行时数据）。
#[derive(Debug, Clone)]
pub struct PendingCommitRecord {
    pub commit_key: String,
    pub channel: String,
    pub chat_id: String,
    pub role: String,
    pub message: Message,
    pub payload_sha256: String,
    pub record_id: Option<i64>,
    pub require_absent: bool,
    pub tail_message_id: i64,
    pub meta_kind: Option<String>,
    pub model_meta: Option<ModelMetaRecord>,
    pub reason: String,
    pub created_at: i64,
    /// 抓取时的会话删除代次（delete_session_tx 递增）。
    pub clear_epoch: i64,
    /// 抓取时的全局全清代次（clear_all_sessions 递增）。
    pub clear_generation: i64,
    /// 最终聚合回复成功落库时需要隐藏的阶段进展行 id（与聚合行同事务提交，
    /// 使崩溃/重试后阶段正文不会与聚合回复重复出现）。
    pub stage_row_ids: Vec<i64>,
    /// 已核验的生产者事实（codex R9 #19，跨文件契约字段）：重试落库时只把这些
    /// 持久化事实交给 `bind_final_message_document_origins_matching`，同内容替换
    /// 不再继承旧生产者的文档来源。JSON 形态（Vec<DocumentProducerFact> 的
    /// serde 值），旧载荷为 None。
    pub document_producer_facts: Option<serde_json::Value>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PendingCommitPayload {
    message: Message,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stage_row_ids: Vec<i64>,
    /// codex R9 #19：已核验生产者事实（旧载荷缺省 None，fail closed 不绑定）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    document_producer_facts: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelMetaRecord {
    /// 旧消息没有用量，不能用当前模型回填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::usage::TurnUsage>,
    /// provider 配置名（如 `deepseek`）；免费网页模型 = 厂商 id。
    #[serde(default)]
    pub provider: String,
    /// 模型名（付费 = provider 默认模型；免费网页 = 目录展示名）。
    pub model: String,
    /// 思考档位（`low` / `high` / `max`…）；None = 未显式配置（服务端默认）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// 本轮是否调用过联网搜索（付费 = `web_search` 工具被执行；免费 = 会话开关开着）。
    #[serde(default)]
    pub web_search: bool,
}

/// 单条工具结果（展开面板用；从 tool_result 载体行的 `ToolResult` 块投影）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResultDetail {
    pub tool_use_id: String,
    pub content: String,
    pub is_error: bool,
}

/// 一条 assistant(tool_calls) 行对应的工具链详情（桌面 / 安卓「工具调用展开观察」）。
///
/// 事实源全在库里：入参 = assistant 行的 `ToolUse` 块；结果 = 紧随其后的 tool_result 载体
/// 行；skill / 耗时 / 成败 = `tool_call_meta`；文件写入前内容 = 锚在载体行上的
/// `file_checkpoint`（write / edit 的新旧对照）。重启 / 重装（库文件仍在）后同样可得。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolChainDetail {
    /// assistant(tool_calls) 行本身（含完整 `ToolUse` 入参）。
    pub assistant: Message,
    /// 载体行里的结果（按块顺序）；载体缺失（fork 以 tool_use 行为锚、链写入中断）时为空。
    pub results: Vec<ToolResultDetail>,
    pub metas: Vec<ToolCallMetaRecord>,
    /// 本链写入的文件 checkpoint（含 `before` 正文），按行 id 升序。
    pub checkpoints: Vec<FileCheckpointRecord>,
}

/// usage 锚点：某条消息（`anchor_message_id`）处 provider 回报的真实 prompt token 总数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageAnchorRecord {
    pub total_tokens: usize,
    pub anchor_message_id: i64,
}

/// `search_messages` 的粗筛结果行（精确计分由调用方完成）。
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRow {
    pub channel: String,
    pub chat_id: String,
    pub archived: bool,
    pub message: Message,
}

/// 会话历史快照：尾部可回放窗口 + 行级游标（前端增量续读的起点）。
///
/// 游标 = 读取时该会话的最大消息行 id（与窗口同一读快照，不含窗口裁掉的更早行——
/// 那些行 id < 游标，永远不会被增量重放，视为已消费的「窗口外历史」）。
#[derive(Debug, Clone, PartialEq)]
pub struct ChatSnapshot {
    pub messages: Vec<Message>,
    pub cursor: i64,
    /// 窗口是否裁掉了更早的行（与 `has_older` 同值；保留字段名兼容旧调用方）。
    pub truncated: bool,
    /// 本页最早一条消息的行 id：向更早翻页时作为 `before_id` 传入。
    pub oldest_id: i64,
    /// 是否存在更早的可回放行（多读一行/存在性查询确认，不再把「恰好取满」误报为有）。
    pub has_older: bool,
    /// 读取时会话行主键（`session.id`）：前端旧页请求用它校验会话代次。
    pub record_id: Option<i64>,
    /// 初始快照时刻【完整】被聚合回复吸收隐藏的阶段行 id（与快照同一读快照计算，
    /// codex R10 #64）：前端据此初始化抑制集合——聚合行在首个增量之前消失时，
    /// 后续增量不再给出「曾被隐藏」的差集，没有这份初始集合，被释放的阶段行
    /// 就永远不会被重新取回。
    pub suppressed_stage_ids: Vec<i64>,
}

/// 向前翻页结果：更早的一页消息（升序）+ 本页下界 + 是否还有更早 + 会话代次。
#[derive(Debug, Clone, PartialEq)]
pub struct ChatPage {
    pub messages: Vec<Message>,
    pub oldest_id: i64,
    pub has_older: bool,
    pub record_id: Option<i64>,
}

/// 跨会话引用只传正文，不能把原始 Message 的思考、工具参数等交给引用选择器。
#[derive(Debug, serde::Serialize)]
pub struct ChatReferenceEntry {
    pub id: i64,
    pub ts: i64,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, serde::Serialize)]
pub struct ChatReferencePage {
    pub record_id: i64,
    pub entries: Vec<ChatReferenceEntry>,
    /// 扫描到的最旧行，包含过滤掉的行，空页也能继续翻。
    pub oldest_id: i64,
    pub has_older: bool,
}

/// 会话历史行级增量：`after_id` 之后新落库的可回放行 + 消费游标。
///
/// 游标语义保证「id ≤ cursor 的行要么在本批、要么被过滤器明确消费、要么在更早的
/// 批次里」：批满 `limit` 条时游标 = 本批最后一行的 id（后面可能还有，`more` 提示
/// 调用方续拉）；不满时游标 = 该会话当时的最大行 id（一次性消费到头，含被过滤器
/// 筛掉的行）。rclaw 的消息行只追加不更新，增量天然只有 appended 一种，无需
/// upsert / tombstone（zcode 协议层的三事件在这里塌缩成一个「按游标续读」）。
#[derive(Debug, Clone, PartialEq)]
pub struct ChatDelta {
    pub messages: Vec<Message>,
    pub cursor: i64,
    pub more: bool,
    pub record_id: Option<i64>,
    /// 已被聚合回复吸收并隐藏的阶段进展行 id（前端据此从已装转录中撤回）。
    pub suppressed_ids: Vec<i64>,
}

/// compaction boundary 元数据（`message.meta` 列的 JSON 形态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompactionMeta {
    head_until: Option<i64>,
    tail_from: i64,
}

impl CompactionMeta {
    fn to_json(self) -> String {
        serde_json::json!({
            "compaction": { "head_until": self.head_until, "tail_from": self.tail_from }
        })
        .to_string()
    }

    fn parse(raw: &str) -> Option<CompactionMeta> {
        let value: serde_json::Value = serde_json::from_str(raw).ok()?;
        let c = value.get("compaction")?;
        Some(CompactionMeta {
            head_until: c.get("head_until").and_then(|v| v.as_i64()),
            tail_from: c.get("tail_from")?.as_i64()?,
        })
    }
}

/// 附件副本引用（持久记录回查结果）：副本叶名、sha256 与字节数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentCopyRef {
    pub file_name: String,
    pub sha256: String,
    pub size: u64,
}

/// 按消息行 id 取回「已释放抑制」的目标阶段行（codex R9 #53）：首屏/旧页/增量在
/// SQL 层就把当时仍被抑制的阶段行过滤掉了，前端也拿不到这些行；聚合行失效导致
/// 抑制集合收缩时，仅靠游标增量无法追回这些已越过的行。这里按 id 精确回查——
/// 只返回属于 `session_row_id`、当前确实可回放（即不再被有效抑制）、且仍带有
/// goal_stage 出处的 assistant 行，与 [`ChatDelta::messages`] 的 `Message` 行
/// 结构完全同构（可 serde 序列化）。会话已删除/重建时旧行随级联消失，自然返回空。
pub fn fetch_stage_rows_by_ids(
    store: &SessionStore,
    session_row_id: i64,
    stage_row_ids: &[i64],
) -> Result<Vec<Message>> {
    if session_row_id <= 0 || stage_row_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids: Vec<i64> = stage_row_ids.iter().copied().filter(|id| *id > 0).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    store.db.with(|conn| {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT id, data FROM message WHERE session_id = ?1 AND id = ?2 \
             AND {REPLAYABLE_FILTER_SQL} \
             AND EXISTS (SELECT 1 FROM message_meta mm WHERE mm.message_id = message.id \
               AND mm.session_id = message.session_id AND mm.source = 'internal' \
               AND mm.summary_provenance = 'goal_stage')"
        ))?;
        let mut out = Vec::new();
        for id in ids {
            let row = stmt
                .query_row(params![session_row_id, id], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .optional()?;
            if let Some((message_id, data)) = row {
                if let Some(message) = parse_message(message_id, &data) {
                    out.push(message);
                }
            }
        }
        out.sort_by_key(|message| message.id);
        Ok(out)
    })
}

/// 当前会话行主键（共享库连接的 journal 门面用，codex R9 #43）：会话删除后返回
/// `Ok(None)`，读库失败返回 `Err`（调用方必须区分「已删除」与「暂时读不到」，不能
/// 把读失败当成删除后清空内存状态）。
pub fn journal_session_row_id(
    journal: &JournalStore,
    channel: &str,
    chat_id: &str,
) -> Result<Option<i64>> {
    journal.db().with(|conn| {
        Ok(conn
            .query_row(
                "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                params![channel, chat_id],
                |row| row.get(0),
            )
            .optional()?)
    })
}

impl SessionStore {
    /// 打开（必要时创建）`layout.db_file`。生产装配必须用本方法并处理错误。
    pub fn open(layout: Layout) -> Result<Self> {
        let db = Db::open(&layout.db_file)?;
        Ok(SessionStore { db, layout })
    }

    /// 测试 / 原型便捷构造：打开失败直接 panic。生产路径请用 [`Self::open`]。
    pub fn new(layout: Layout) -> Self {
        let path = layout.db_file.clone();
        Self::open(layout).unwrap_or_else(|e| panic!("打开状态库失败（{}）: {e}", path.display()))
    }

    /// 由已打开的库构造（与 [`JournalStore`] 共享同一连接）。
    pub fn from_db(db: Db, layout: Layout) -> Self {
        SessionStore { db, layout }
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// 共享同一连接的 journal / kv 门面。
    pub fn journal(&self) -> JournalStore {
        JournalStore::from_db(self.db.clone())
    }

    /// 行主键守卫的 kv 写入：同一写事务里先核验会话行主键（同键删除重建 /
    /// 行换代 → 拒绝），再写 kv。`/goal <文本>` 的目标写入用它——入口核验
    /// 与提交之间的「删除 + 同键导入」让写入被拒，旧命令不会落到重建行的
    /// 目标位上。返回是否写入。
    pub fn kv_set_goal_guarded(
        &self,
        channel: &str,
        chat_id: &str,
        expected_row: i64,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<bool> {
        self.db.transaction(|tx| {
            let Some(sid) = session_id(tx, channel, chat_id)? else {
                return Ok(false);
            };
            if sid != expected_row {
                return Ok(false);
            }
            self.journal().kv_set_tx(tx, key, value)?;
            Ok(true)
        })
    }

    /// 行主键守卫的 kv 删除（同 [`Self::kv_set_goal_guarded`]）。返回是否
    /// 删除（会话不在 / 行换代 → false；键本不存在也算删除成功——幂等）。
    pub fn kv_delete_goal_guarded(
        &self,
        channel: &str,
        chat_id: &str,
        expected_row: i64,
        key: &str,
    ) -> Result<bool> {
        self.db.transaction(|tx| {
            let Some(sid) = session_id(tx, channel, chat_id)? else {
                return Ok(false);
            };
            if sid != expected_row {
                return Ok(false);
            }
            self.journal().kv_delete_tx(tx, key)?;
            Ok(true)
        })
    }

    /// 底层库句柄（桌面版统计等需要直接查询时使用）。
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// 侧栏项目分组门面（与本体共享同一连接；docs/projects-sidebar-design.md）。
    pub fn projects(&self) -> crate::project::ProjectStore {
        crate::project::ProjectStore::new(self.db.clone())
    }

    /// 内置文档浏览器索引门面（与本体共享同一连接；docs/document-browser-design.md）。
    pub fn documents(&self) -> crate::document::DocumentStore {
        crate::document::DocumentStore::new(self.db.clone())
    }

    // ---------------------------------------------------------------------
    // 写入
    // ---------------------------------------------------------------------

    /// 追加一条消息，返回分配的 `message.id`。若 `ts` 为 0，自动盖当前时间戳。
    pub fn append(&self, channel: &str, chat_id: &str, message: &Message) -> Result<i64> {
        self.db.transaction(|tx| {
            let sid = ensure_session(tx, channel, chat_id)?;
            record_attachment_owners(tx, sid, message)?;
            insert_message(tx, sid, message, None)
        })
    }

    /// 保存一条受保护的「未保存」待重试载荷（状态库私有表，工具/文件面板不可写）。
    ///
    /// 写入在同一事务内核验原会话记录与清空代次：失败重试登记与「清空/删除会话」
    /// 竞争时，迟到的写回会被拒绝，不会在清理之后把可恢复载荷重新插回私有表。
    pub fn save_pending_commit(&self, record: &PendingCommitRecord) -> Result<()> {
        let payload = serde_json::to_string(&PendingCommitPayload {
            message: record.message.clone(),
            stage_row_ids: record.stage_row_ids.clone(),
            document_producer_facts: record.document_producer_facts.clone(),
        })?;
        let digest = crate::document::sha256_hex(payload.as_bytes());
        let model_json = match &record.model_meta {
            Some(model) => Some(serde_json::to_string(model)?),
            None => None,
        };
        if record.record_id.is_none() && !record.require_absent {
            return Err(StoreError::Other(
                "未保存消息缺少会话身份条件，不能登记重试".into(),
            ));
        }
        self.db.transaction(|tx| {
            let current_epoch = raw::commit_epoch_get_tx(tx, &record.channel, &record.chat_id)?;
            let current_generation = raw::pending_clear_generation_get_tx(tx)?;
            if current_epoch != record.clear_epoch || current_generation != record.clear_generation {
                return Err(StoreError::Other(
                    "会话已清空或删除，未保存消息不再登记重试".into(),
                ));
            }
            let current_record = session_id(tx, &record.channel, &record.chat_id)?;
            if let Some(expected) = record.record_id {
                if current_record != Some(expected) {
                    return Err(StoreError::Other(
                        "会话记录已变化，未保存消息不再登记重试".into(),
                    ));
                }
            } else if record.require_absent && current_record.is_some() {
                return Err(StoreError::Other(
                    "会话记录已变化，未保存消息不再登记重试".into(),
                ));
            }
            tx.execute(
                "INSERT INTO pending_commit(commit_key, channel, chat_id, role, payload, \
                 payload_sha256, record_id, require_absent, tail_message_id, meta_kind, \
                 model_meta, reason, created_at, clear_epoch, clear_generation) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15) \
                 ON CONFLICT(commit_key) DO UPDATE SET channel = excluded.channel, \
                 chat_id = excluded.chat_id, role = excluded.role, payload = excluded.payload, \
                 payload_sha256 = excluded.payload_sha256, record_id = excluded.record_id, \
                 require_absent = excluded.require_absent, tail_message_id = excluded.tail_message_id, \
                 meta_kind = excluded.meta_kind, model_meta = excluded.model_meta, \
                 reason = excluded.reason, clear_epoch = excluded.clear_epoch, \
                 clear_generation = excluded.clear_generation",
                params![
                    record.commit_key,
                    record.channel,
                    record.chat_id,
                    record.role,
                    payload,
                    digest,
                    record.record_id,
                    record.require_absent as i64,
                    record.tail_message_id,
                    record.meta_kind,
                    model_json,
                    record.reason,
                    record.created_at,
                    record.clear_epoch,
                    record.clear_generation
                ],
            )?;
            Ok(())
        })
    }

    /// 读取待重试载荷（校验载荷摘要与角色；不暴露给工作区文件系统）。
    pub fn load_pending_commit(&self, commit_key: &str) -> Result<Option<PendingCommitRecord>> {
        self.db.with(|conn| {
            let row = conn
                .query_row(
                    "SELECT channel, chat_id, role, payload, payload_sha256, record_id, \
                            require_absent, tail_message_id, meta_kind, model_meta, reason, created_at, \
                            clear_epoch, clear_generation \
                     FROM pending_commit WHERE commit_key = ?1",
                    params![commit_key],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, Option<i64>>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                            row.get::<_, Option<String>>(8)?,
                            row.get::<_, Option<String>>(9)?,
                            row.get::<_, String>(10)?,
                            row.get::<_, i64>(11)?,
                            row.get::<_, i64>(12)?,
                            row.get::<_, i64>(13)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                channel,
                chat_id,
                role,
                payload,
                payload_sha256,
                record_id,
                require_absent,
                tail_message_id,
                meta_kind,
                model_meta,
                reason,
                created_at,
                clear_epoch,
                clear_generation,
            )) = row
            else {
                return Ok(None);
            };
            if crate::document::sha256_hex(payload.as_bytes()) != payload_sha256 {
                return Err(StoreError::Other("待重试载荷摘要不匹配".into()));
            }
            let (message, stage_row_ids, document_producer_facts): (
                Message,
                Vec<i64>,
                Option<serde_json::Value>,
            ) = match serde_json::from_str::<PendingCommitPayload>(&payload) {
                Ok(parsed) => (
                    parsed.message,
                    parsed.stage_row_ids,
                    parsed.document_producer_facts,
                ),
                // 旧纯 Message 载荷：无生产者事实 → None（消费侧 fail closed 不绑定）。
                Err(_) => (serde_json::from_str::<Message>(&payload)?, Vec::new(), None),
            };
            if role_name(&message.role) != role {
                return Err(StoreError::Other("待重试载荷角色不匹配".into()));
            }
            let model_meta = match model_meta {
                Some(json) => Some(serde_json::from_str::<ModelMetaRecord>(&json)?),
                None => None,
            };
            Ok(Some(PendingCommitRecord {
                commit_key: commit_key.to_string(),
                channel,
                chat_id,
                role,
                message,
                payload_sha256,
                record_id,
                require_absent: require_absent != 0,
                tail_message_id,
                meta_kind,
                model_meta,
                reason,
                created_at,
                clear_epoch,
                clear_generation,
                stage_row_ids,
                document_producer_facts,
            }))
        })
    }

    /// 当前全局清空代次（与 `save_pending_commit` 抓取/核对同一来源）。
    pub fn pending_clear_generation(&self) -> Result<i64> {
        self.db.with(raw::pending_clear_generation_get_tx)
    }

    /// 追加消息并返回 `(会话行主键, 消息行主键)`，查找/创建会话行与插入消息在
    /// 同一写事务内完成（无票面兜底路径用，避免事后另读绑定到重建后的会话）。
    pub fn append_returning_record(
        &self,
        channel: &str,
        chat_id: &str,
        message: &Message,
        meta_kind: Option<&str>,
    ) -> Result<(i64, i64)> {
        self.db.transaction(|tx| {
            let sid = ensure_session(tx, channel, chat_id)?;
            record_attachment_owners(tx, sid, message)?;
            let message_id = insert_message(tx, sid, message, None)?;
            apply_message_meta_kind(tx, sid, message_id, meta_kind)?;
            Ok((sid, message_id))
        })
    }

    /// 查询已提交的幂等账本（丢失回执后重试不需要待重试载荷仍在）。账本绑定
    /// 会话行身份，返回 (session_id, message_id)，删除/重建后拒绝旧提交。
    pub fn lookup_persisted_commit(
        &self,
        channel: &str,
        chat_id: &str,
        commit_key: &str,
    ) -> Result<Option<(i64, i64)>> {
        self.db.transaction(|tx| {
            let row = tx
                .query_row(
                    "SELECT message_id, channel, chat_id, session_id FROM persisted_commit \
                     WHERE commit_key = ?1",
                    params![commit_key],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                        ))
                    },
                )
                .optional()?;
            let Some((message_id, row_channel, row_chat, row_session)) = row else {
                return Ok(None);
            };
            if row_channel != channel || row_chat != chat_id {
                return Err(StoreError::Other("提交身份不属于该会话".into()));
            }
            let current = session_id(tx, channel, chat_id)?;
            let Some(sid) = row_session.filter(|&id| current == Some(id)) else {
                return Err(StoreError::Other(
                    "会话记录已变化（删除或重建），旧提交不能写回".into(),
                ));
            };
            Ok(Some((sid, message_id)))
        })
    }

    /// 文档索引补录：按 id 分批读取 file_checkpoint（含会话 channel/chat/record_id）。
    pub fn scan_file_checkpoint_batch(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<CheckpointScanRow>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT fc.id, fc.path, fc.after_hash, fc.anchor_message_id, s.channel, s.chat_id, s.id                  FROM file_checkpoint fc JOIN session s ON s.id = fc.session_id                  WHERE fc.is_rewind = 0 AND fc.id > ?1 ORDER BY fc.id ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![after_id, limit.max(1) as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    fn checkpoint_path_key(path: &str) -> String {
        #[cfg(windows)]
        {
            let mut text = path.replace('/', "\\");
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                text = format!(r"\\{rest}");
            } else if let Some(rest) = text.strip_prefix(r"\\?\") {
                text = rest.to_string();
            }
            text.to_ascii_lowercase()
        }
        #[cfg(not(windows))]
        {
            path.to_string()
        }
    }

    fn checkpoint_expected_key(root_key: &str, rel_path: &str) -> String {
        #[cfg(windows)]
        {
            format!(
                "{}\\{}",
                root_key.trim_end_matches('\\'),
                rel_path.replace('/', "\\")
            )
        }
        #[cfg(not(windows))]
        {
            format!("{}/{}", root_key.trim_end_matches('/'), rel_path)
        }
    }

    /// 哪个会话的 write/edit checkpoint 产生了指定版本（after_hash）的该文件：
    /// 用于并发回合交付物补录时确认生产者，避免 A 抢绑 B 生成的文件来源。
    /// 只认真实授权根 + 完整相对路径的精确匹配（不做 basename/后缀兜底）。
    pub fn checkpoint_producer_for_version(
        &self,
        after_hash: &str,
        root_key: &str,
        rel_path: &str,
        expected_session_row: Option<i64>,
    ) -> Result<Option<(String, String)>> {
        let hash = after_hash.trim().to_ascii_lowercase();
        if hash.is_empty() {
            return Ok(None);
        }
        let expected =
            Self::checkpoint_path_key(&Self::checkpoint_expected_key(root_key, rel_path));
        self.db.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT fc.path, s.channel, s.chat_id FROM file_checkpoint fc \
                 JOIN session s ON s.id = fc.session_id \
                 WHERE fc.is_rewind = 0 AND fc.after_hash = ?1 \
                 AND (?2 IS NULL OR fc.session_id = ?2) \
                 ORDER BY fc.id DESC LIMIT 64",
            )?;
            let rows = stmt.query_map(params![hash, expected_session_row], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (path, channel, chat_id) = row?;
                if Self::checkpoint_path_key(&path) == expected {
                    return Ok(Some((channel, chat_id)));
                }
            }
            Ok(None)
        })
    }

    /// 验证某会话里是否存在绑定该版本的已核对文件写入记录（历史来源必须由其背书）。
    /// 精确匹配授权根 + 完整相对路径 + 会话行 ID。
    pub fn checkpoint_verified_for_session(
        &self,
        session_row_id: i64,
        version: &str,
        root_key: &str,
        rel_path: &str,
    ) -> Result<bool> {
        let expected =
            Self::checkpoint_path_key(&Self::checkpoint_expected_key(root_key, rel_path));
        self.db.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT fc.path FROM file_checkpoint fc \
                 WHERE fc.session_id = ?1 AND fc.is_rewind = 0 AND fc.after_hash = ?2 \
                 ORDER BY fc.id DESC LIMIT 64",
            )?;
            let rows = stmt.query_map(params![session_row_id, version], |row| {
                row.get::<_, String>(0)
            })?;
            for row in rows {
                let path = row?;
                if Self::checkpoint_path_key(&path) == expected {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    /// 验证某条消息（`message_id`，通常是最终 assistant 回复）能否由同一【产出轮次】
    /// 的已核对写入记录背书（codex R8 #14）：除既有规则（会话行、非回滚、版本一致、
    /// 规范路径匹配）外，checkpoint 的 `anchor_message_id`（工具链结果行 id）必须非空、
    /// 早于 `message_id`，且晚于 `message_id` 之前最近一条【真实用户消息】行
    /// （`role='user'`、`meta IS NULL`、非 tool_result 载体，复用回放过滤语义）——
    /// 即锚点落在同一 user→assistant 轮内，历史消息不会把任意旧 checkpoint 认作自己的
    /// 生成证据。
    pub fn checkpoint_verified_for_message(
        &self,
        session_row_id: i64,
        message_id: i64,
        version: &str,
        root_key: &str,
        rel_path: &str,
    ) -> Result<bool> {
        let expected =
            Self::checkpoint_path_key(&Self::checkpoint_expected_key(root_key, rel_path));
        let sql = format!(
            "SELECT fc.path FROM file_checkpoint fc \
             WHERE fc.session_id = ?1 AND fc.is_rewind = 0 AND fc.after_hash = ?2 \
               AND fc.anchor_message_id IS NOT NULL AND fc.anchor_message_id < ?3 \
               AND fc.anchor_message_id > COALESCE(( \
                   SELECT MAX(message.id) FROM message \
                   WHERE message.session_id = ?1 AND message.id < ?3 \
                     AND role = 'user' AND {REPLAYABLE_FILTER_SQL} \
               ), 0) \
             ORDER BY fc.id DESC LIMIT 64"
        );
        self.db.with(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![session_row_id, version, message_id], |row| {
                row.get::<_, String>(0)
            })?;
            for row in rows {
                let path = row?;
                if Self::checkpoint_path_key(&path) == expected {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    /// 文档索引补录：按消息行 id 分批读取助手消息（含会话身份）。
    pub fn scan_assistant_messages_batch(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<AssistantScanRow>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.data, s.channel, s.chat_id, s.id                  FROM message m JOIN session s ON s.id = m.session_id                  WHERE m.id > ?1 AND m.role = 'assistant' ORDER BY m.id ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![after_id, limit.max(1) as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 文档索引只需要本机工具回执，不读详情中的 checkpoint 文件正文。
    pub fn local_document_tool_result(
        &self,
        sid: i64,
        assistant_id: i64,
    ) -> Result<Option<Message>> {
        self.db.with(|conn| {
            let carrier = conn
                .query_row(
                    "SELECT id, data FROM message WHERE session_id = ?1 AND id > ?2 ORDER BY id LIMIT 1",
                    params![sid, assistant_id],
                    row_to_message,
                )
                .optional()?
                .flatten()
                .filter(|m| m.is_tool_result_carrier());
            let Some(carrier) = carrier else { return Ok(None) };
            // land_msg 对导入/同步行总写 refs（即使为空对象）。封段后的本机行也可能
            // 有 refs，无法区分时保守跳过，已有本机 checkpoint 和可信来源不受影响。
            if crate::sync_db::sync_tables_exist(conn)? && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sync_msg WHERE message_id IN (?1, ?2) AND refs IS NOT NULL)",
                params![assistant_id, carrier.id],
                |row| row.get::<_, bool>(0),
            )? {
                return Ok(None);
            }
            Ok(Some(carrier))
        })
    }

    /// 文档索引补录：按会话行 id 分批读取会话身份（同步附件只读引用扫描）。
    pub fn scan_sessions_batch(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<(i64, String, String)>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, channel, chat_id FROM session WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![after_id, limit.max(1) as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 单行消息的角色与时间（同步附件确认助手交付用）。
    pub fn message_role_ts(&self, message_id: i64) -> Result<Option<(String, i64)>> {
        self.db.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT role, ts FROM message WHERE id = ?1",
                    params![message_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
    }

    /// 当前会话尾消息行 id（不存在 / 空会话为 0）；用于拒绝会破坏逻辑顺序的迟到重试。
    pub fn session_tail_message_id(&self, channel: &str, chat_id: &str) -> Result<i64> {
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(0);
            };
            let max: i64 = conn.query_row(
                "SELECT COALESCE(MAX(id), 0) FROM message WHERE session_id = ?1",
                params![sid],
                |row| row.get(0),
            )?;
            Ok(max)
        })
    }

    /// 按提交身份幂等追加一条消息（「未保存」重试写入用，docs/chat-history-replay.md）：
    /// 同一 `commit_key` 只写一次；账本绑定会话行/通道/角色/载荷摘要；`expected_record_id`
    /// 与 `require_absent` 在事务内强制，迟到恢复（会话已有新消息）直接拒绝。
    /// 返回同一事务确认的 (session_id, message_id)，首发重试可据此提交项目归属。
    #[allow(clippy::too_many_arguments)]
    pub fn append_idempotent_commit(
        &self,
        channel: &str,
        chat_id: &str,
        message: &Message,
        commit_key: &str,
        expected_record_id: Option<i64>,
        require_absent: bool,
        meta_kind: Option<&str>,
        model_meta: Option<&ModelMetaRecord>,
        payload_sha256: &str,
        tail_message_id: i64,
        stage_row_ids: &[i64],
    ) -> Result<(i64, i64)> {
        if expected_record_id.is_none() && !require_absent {
            return Err(StoreError::Other(
                "待重试提交缺少已验证的会话身份条件，已拒绝写回".into(),
            ));
        }
        let role = role_name(&message.role).to_string();
        self.db.transaction(|tx| {
            if let Some((message_id, row_channel, row_chat, row_session, row_role, row_digest)) = tx
                .query_row(
                    "SELECT message_id, channel, chat_id, session_id, role, payload_sha256 \
                     FROM persisted_commit WHERE commit_key = ?1",
                    params![commit_key],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, String>(5)?,
                        ))
                    },
                )
                .optional()?
            {
                if row_channel != channel
                    || row_chat != chat_id
                    || row_role != role
                    || row_digest != payload_sha256
                {
                    return Err(StoreError::Other("提交身份与已落库记录不一致".into()));
                }
                let current = session_id(tx, channel, chat_id)?;
                let Some(sid) = row_session.filter(|&id| current == Some(id)) else {
                    return Err(StoreError::Other(
                        "会话记录已变化（删除或重建），旧提交不能写回".into(),
                    ));
                };
                // 同一 commit_key 已成功落库：幂等重试直接返回首次 message_id
                // （require_absent 的首条消息提交正是由它自己创建会话行）。
                if let Some(expected) = expected_record_id {
                    if current != Some(expected) {
                        return Err(StoreError::Other(
                            "会话记录已变化（删除或重建），未保存的消息无法写回".into(),
                        ));
                    }
                }
                mark_goal_stage_rows_tx(tx, sid, message_id, stage_row_ids)?;
                return Ok((sid, message_id));
            }
            // 待重试提交必须仍在受保护表里且参数一致：一键清空/删除会话会清除
            // pending_commit，迟到的重试不得凭内存载荷复活已清空的会话。
            let pending_row = tx
                .query_row(
                    "SELECT channel, chat_id, role, payload_sha256, record_id, \
                            require_absent, tail_message_id, clear_epoch, clear_generation \
                     FROM pending_commit WHERE commit_key = ?1",
                    params![commit_key],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<i64>>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                            row.get::<_, i64>(8)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                pending_channel,
                pending_chat,
                pending_role,
                pending_digest,
                pending_record,
                pending_absent,
                pending_tail,
                pending_clear_epoch,
                pending_clear_generation,
            )) = pending_row
            else {
                return Err(StoreError::Other(
                    "待重试提交已不存在（可能已清除或已保存），不能写回".into(),
                ));
            };
            if pending_channel != channel
                || pending_chat != chat_id
                || pending_role != role
                || pending_digest != payload_sha256
                || pending_record != expected_record_id
                || (pending_absent != 0) != require_absent
                || pending_tail != tail_message_id
            {
                return Err(StoreError::Other("待重试提交参数与受保护记录不一致".into()));
            }
            if pending_record.is_none() && pending_absent == 0 {
                return Err(StoreError::Other(
                    "待重试提交缺少会话身份条件，已拒绝写回".into(),
                ));
            }
            if raw::commit_epoch_get_tx(tx, channel, chat_id)? != pending_clear_epoch
                || raw::pending_clear_generation_get_tx(tx)? != pending_clear_generation
            {
                return Err(StoreError::Other(
                    "会话已清空或删除，待重试提交已失效".into(),
                ));
            }
            let actual = session_id(tx, channel, chat_id)?;
            let sid = if require_absent {
                if actual.is_some() {
                    return Err(StoreError::Other(
                        "会话已存在或记录已变化，未保存的消息无法写回".into(),
                    ));
                }
                ensure_session(tx, channel, chat_id)?
            } else if let Some(expected) = expected_record_id {
                if actual != Some(expected) {
                    return Err(StoreError::Other(
                        "会话已变化（删除或重建），未保存的消息无法写回".into(),
                    ));
                }
                expected
            } else {
                match actual {
                    Some(sid) => sid,
                    None => ensure_session(tx, channel, chat_id)?,
                }
            };
            // 迟到重试：失败之后会话已有新的消息行，直接追加会颠倒问答逻辑顺序。
            let current_tail: i64 = tx.query_row(
                "SELECT COALESCE(MAX(id), 0) FROM message WHERE session_id = ?1",
                params![sid],
                |row| row.get(0),
            )?;
            if current_tail > tail_message_id {
                return Err(StoreError::Other(
                    "会话已有后续消息，未保存的消息不能按原顺序写回；请复制内容后手动发送".into(),
                ));
            }
            record_attachment_owners(tx, sid, message)?;
            let message_id = insert_message(tx, sid, message, None)?;
            apply_message_meta_kind(tx, sid, message_id, meta_kind)?;
            touch_session(tx, sid)?;
            if let Some(model) = model_meta {
                insert_model_meta(tx, sid, message_id, model)?;
            }
            mark_goal_stage_rows_tx(tx, sid, message_id, stage_row_ids)?;
            tx.execute(
                "INSERT INTO persisted_commit(commit_key, message_id, channel, chat_id, \
                 session_id, role, payload_sha256, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    commit_key,
                    message_id,
                    channel,
                    chat_id,
                    sid,
                    role,
                    payload_sha256,
                    now_ms()
                ],
            )?;
            tx.execute(
                "DELETE FROM pending_commit WHERE commit_key = ?1",
                params![commit_key],
            )?;
            Ok((sid, message_id))
        })
    }

    /// 带会话行身份见证的追加（阶段进展/最终回复）。
    pub fn append_conditioned_with_meta_model(
        &self,
        channel: &str,
        chat_id: &str,
        expected_record: i64,
        message: &Message,
        meta_kind: Option<&str>,
        model_meta: Option<&ModelMetaRecord>,
    ) -> Result<i64> {
        self.append_conditioned_with_meta_model_and_stage_rows(
            channel,
            chat_id,
            expected_record,
            message,
            meta_kind,
            model_meta,
            &[],
            false,
        )
    }

    /// 最终聚合回复与阶段进展行隐藏标记同事务提交：崩溃/重试都不会出现聚合
    /// 已落库但阶段正文仍可见（或反过来）的重复交付。
    /// 只有面向用户的终局交付才传 `mark_unread = true`。
    #[allow(clippy::too_many_arguments)]
    pub fn append_conditioned_with_meta_model_and_stage_rows(
        &self,
        channel: &str,
        chat_id: &str,
        expected_record: i64,
        message: &Message,
        meta_kind: Option<&str>,
        model_meta: Option<&ModelMetaRecord>,
        stage_row_ids: &[i64],
        mark_unread: bool,
    ) -> Result<i64> {
        self.db.transaction(|tx| {
            let actual = session_id(tx, channel, chat_id)?;
            if actual != Some(expected_record) {
                return Err(StoreError::Other(
                    "会话记录已变化（删除或重建），本轮内容不写入新会话".into(),
                ));
            }
            let sid = expected_record;
            record_attachment_owners(tx, sid, message)?;
            let message_id = insert_message(tx, sid, message, None)?;
            apply_message_meta_kind(tx, sid, message_id, meta_kind)?;
            touch_session(tx, sid)?;
            if let Some(model) = model_meta {
                insert_model_meta(tx, sid, message_id, model)?;
            }
            mark_goal_stage_rows_tx(tx, sid, message_id, stage_row_ids)?;
            if mark_unread && matches!(meta_kind, None | Some("assistant_chat")) {
                mark_reply_unread_tx(tx, channel, chat_id, sid, message_id, message)?;
            }
            Ok(message_id)
        })
    }

    /// 阶段进展正文已并入最终聚合回复且聚合行成功落库：把对应的中间阶段行标记为
    /// goal_stage（回放/导出隐藏），并记录对应聚合行 id。
    pub fn mark_goal_stage_rows(
        &self,
        channel: &str,
        chat_id: &str,
        expected_record: i64,
        message_ids: &[i64],
        aggregate_message_id: i64,
    ) -> Result<()> {
        if message_ids.is_empty() {
            return Ok(());
        }
        self.db.transaction(|tx| {
            let actual = session_id(tx, channel, chat_id)?;
            if actual != Some(expected_record) {
                return Err(StoreError::Other(
                    "会话记录已变化（删除或重建），阶段行隐藏标记不写入新会话".into(),
                ));
            }
            mark_goal_stage_rows_tx(tx, expected_record, aggregate_message_id, message_ids)
        })
    }

    /// 原子追加「assistant(tool_calls) + tool_result」两条记录，返回两者的 id。
    pub fn append_tool_chain(
        &self,
        channel: &str,
        chat_id: &str,
        asst: &Message,
        tool_result: &Message,
    ) -> Result<(i64, i64)> {
        self.append_tool_chain_with_checkpoints(channel, chat_id, asst, tool_result, 0, &[])
    }

    /// 工具链两条 + 本轮 rewind checkpoint 在**同一事务**提交。
    ///
    /// `checkpoints` 为空时等价于 [`Self::append_tool_chain`]。
    pub fn append_tool_chain_with_checkpoints(
        &self,
        channel: &str,
        chat_id: &str,
        asst: &Message,
        tool_result: &Message,
        group_id: i64,
        checkpoints: &[FileCheckpointRecord],
    ) -> Result<(i64, i64)> {
        self.append_tool_chain_full(
            channel,
            chat_id,
            asst,
            tool_result,
            group_id,
            checkpoints,
            &[],
        )
    }

    /// 工具链两条 + rewind checkpoint + 工具调用侧表记录在**同一事务**提交。
    ///
    /// `metas` 锚定 assistant(tool_calls) 行 id（入参所在行 = 面板条目的身份）；
    /// 同 id 重复时后者覆盖，侧表永远不让链写入失败。
    #[allow(clippy::too_many_arguments)]
    pub fn append_tool_chain_full(
        &self,
        channel: &str,
        chat_id: &str,
        asst: &Message,
        tool_result: &Message,
        group_id: i64,
        checkpoints: &[FileCheckpointRecord],
        metas: &[ToolCallMetaRecord],
    ) -> Result<(i64, i64)> {
        self.db.transaction(|tx| {
            let sid = ensure_session(tx, channel, chat_id)?;
            let a = insert_message(tx, sid, asst, None)?;
            let t = insert_message(tx, sid, tool_result, None)?;
            // checkpoint 锚定同事务的 tool_result 消息行（v2）——按消息锚点回滚文件
            // 的事实源。
            insert_checkpoints(tx, sid, group_id, checkpoints, Some(t))?;
            insert_tool_call_metas(tx, sid, a, metas)?;
            Ok((a, t))
        })
    }

    /// 条件版工具链持久化：要求会话行仍是 `expected_record`（删除/重建后拒绝写入）。
    #[allow(clippy::too_many_arguments)]
    pub fn append_tool_chain_full_conditioned(
        &self,
        channel: &str,
        chat_id: &str,
        expected_record: i64,
        asst: &Message,
        tool_result: &Message,
        group_id: i64,
        checkpoints: &[FileCheckpointRecord],
        metas: &[ToolCallMetaRecord],
    ) -> Result<(i64, i64)> {
        self.db.transaction(|tx| {
            let actual = session_id(tx, channel, chat_id)?;
            if actual != Some(expected_record) {
                return Err(StoreError::Other(
                    "会话记录已变化（删除或重建），本轮工具链不写入新会话".into(),
                ));
            }
            let sid = expected_record;
            let a = insert_message(tx, sid, asst, None)?;
            let t = insert_message(tx, sid, tool_result, None)?;
            insert_checkpoints(tx, sid, group_id, checkpoints, Some(t))?;
            insert_tool_call_metas(tx, sid, a, metas)?;
            touch_session(tx, sid)?;
            Ok((a, t))
        })
    }

    /// 追加一条 compaction boundary（非破坏性压缩），返回其 id。
    ///
    /// - `summary`：独立形态的摘要消息（`role=user`，正文为摘要块）；
    /// - `head_until`：受保护头部最后一条消息的 id（无受保护头部则 `None`）；
    /// - `tail_from`：尾窗第一条保留消息的 id。
    ///
    /// 之后 [`Self::load_active`] 的视图 = `id <= head_until` ++ `[boundary]` ++
    /// `tail_from <= id < boundary.id`（普通行） ++ `id > boundary.id`。被摘要的中段与
    /// 更早的 boundary 行仍留在库里，但不再出现在视图中。
    ///
    /// 锚点在同一事务内校验（视图是裸 id 区间拼接，错锚点会静默丢掉整段保留窗口或让已
    /// 摘要的中段复活）：`tail_from` / `head_until` 必须是本会话的普通消息；已有 boundary
    /// 时 `tail_from` 不得回退到上一 boundary 的尾窗之前、受保护头部不得扩大。
    pub fn append_compaction(
        &self,
        channel: &str,
        chat_id: &str,
        summary: &Message,
        head_until: Option<i64>,
        tail_from: i64,
    ) -> Result<i64> {
        match self.append_compaction_guarded(
            channel,
            chat_id,
            summary,
            head_until,
            tail_from,
            None,
            None,
            &|| false,
        )? {
            CompactionAppend::Inserted(id) => Ok(id),
            CompactionAppend::Cancelled | CompactionAppend::Superseded => Err(StoreError::Other(
                "compaction 写入被拒：未传取消/水位却发生对应变化".to_string(),
            )),
            CompactionAppend::SessionMissing => Err(StoreError::Other(format!(
                "compaction 锚点非法：会话 {channel}/{chat_id} 不存在"
            ))),
        }
    }

    /// [`Self::append_compaction`] 的取消感知版本：**进入写事务后**、插入 boundary 前调用一次
    /// `cancelled()`；为真时不写入任何行并返回 `Ok(None)`。
    ///
    /// `/compact` 用它把「/cancel 承诺历史不动」的截止点放到提交边界上：检查与插入在同一
    /// 事务里，取消不会再从那里被漏过。
    pub fn append_compaction_unless(
        &self,
        channel: &str,
        chat_id: &str,
        summary: &Message,
        head_until: Option<i64>,
        tail_from: i64,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<i64>> {
        match self.append_compaction_guarded(
            channel, chat_id, summary, head_until, tail_from, None, None, cancelled,
        )? {
            CompactionAppend::Inserted(id) => Ok(Some(id)),
            CompactionAppend::Cancelled => Ok(None),
            CompactionAppend::Superseded => Err(StoreError::Other(
                "compaction 写入被拒：未传水位却发生水位变化".to_string(),
            )),
            CompactionAppend::SessionMissing => Err(StoreError::Other(format!(
                "compaction 锚点非法：会话 {channel}/{chat_id} 不存在"
            ))),
        }
    }

    /// 取消 + 水位双重守卫的落库：全部检查与插入在**同一写事务**里。
    ///
    /// - `expected_watermark`：生成摘要计划时那一快照的 [`SessionWatermark`]
    ///   （见 [`Self::load_active_with_watermark`]）。事务内先比会话行主键（同键重建 →
    ///   [`CompactionAppend::SessionMissing`]），再比消息水位（计划之后又有行写入，例如
    ///   用户新消息 / 别的进程 / 同步合并 → [`CompactionAppend::Superseded`]），一行不写。
    /// - `cancelled`：进入事务后检查一次、**插入前再检查一次**（水位 / 锚点校验期间收到
    ///   的取消也不能漏过）；为真返回 [`CompactionAppend::Cancelled`]。
    #[allow(clippy::too_many_arguments)]
    pub fn append_compaction_guarded(
        &self,
        channel: &str,
        chat_id: &str,
        summary: &Message,
        head_until: Option<i64>,
        tail_from: i64,
        expected_watermark: Option<SessionWatermark>,
        expected_source_version: Option<i64>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<CompactionAppend> {
        if head_until.is_some_and(|h| h >= tail_from) {
            return Err(StoreError::Other(format!(
                "compaction 锚点非法：head_until={head_until:?} >= tail_from={tail_from}"
            )));
        }
        let meta = CompactionMeta {
            head_until,
            tail_from,
        }
        .to_json();
        self.db.transaction(|tx| {
            if cancelled() {
                return Ok(CompactionAppend::Cancelled);
            }
            let Some(sid) = session_id(tx, channel, chat_id)? else {
                return Ok(CompactionAppend::SessionMissing);
            };
            if let Some(expected) = expected_watermark {
                if sid != expected.row_id {
                    // 同键删除后重建：锚点与计划都属于旧记录，不能落到新会话上。
                    return Ok(CompactionAppend::SessionMissing);
                }
                let (max_id, count): (i64, i64) = tx.query_row(
                    "SELECT IFNULL(MAX(id), 0), COUNT(*) FROM message WHERE session_id = ?1",
                    params![sid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                if (max_id, count) != (expected.max_message_id, expected.message_count) {
                    return Ok(CompactionAppend::Superseded);
                }
            }
            // 来源版本 CAS（§4.3）：只改 `has_web_origin` 的写入不改消息水位，
            // 摘要计划必须在这里复读比较；不一致即作废（不落 boundary）。
            if let Some(expected) = expected_source_version {
                let actual: i64 = tx.query_row(
                    "SELECT IFNULL(source_version, 0) FROM session WHERE id = ?1",
                    params![sid],
                    |row| row.get(0),
                )?;
                if actual != expected {
                    return Ok(CompactionAppend::Superseded);
                }
            }
            validate_compaction_anchors(tx, sid, head_until, tail_from)?;
            // 水位 / 锚点校验同样要读库：这期间收到的取消也不能漏过。
            if cancelled() {
                return Ok(CompactionAppend::Cancelled);
            }
            Ok(CompactionAppend::Inserted(insert_message(
                tx,
                sid,
                summary,
                Some(&meta),
            )?))
        })
    }

    /// 往分叉出的子会话追加一条「分叉告知」行（模型可见，前端不回放）。
    ///
    /// `role=user` + `meta={"fork_notice":…}`：`load_history`（模型上下文）不按 role/meta
    /// 过滤，模型读得到；回放过滤（`REPLAYABLE_FILTER_SQL`，meta IS NULL）把它排除——
    /// 前端历史 / 快照 / 增量都不显示，也不参与首条消息派生标题。仿 ZCode
    /// `persistSyntheticUserNotice`：告诉模型这是分叉出的新分支，别把父会话后续的
    /// 事当成自己经历过。`files_note` 是文件回滚结果的一句话描述（运行时按实情拼）。
    pub fn append_fork_notice(
        &self,
        channel: &str,
        chat_id: &str,
        parent_chat_id: &str,
        anchor_message_id: i64,
        files_note: &str,
    ) -> Result<i64> {
        let parent = Some((parent_chat_id, anchor_message_id));
        let meta = raw::fork_notice_meta(parent);
        let text = raw::fork_notice_text(parent, files_note);
        self.db.transaction(|tx| {
            let Some(sid) = session_id(tx, channel, chat_id)? else {
                return Err(StoreError::Other(format!(
                    "分叉告知写入失败：会话 {channel}/{chat_id} 不存在"
                )));
            };
            insert_message(tx, sid, &Message::plain(Role::User, text), Some(&meta))
        })
    }

    // ---------------------------------------------------------------------
    // 读取
    // ---------------------------------------------------------------------

    /// 活动视图（按最后一个 compaction boundary 拼接）+ 工具链一致性修复，不按条数 / 体积裁剪。
    ///
    /// 拼接要读 boundary 与三四段消息行，放在一个读快照里（`Db::read_snapshot`）：另一进程
    /// 在语句之间提交的 boundary 不会撕裂视图。
    pub fn load_active(&self, channel: &str, chat_id: &str) -> Result<Vec<Message>> {
        let raw = self.db.read_snapshot(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            load_active_raw(conn, sid, None)
        })?;
        Ok(finish_active_view(parse_rows(raw)))
    }

    /// 活动视图 + **同一读快照**下的会话身份与消息水位。
    ///
    /// `/compact` 用它把「摘要计划的底本」与「落库守卫」钉在同一个快照上：写事务里复核
    /// 会话行主键与水位，摘要期间任何新写入（别的进程 / 同步合并 / 用户新消息）或同键重建
    /// 都会让本次压缩放弃，而不是拿过期计划覆盖新状态。会话不存在时水位为 `None`。
    pub fn load_active_with_watermark(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<(Vec<Message>, Option<SessionWatermark>)> {
        let (raw, watermark) = self.db.read_snapshot(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok((Vec::new(), None));
            };
            let (max_message_id, message_count): (i64, i64) = conn.query_row(
                "SELECT IFNULL(MAX(id), 0), COUNT(*) FROM message WHERE session_id = ?1",
                params![sid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let source_version: i64 = conn.query_row(
                "SELECT IFNULL(source_version, 0) FROM session WHERE id = ?1",
                params![sid],
                |row| row.get(0),
            )?;
            let watermark = SessionWatermark {
                row_id: sid,
                max_message_id,
                message_count,
                source_version,
            };
            Ok((load_active_raw(conn, sid, None)?, Some(watermark)))
        })?;
        Ok((finish_active_view(parse_rows(raw)), watermark))
    }

    /// 同 [`Self::load_active_with_watermark`]，并要求会话行主键仍为
    /// `expected_row`：行核验与底本读取在**同一读快照**里（`/compact` 的
    /// 底本保证来自预期行——入口核验与底本读取之间的「删除 + 同键导入」
    /// 会让本次读取直接失败，不拿重建行的内容当底本）。`expected_row=None`
    /// 等价于原方法。第三个返回值为「行核验通过」——`false` = 行主键失配
    /// （同键已删除重建）。
    pub fn load_active_with_watermark_checked(
        &self,
        channel: &str,
        chat_id: &str,
        expected_row: Option<i64>,
    ) -> Result<(Vec<Message>, Option<SessionWatermark>, bool)> {
        let (raw, watermark, verified) = self.db.read_snapshot(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok((Vec::new(), None, true));
            };
            if let Some(expected) = expected_row {
                if sid != expected {
                    return Ok((Vec::new(), None, false));
                }
            }
            let (max_message_id, message_count): (i64, i64) = conn.query_row(
                "SELECT IFNULL(MAX(id), 0), COUNT(*) FROM message WHERE session_id = ?1",
                params![sid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let source_version: i64 = conn.query_row(
                "SELECT IFNULL(source_version, 0) FROM session WHERE id = ?1",
                params![sid],
                |row| row.get(0),
            )?;
            let watermark = SessionWatermark {
                row_id: sid,
                max_message_id,
                message_count,
                source_version,
            };
            Ok((load_active_raw(conn, sid, None)?, Some(watermark), true))
        })?;
        Ok((finish_active_view(parse_rows(raw)), watermark, verified))
    }

    /// 会话当前的身份 + 水位。`/compact` 用它判断收益估算期间有没有新行写入或同键重建
    /// （与计划期水位对比；不一致时给「请重试 / 会话已重建」而不是「收益不足」这种误导结论）。
    /// 会话不存在时返回 `None`。会话行与消息水位在**同一读快照**里取：两次查询之间被
    /// 删除并重建时不会拼出「旧 row_id + 新（空）水位」的假组合。
    pub fn session_watermark(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<Option<SessionWatermark>> {
        self.db.read_snapshot(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(None);
            };
            let (max_message_id, message_count): (i64, i64) = conn.query_row(
                "SELECT IFNULL(MAX(id), 0), COUNT(*) FROM message WHERE session_id = ?1",
                params![sid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let source_version: i64 = conn.query_row(
                "SELECT IFNULL(source_version, 0) FROM session WHERE id = ?1",
                params![sid],
                |row| row.get(0),
            )?;
            Ok(Some(SessionWatermark {
                row_id: sid,
                max_message_id,
                message_count,
                source_version,
            }))
        })
    }

    /// [`Self::load_active`] 的别名（runtime 语义压缩流程沿用此名）。
    pub fn load_all(&self, channel: &str, chat_id: &str) -> Result<Vec<Message>> {
        self.load_active(channel, chat_id)
    }

    /// 查找本会话实例的附件副本（R19-01/R20-01）。
    ///
    /// 授权以 **attachment_owner**（会话行主键 + send_id + idx）为准：分叉不继承、
    /// 删除/重建后不可读；带 `pending_turns` 的 Web 发送必须已 `answered`
    ///（pending/claimed/rejected/expired 一律不授权）。
    pub fn find_attachment_ref(
        &self,
        channel: &str,
        chat_id: &str,
        send_id: &str,
        index: usize,
    ) -> Result<Option<AttachmentCopyRef>> {
        if send_id.is_empty() {
            return Ok(None);
        }
        self.db.read_snapshot(|conn| {
            let found: Option<(String, String, i64)> = conn
                .query_row(
                    "SELECT o.file_name, o.sha256, o.size FROM attachment_owner o                      JOIN session s ON s.id = o.session_id                      WHERE s.channel = ?1 AND s.chat_id = ?2 AND o.send_id = ?3 AND o.idx = ?4                      LIMIT 1",
                    params![channel, chat_id, send_id, index as i64],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((file_name, sha256, size)) = found else {
                return Ok(None);
            };
            // Web 外发：票据未答（含被拒/取消）不提供读取。
            let state: Option<String> = conn
                .query_row(
                    "SELECT state FROM pending_turns WHERE send_id = ?1 AND channel = ?2 AND chat_id = ?3",
                    params![send_id, channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            if state.as_deref().is_some_and(|state| state != "answered") {
                return Ok(None);
            }
            Ok(Some(AttachmentCopyRef {
                file_name,
                sha256,
                size: size.max(0) as u64,
            }))
        })
    }

    /// 预览「追加一条 compaction boundary 之后的活动视图」：**只读**，不落任何行。
    ///
    /// 与 `load_active` / `load_history` 用同一套拼接规则（head / tail 都按
    /// [`MODEL_VISIBLE_ROW`] 取模型可见行 + 摘要行），并同时给出两种读法，供 `/compact`
    /// 的收益门按「落库后读回来是什么」估算：
    /// - `active`：`parse → 去头部孤儿载体 → repair`（= `load_active`，开启压缩时的环形读取）；
    /// - `trimmed`：`parse → trim_history`（= `load_history`，关闭压缩时的环形读取；先裁后修）。
    ///
    /// 摘要行按 `insert_message` 的序列化口径构造（`data` 里不存 id、ts 缺省写秒级时间戳），
    /// 避免 `max_history_bytes` 口径偏离。
    #[allow(clippy::too_many_arguments)]
    pub fn preview_compaction_view(
        &self,
        channel: &str,
        chat_id: &str,
        summary: &Message,
        head_until: Option<i64>,
        tail_from: i64,
        max_msgs: usize,
        max_bytes: usize,
    ) -> Result<CompactionPreview> {
        let raw = self.db.read_snapshot(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            let mut rows: Vec<(i64, String)> = Vec::new();
            if let Some(head_until) = head_until {
                rows.extend(query_raw(
                    conn,
                    &format!(
                        "SELECT id, data FROM message WHERE session_id = ?1 AND id <= ?2 AND \
                         {MODEL_VISIBLE_ROW} ORDER BY id"
                    ),
                    params![sid, head_until],
                )?);
            }
            // 真实 boundary 行的 data 不含 id（`insert_message` 会清零）且 ts 缺省写秒级；
            // 行 id 用于解析出的 Message.id（与真实回读一致），取 AUTOINCREMENT 的下一个值。
            let next_id: i64 = conn.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'message'), \
                 (SELECT IFNULL(MAX(id), 0) FROM message)) + 1",
                [],
                |row| row.get(0),
            )?;
            let mut summary_row = summary.clone();
            summary_row.id = 0;
            if summary_row.ts == 0 {
                summary_row.ts = Utc::now().timestamp();
            }
            let summary_data = serde_json::to_string(&summary_row)
                .map_err(|e| crate::StoreError::Other(e.to_string()))?;
            rows.push((next_id, summary_data));
            rows.extend(query_raw(
                conn,
                &format!(
                    "SELECT id, data FROM message WHERE session_id = ?1 AND id >= ?2 AND \
                     {MODEL_VISIBLE_ROW} ORDER BY id"
                ),
                params![sid, tail_from],
            )?);
            Ok(rows)
        })?;
        let parsed = parse_rows(raw);
        // active：与 load_active 同序（去头部孤儿 → 修复）。
        let active = finish_active_view(parsed.clone());
        // trimmed：与 load_history 同序（store 的 trim_history：裁剪 + 孤儿清理 + 修复）。
        let trimmed = trim_history(parsed, max_msgs, max_bytes);
        Ok(CompactionPreview { active, trimmed })
    }

    /// 读取历史：活动视图裁剪到最近 `max_msgs` 条、跳过开头孤儿 tool_result，
    /// 再按 `max_bytes`（序列化后）做二次裁剪，最后做工具链一致性修复。
    ///
    /// 条数裁剪下推到 SQL（只取活动视图末尾 `max_msgs` 行）：长会话不必整表读出、解析再
    /// 丢掉前面绝大部分。结果与先读全量再裁相同（都是「活动视图最后 `max_msgs` 条」），
    /// 唯一差别是无法解析的坏行：SQL 按行计数，坏行被跳过后不会再往前多补一条。
    /// 与 [`Self::load_active`] 一样在一个读快照里拼接。
    pub fn load_history(
        &self,
        channel: &str,
        chat_id: &str,
        max_msgs: usize,
        max_bytes: usize,
    ) -> Result<Vec<Message>> {
        Ok(self
            .load_history_with_identity(channel, chat_id, max_msgs, max_bytes)?
            .0)
    }

    /// 与 [`Self::load_history`] 同一读快照返回观察到的会话行身份（None = 确认
    /// 会话行不存在）：非票面 turn 据此把首条用户行绑定到历史快照所属记录，防止
    /// 加载后被删除重建仍把旧历史配到新记录。
    pub fn load_history_with_identity(
        &self,
        channel: &str,
        chat_id: &str,
        max_msgs: usize,
        max_bytes: usize,
    ) -> Result<(Vec<Message>, Option<i64>)> {
        let (raw, sid) = self.db.read_snapshot(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok((Vec::new(), None));
            };
            let raw = load_active_raw(conn, sid, Some(max_msgs.max(1)))?;
            Ok((raw, Some(sid)))
        })?;
        Ok((trim_history(parse_rows(raw), max_msgs, max_bytes), sid))
    }

    /// 完整 transcript：该会话全部行按 id 升序（含被摘要的中段与所有 boundary），不做修复。
    pub fn load_transcript(&self, channel: &str, chat_id: &str) -> Result<Vec<Message>> {
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            query_messages(
                conn,
                "SELECT id, data FROM message WHERE session_id = ?1 ORDER BY id",
                params![sid],
            )
        })
    }

    /// 完整 transcript（全量 GUI 导出用）：与 [`Self::load_transcript`] 相同，但排除
    /// 目标阶段中间副本（`goal_stage` 已并入最终交付，导出不应重复出现）。
    /// codex R7 #38：与回放共用同一【有效】抑制判据——聚合行不存在/不可回放的
    /// 遗留阶段行不被排除，保持可见（绝不静默消失）。
    pub fn load_transcript_export(&self, channel: &str, chat_id: &str) -> Result<Vec<Message>> {
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            query_messages(
                conn,
                &format!(
                    "SELECT id, data FROM message WHERE session_id = ?1 \
                 AND NOT {GOAL_STAGE_SUPPRESSED_SQL} \
                 ORDER BY id"
                ),
                params![sid],
            )
        })
    }

    /// 完整 transcript 的末尾：最近 `max_msgs` 条【可回放】行（id 升序），再按 `max_bytes`
    /// （逐条序列化后累计）从最旧一端裁、至少留一条。给「恢复转录」这类面向人的回放用——
    /// 压缩是非破坏性的，回放不该拿 provider 可见的压缩视图当聊天记录（压缩点处会无提示地
    /// 缺一段），所以按 transcript 取、含被摘要的中段。
    ///
    /// 「可回放」在 SQL 层就筛掉回放用不到的行：compaction boundary 行（`meta IS NOT NULL`，
    /// 正文是摘要）、`role=tool` 行与带 tool_result 块的 user 行（工具结果载体）——否则一个
    /// 工具密集的会话（每次迭代两行载体）会让 `max_msgs` 大半被它们占掉，回放只剩寥寥几条
    /// 对话。不做工具链修复（回放只渲染文本与工具名，不喂模型）。
    ///
    /// JSON 函数只对合法的 `data` 求值（`CASE` 保证求值顺序，`AND` 项可能被规划器重排）：
    /// 手改坏的一行只被跳过（与 `parse_message` 对坏行的处理一致），不让整条查询报错把
    /// 面板的历史回放打断；`content` 元素里非对象的也不喂给 `json_extract`。
    pub fn load_transcript_tail(
        &self,
        channel: &str,
        chat_id: &str,
        max_msgs: usize,
        max_bytes: usize,
    ) -> Result<Vec<Message>> {
        let msgs = self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            transcript_tail_on(conn, sid, max_msgs)
        })?;
        Ok(trim_tail_by_bytes(msgs, max_bytes))
    }

    /// 历史快照 + 行级游标：尾部窗口（与 [`Self::load_transcript_tail`] 同口径）与
    /// 「该会话当前最大消息行 id」取自同一读快照。给桌面端首开 / 重建视图用：
    /// 拿 `cursor` 作 `last_seen_row_id`，之后用 [`Self::load_chat_delta`] 按游标续读，
    /// 视图 = 窗口投影 + 其后增量，重连不重拉全量。
    pub fn load_chat_snapshot(
        &self,
        channel: &str,
        chat_id: &str,
        max_msgs: usize,
        max_bytes: usize,
    ) -> Result<ChatSnapshot> {
        self.db.read_snapshot(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(ChatSnapshot {
                    messages: Vec::new(),
                    cursor: 0,
                    truncated: false,
                    oldest_id: 0,
                    has_older: false,
                    record_id: None,
                    suppressed_stage_ids: Vec::new(),
                });
            };
            let (messages, oldest_id, has_older) =
                chat_page_before_on(conn, sid, i64::MAX, max_msgs, max_bytes)?;
            let cursor = max_message_id(conn, sid)?;
            // codex R10 #64：完整隐藏集合与快照同一读快照计算，随快照原子返回。
            let suppressed_stage_ids = suppressed_stage_ids_on(conn, sid)?;
            Ok(ChatSnapshot {
                truncated: has_older,
                messages,
                cursor,
                oldest_id,
                has_older,
                record_id: Some(sid),
                suppressed_stage_ids,
            })
        })
    }

    /// 向前翻页（`id < before_id` 的可回放行）：取最近一页（条数/字节限制后转升序），
    /// 返回本页下界 `oldest_id` 与准确的 `has_older`。`expected_record_id` 给定时在
    /// 同一读快照里校验会话行身份，失配返回 `Ok(None)`（旧页响应不得串到新会话）。
    pub fn load_chat_page_before(
        &self,
        channel: &str,
        chat_id: &str,
        expected_record_id: Option<i64>,
        before_id: i64,
        max_msgs: usize,
        max_bytes: usize,
    ) -> Result<Option<ChatPage>> {
        self.db.read_snapshot(|conn| {
            let sid = session_id(conn, channel, chat_id)?;
            if let Some(expected) = expected_record_id {
                if sid != Some(expected) {
                    return Ok(None);
                }
            }
            let Some(sid) = sid else {
                return Ok(Some(ChatPage {
                    messages: Vec::new(),
                    oldest_id: 0,
                    has_older: false,
                    record_id: None,
                }));
            };
            let (messages, oldest_id, has_older) =
                chat_page_before_on(conn, sid, before_id, max_msgs, max_bytes)?;
            Ok(Some(ChatPage {
                messages,
                oldest_id,
                has_older,
                record_id: Some(sid),
            }))
        })
    }

    /// 读取完整桌面转录中的助手正文，按消息 id 从新到旧。与历史翻页一样，
    /// 归档不影响读取，校验会话身份和读消息使用同一快照。同步和旧历史可能没有
    /// 来源侧表，因此不能依赖 message_meta 或模型记录存在来判定正文。
    pub fn load_chat_reference_page(
        &self,
        chat_id: &str,
        expected_record_id: i64,
        before_id: Option<i64>,
    ) -> Result<ChatReferencePage> {
        self.db.read_snapshot(|conn| {
            if session_id(conn, "desktop", chat_id)? != Some(expected_record_id) {
                return Err(StoreError::Other("会话记录已变化，请重新选择".into()));
            }
            let mut stmt = conn.prepare(
                "SELECT m.id, m.ts, m.data, NULLIF(model.model, '') FROM message m \
                 LEFT JOIN message_meta src ON src.message_id=m.id \
                 LEFT JOIN message_model_meta model ON model.message_id=m.id AND model.session_id=m.session_id \
                 WHERE m.session_id=?1 AND m.id<?2 AND m.role='assistant' AND m.meta IS NULL \
                 AND (src.message_id IS NULL OR (src.session_id=m.session_id AND src.source='assistant' \
                      AND src.turn_kind IN ('normal_chat','bot') AND src.summary_provenance IS NULL)) \
                 ORDER BY m.id DESC",
            )?;
            let mut rows = stmt.query(params![expected_record_id, before_id.unwrap_or(i64::MAX)])?;
            let mut page = ChatReferencePage {
                record_id: expected_record_id,
                entries: Vec::new(),
                oldest_id: 0,
                has_older: false,
            };
            let mut scanned = 0;
            let mut bytes = 0;
            while let Some(row) = rows.next()? {
                // 工具密集的长会话也要限制单次持锁时间。超大单行完整保留，不截断正文。
                if page.entries.len() >= 40 || scanned >= 512 || bytes >= 4 * 1024 * 1024 {
                    page.has_older = true;
                    break;
                }
                let id = row.get(0)?;
                let data: String = row.get(2)?;
                page.oldest_id = id;
                scanned += 1;
                bytes += data.len();
                let Some(message) = parse_message(id, &data) else {
                    continue;
                };
                if message.role != Role::Assistant
                    || message.tool_call_id.is_some()
                    || message.content.iter().any(|block| {
                        matches!(
                            block,
                            ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
                        )
                    })
                {
                    continue;
                }
                let content: String = message
                    .content
                    .iter()
                    .filter_map(ContentBlock::as_text)
                    .collect();
                // 付费模型的取消确认没有来源元数据。同步占位也不是助手回复。
                if matches!(
                    content.trim(),
                    "" | "（已停止当前任务）" | "（这条消息的内容无法同步）"
                ) {
                    continue;
                }
                page.entries.push(ChatReferenceEntry {
                    id,
                    ts: row.get(1)?,
                    content,
                    model: row.get(3)?,
                });
            }
            Ok(page)
        })
    }

    /// 是否存在 `id < before_id` 的可回放行（初始快照在命令层再裁 80 行后，用它给
    /// 前端一个准确的「还有更早消息」判断）。
    pub fn has_replayable_row_before(
        &self,
        channel: &str,
        chat_id: &str,
        before_id: i64,
    ) -> Result<bool> {
        self.db.read_snapshot(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(false);
            };
            let exists: Option<i64> = conn
                .query_row(
                    &format!(
                        "SELECT 1 FROM message WHERE session_id = ?1 AND id < ?2 AND \
                         {REPLAYABLE_FILTER_SQL} LIMIT 1"
                    ),
                    params![sid, before_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(exists.is_some())
        })
    }

    /// 行级增量：`after_id` 之后落库的可回放行（id 升序，最多 `limit` 条）+ 消费游标
    /// （语义见 [`ChatDelta`]）。行集与游标取自同一读快照：并发写入的行 id 更大，
    /// 下一次续读自然覆盖，不重不漏。
    ///
    /// 与快照窗口不同，这里【不做字节裁剪】——被裁掉的行游标已声明消费，丢了就永远
    /// 补不回来；截断只按条数（`more`），由调用方续拉。页满与否按【原始 SQL 行】计
    /// （坏 JSON 行被跳过也占页额度），否则一页坏行会让游标越页推进、跳过其后全部好行。
    pub fn load_chat_delta(
        &self,
        channel: &str,
        chat_id: &str,
        after_id: i64,
        limit: usize,
    ) -> Result<ChatDelta> {
        Ok(self
            .load_chat_delta_checked(channel, chat_id, None, after_id, limit)?
            .unwrap_or(ChatDelta {
                messages: Vec::new(),
                cursor: 0,
                more: false,
                record_id: None,
                suppressed_ids: Vec::new(),
            }))
    }

    /// 带会话行身份见证的行级增量：同一读快照校验 `expected_record_id`，失配返回
    /// `Ok(None)`（前端据此丢弃旧游标并重新加载，绝不能把新记录的行并入旧转录）。
    pub fn load_chat_delta_checked(
        &self,
        channel: &str,
        chat_id: &str,
        expected_record_id: Option<i64>,
        after_id: i64,
        limit: usize,
    ) -> Result<Option<ChatDelta>> {
        self.db.read_snapshot(|conn| {
            let sid = session_id(conn, channel, chat_id)?;
            if let Some(expected) = expected_record_id {
                if sid != Some(expected) {
                    return Ok(None);
                }
            }
            let Some(sid) = sid else {
                return Ok(Some(ChatDelta {
                    messages: Vec::new(),
                    cursor: 0,
                    more: false,
                    record_id: None,
                    suppressed_ids: Vec::new(),
                }));
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT id, data FROM message                  WHERE session_id = ?1 AND id > ?2 AND {REPLAYABLE_FILTER_SQL}                  ORDER BY id LIMIT ?3"
            ))?;
            let mut rows = stmt.query(params![sid, after_id, limit.max(1) as i64])?;
            const DELTA_BYTE_LIMIT: usize = 4 * 1024 * 1024;
            let mut bytes = 0usize;
            let mut byte_cut = false;
            let mut messages = Vec::new();
            let mut raw_count = 0usize;
            let mut last_raw_id = after_id;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let data: String = row.get(1)?;
                // 首条即使超限也交付；未交付行不能计入本页的消费游标。
                if !messages.is_empty() && bytes.saturating_add(data.len()) > DELTA_BYTE_LIMIT {
                    byte_cut = true;
                    break;
                }
                raw_count += 1;
                last_raw_id = id;
                if let Some(m) = parse_message(id, &data) {
                    bytes = bytes.saturating_add(data.len());
                    messages.push(m);
                }
            }
            let full = byte_cut || raw_count >= limit.max(1);
            let cursor = match raw_count {
                0 => max_message_id(conn, sid)?,
                _ if full => last_raw_id,
                _ => max_message_id(conn, sid)?,
            };
            // codex R7 #38：增量抑制与回放共用同一【有效】抑制判据——聚合行
            // 存在、顺序在前且自身可回放时该阶段行才算被抑制；遗留的未解析
            // 引用不进 suppressed_ids（行在实时历史里保持可见）。
            let suppressed_ids = suppressed_stage_ids_on(conn, sid)?;
            Ok(Some(ChatDelta {
                messages,
                cursor,
                more: full,
                record_id: Some(sid),
                suppressed_ids,
            }))
        })
    }

    /// 完整 transcript 连同每行的 `meta`（compaction boundary 行为 `Some`）。
    /// transcript 读取（含 meta）的提交见证版（R6 P1-02）：记录比较与
    /// transcript 读取在同一个读快照里完成；失配返回 `Ok(None)`。
    fn load_transcript_with_meta_checked(
        &self,
        channel: &str,
        chat_id: &str,
        expected: Option<i64>,
        must_be_absent: bool,
    ) -> Result<Option<Vec<TranscriptRow>>> {
        self.db.read_snapshot(|conn| {
            let current = session_id(conn, channel, chat_id)?;
            if must_be_absent && current.is_some() {
                return Ok(None);
            }
            if let Some(expected) = expected {
                if current != Some(expected) {
                    return Ok(None);
                }
            }
            let Some(sid) = current else {
                return Ok(Some(Vec::new()));
            };
            let mut stmt = conn.prepare_cached(
                "SELECT id, data, meta FROM message WHERE session_id = ?1 ORDER BY id",
            )?;
            let rows = stmt.query_map(params![sid], |row| {
                Ok((row_to_message(row)?, row.get::<_, Option<String>>(2)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (message, meta) = row?;
                if let Some(message) = message {
                    out.push((message, meta));
                }
            }
            Ok(Some(out))
        })
    }

    /// 某行之前的最后一条真实用户行 id（回放过滤同口径：排除 boundary 行与
    /// tool_result 载体）。历史增量批次可能从一轮中间开始（游标落在 user 行之后 /
    /// 快照尾窗截掉 user 行），派生条目的本轮 owner 仍需取到这条 user 行 id。
    pub fn last_user_row_before(
        &self,
        channel: &str,
        chat_id: &str,
        before_id: i64,
    ) -> Result<Option<i64>> {
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(None);
            };
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT id FROM message WHERE session_id = ?1 AND id < ?2 \
                         AND role = 'user' AND {REPLAYABLE_FILTER_SQL} \
                         ORDER BY id DESC LIMIT 1"
                    ),
                    params![sid, before_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?)
        })
    }

    /// 最早的若干条【真实】`role=user` 消息（桌面版抽标题）。
    ///
    /// 在 SQL 层就排除 compaction boundary 行（`meta IS NOT NULL`，正文是摘要）和
    /// tool_result 载体（`role=user` 但内容块全是工具结果）：否则 `limit` 会被它们占满，
    /// 一个长会话压缩几次、开头几轮全是工具调用之后就抽不到标题。
    pub fn first_user_messages(
        &self,
        channel: &str,
        chat_id: &str,
        limit: usize,
    ) -> Result<Vec<Message>> {
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            query_messages(
                conn,
                "SELECT id, data FROM message WHERE session_id = ?1 AND role = 'user' \
                 AND meta IS NULL \
                 AND NOT EXISTS (SELECT 1 FROM json_each(message.data, '$.content') AS b \
                                 WHERE json_extract(b.value, '$.type') = 'tool_result') \
                 ORDER BY id LIMIT ?2",
                params![sid, limit as i64],
            )
        })
    }

    /// 会话列表用的派生标题（读失败返回 `Err`，codex R10 #62）：瞬态读库错误必须
    /// 能被调用方识别（如文档列表快照据此拒绝缓存 `未命名会话`，而不是把错误
    /// 当成「无标题」写进缓存）。
    pub fn session_first_user_title_checked(&self, channel: &str, chat_id: &str) -> Result<String> {
        self.db
            .with(|conn| first_user_title_from_conn(conn, channel, chat_id))
    }

    /// 会话列表用的派生标题：首条非摘要、非工具结果的用户文本，截 60 字。
    /// 与列表快照同一语义（快照内走连接级 [`first_user_title_from_conn`]）。
    /// 读失败沿用旧行为返回空串（需要感知错误的调用方走
    /// [`Self::session_first_user_title_checked`]）。
    pub fn session_first_user_title(&self, channel: &str, chat_id: &str) -> String {
        self.session_first_user_title_checked(channel, chat_id)
            .unwrap_or_default()
    }

    // ---------------------------------------------------------------------
    // 会话管理
    // ---------------------------------------------------------------------

    pub fn session_exists(&self, channel: &str, chat_id: &str) -> Result<bool> {
        self.db
            .with(|conn| Ok(session_id(conn, channel, chat_id)?.is_some()))
    }

    /// 列出会话（`channel = None` 为全部），按 `updated_at` 降序。
    pub fn list_sessions(&self, channel: Option<&str>) -> Result<Vec<SessionSummary>> {
        self.db.with(|conn| summaries_from_conn(conn, channel))
    }

    /// 仅确认用户实际看到的会话实例和终局。迟到的回执不能清掉后续回复或同名新会话。
    pub fn mark_reply_read(&self, chat_id: &str, record_id: i64, reply_id: i64) -> Result<bool> {
        self.db.with(|conn| {
            Ok(conn.execute(
                "DELETE FROM local_unread WHERE session_id = ?2 AND message_id = ?3 \
                 AND EXISTS (SELECT 1 FROM session WHERE id = ?2 AND channel = 'desktop' AND chat_id = ?1)",
                params![chat_id, record_id, reply_id],
            )? == 1)
        })
    }

    /// 单个会话的摘要行（按唯一键直查，不扫整张 session 表）。
    pub fn session_summary(&self, channel: &str, chat_id: &str) -> Result<Option<SessionSummary>> {
        self.db.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT s.id, s.channel, s.chat_id, s.archived_at, s.created_at, s.updated_at, \
                     (SELECT count(*) FROM message m WHERE m.session_id = s.id), \
                     (SELECT message_id FROM local_unread WHERE session_id = s.id) \
                     FROM session s WHERE s.channel = ?1 AND s.chat_id = ?2",
                    params![channel, chat_id],
                    row_to_summary,
                )
                .optional()?)
        })
    }

    /// 归档 / 取消归档。返回会话是否存在（不存在视为无事可做，调用方按幂等处理）。
    pub fn set_archived(&self, channel: &str, chat_id: &str, archived: bool) -> Result<bool> {
        self.set_archived_checked(channel, chat_id, archived, None)
    }

    /// 同 [`Self::set_archived`]，但可在同一把库锁内校验会话行主键：确认期间同键重建时，
    /// 旧归档操作不能作用到新记录上。
    pub fn set_archived_checked(
        &self,
        channel: &str,
        chat_id: &str,
        archived: bool,
        expected_row_id: Option<i64>,
    ) -> Result<bool> {
        let now = now_ms();
        self.db.with(|conn| {
            if let Some(expected) = expected_row_id {
                let current: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                        params![channel, chat_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if current != Some(expected) {
                    return Err(StoreError::Other(
                        "会话记录已变化，请刷新列表后再试".to_string(),
                    ));
                }
            }
            let n = conn.execute(
                "UPDATE session SET archived_at = ?3 WHERE channel = ?1 AND chat_id = ?2",
                params![channel, chat_id, archived.then_some(now)],
            )?;
            Ok(n > 0)
        })
    }

    /// 删除全部会话级模型选择（`/clear` 全清时调用；幂等）。
    pub fn delete_all_session_models(&self) -> Result<()> {
        self.db.transaction(|tx| {
            tx.execute(
                "DELETE FROM kv WHERE key LIKE 'session-model/%' OR key LIKE 'session-search/%'",
                [],
            )?;
            Ok(())
        })
    }

    /// 删除会话（消息 / checkpoint 级联；usage 锚点、会话目标、fork 血缘与标题 kv 一并
    /// 删除，artifact 目录级联清理）。返回会话是否存在。该会话参与多端同步时，删除会
    /// 传播到其他设备（见 [`Self::delete_session_with`]）。
    pub fn delete_session(&self, channel: &str, chat_id: &str) -> Result<bool> {
        self.delete_session_with(channel, chat_id, SessionDeleteSync::Propagate)
    }

    /// 从任意消息锚点 fork 出【新会话】（ZCode `forkStableConversationAtMessage` 同源语义，
    /// 第十二轮）：把源会话【活动视图】里 id ≤ 锚点的消息原样复制进一个新 chat_id 的会话，
    /// 原会话一个字节都不动（append-only；运行中的 turn 继续往原会话追加）。
    ///
    /// - 锚点必须是活动视图里的消息行——被压缩摘要折叠掉的消息不可作锚（它已不在
    ///   「用户所见历史」里，与 ZCode rewind 的 Unavailable 策略同判），明确报错。
    /// - 视图里的 compaction boundary 行按【普通行】复制（摘要正文保留，旧 meta 锚点
    ///   引用的是源会话的 id，带过去即坏；其余 meta 行——如 fork 告知行——原样保留）——
    ///   新会话的可见历史 = fork 时刻源会话的可见历史，不再折叠。
    /// - 血缘写进同一事务的 kv：`session-fork/<channel>/<new_chat_id>` =
    ///   `{parent, anchor}`（查回用 [`Self::fork_parent`]）。
    /// - `new_chat_id` 由调用方给出（桌面命令/斜杠命令负责生成与字符集校验）；已存在
    ///   则报错——fork 是显式动作，不静默覆盖别人的历史。
    /// - 消息体里引用源会话 artifact（工具结果落盘句柄）的路径统一改写到新会话自己的
    ///   artifact 目录（事务提交后整目录复制）——否则父会话删除会连带删掉新分支还在
    ///   引用的全文，转录里只剩预览。
    /// - 整个复制在一个事务里：中途失败新会话一个字节都不留。
    pub fn fork_session(
        &self,
        channel: &str,
        chat_id: &str,
        anchor_message_id: i64,
        new_chat_id: &str,
    ) -> Result<SessionFork> {
        let now = now_ms();
        // 句柄重写前缀：与落盘侧（runtime spill）同构造——Path::join 归一尾部分隔符
        // （base = "agent/" 时手拼字符串会出现 `agent//artifacts`，与落盘路径
        // `agent/artifacts` 对不上，重写永远不命中）+ 正斜杠 + 相对 base 按进程
        // CWD 展开（spill 的 absolute_base 同一假设）+ 尾斜杠（消息里路径必带文件名）。
        let source_prefix = self.artifacts_dir_prefix(channel, chat_id);
        let target_prefix = self.artifacts_dir_prefix(channel, new_chat_id);
        let fork = self.db.transaction(|tx| {
            if session_id(tx, channel, new_chat_id)?.is_some() {
                return Err(StoreError::Other(format!(
                    "会话 {channel}/{new_chat_id} 已存在，fork 拒绝覆盖"
                )));
            }
            let Some(sid) = session_id(tx, channel, chat_id)? else {
                return Err(StoreError::Other(format!(
                    "源会话 {channel}/{chat_id} 不存在"
                )));
            };
            // 复制源 = 活动视图前缀：锚点必须在视图里，被压缩折叠的消息不带走。
            let prefix: Vec<(i64, String)> = {
                let view = load_active_raw(tx, sid, None)?;
                let Some(anchor_pos) = view
                    .iter()
                    .position(|(id, _)| *id == anchor_message_id)
                else {
                    return Err(StoreError::Other(format!(
                        "锚点消息 {anchor_message_id} 不在会话 {channel}/{chat_id} 的活动视图里\
                         （可能已被压缩折叠进摘要）。请换一条仍可见的消息"
                    )));
                };
                // 视图顺序 = 会话顺序（head ++ [boundary] ++ kept ++ after）；按锚点在视图
                // 中的【位置】取前缀——boundary 行的 id 最大，按 id 大小截断会把 boundary
                // 连同它之后的尾窗错切掉。
                view[..=anchor_pos].to_vec()
            };
            // 锚点存在性（视图定位已保证命中）：前缀末行必须是锚点本身。
            if prefix.last().is_none_or(|(id, _)| *id != anchor_message_id) {
                return Err(StoreError::Other(format!(
                    "锚点消息 {anchor_message_id} 不在会话 {channel}/{chat_id} 的转录里"
                )));
            }
            // 来源标记随分叉继承（§4.3）：子会话的历史全部来自源会话。
            tx.execute(
                "INSERT INTO session(channel, chat_id, created_at, updated_at, has_web_origin)                  SELECT ?1, ?2, ?3, ?3, has_web_origin FROM session WHERE id = ?4",
                params![channel, new_chat_id, now, sid],
            )?;
            let new_sid = session_id(tx, channel, new_chat_id)?.ok_or_else(|| {
                StoreError::Other(format!("会话行创建后不可见: {channel}/{new_chat_id}"))
            })?;
            let prefix_ids: std::collections::HashSet<i64> =
                prefix.iter().map(|(id, _)| *id).collect();
            let mut id_map: std::collections::HashMap<i64, i64> =
                std::collections::HashMap::new();
            let mut pending_stage_links: Vec<(i64, i64)> = Vec::new();
            // role/ts/meta 从源行随取（data 里的 ts 是序列化冗余，列值才是事实源）。
            let mut stmt = tx.prepare_cached(
                "SELECT role, ts, meta FROM message WHERE session_id = ?1 AND id = ?2",
            )?;
            for (id, data) in &prefix {
                let (role, ts, meta): (String, i64, Option<String>) =
                    stmt.query_row(params![sid, id], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?;
                // artifact 句柄重写：命中源会话目录前缀的路径改指新会话目录（事务提交后
                // 整目录复制补上实体文件）；不含句柄的行原样复制。
                let data = if data.contains(source_prefix.as_str()) {
                    data.replace(source_prefix.as_str(), &target_prefix)
                } else {
                    data.clone()
                };
                // boundary 行降级为普通行（旧 meta 锚点引用源会话 id，带过去即坏）；
                // 其余 meta（如 fork 告知行）原样保留——降级成 NULL 会让它以普通用户
                // 消息的形态混进前端回放。
                let meta = match meta {
                    Some(raw) if CompactionMeta::parse(&raw).is_some() => None,
                    other => other,
                };
                tx.execute(
                    "INSERT INTO message(session_id, role, ts, data, meta) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![new_sid, role, ts, data, meta],
                )?;
                // 工具调用侧表随行复制（键含行 id，重映射到新行）：新分支的面板同样能
                // 看到 skill 归属 / 耗时 / 成败。checkpoint 不复制（既定：分叉即回滚点）。
                let new_id = tx.last_insert_rowid();
                tx.execute(
                    "INSERT OR REPLACE INTO tool_call_meta(session_id, message_id, tool_use_id, meta) \
                     SELECT ?1, ?2, tool_use_id, meta FROM tool_call_meta \
                     WHERE session_id = ?3 AND message_id = ?4",
                    params![new_sid, new_id, sid, id],
                )?;
                // 消息来源/阶段元数据随行复制（键随新 message_id 重映射）：goal_stage
                // 隐藏标记只在分叉前缀同时包含它的聚合回复行时才复制——在阶段与
                // 聚合之间分叉时若照搬标记，分叉里就只剩被隐藏的阶段正文（唯一副本）。
                let source_meta: Option<(String, String, Option<String>, Option<String>)> = tx
                    .query_row(
                        "SELECT source, turn_kind, summary_provenance, goal_stage_of \
                         FROM message_meta WHERE session_id = ?1 AND message_id = ?2",
                        params![sid, id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?;
                if let Some((source, turn_kind, provenance, goal_stage_of)) = source_meta {
                    let is_goal_stage = source == "internal"
                        && provenance.as_deref() == Some("goal_stage");
                    if is_goal_stage {
                        let target_source_id = goal_stage_of
                            .as_deref()
                            .and_then(|value| value.parse::<i64>().ok());
                        if let Some(target_id) =
                            target_source_id.filter(|target| prefix_ids.contains(target))
                        {
                            tx.execute(
                                "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, \
                                 turn_kind, summary_provenance, goal_stage_of) \
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                                params![
                                    new_id,
                                    new_sid,
                                    source,
                                    turn_kind,
                                    provenance,
                                    target_id.to_string()
                                ],
                            )?;
                            pending_stage_links.push((new_id, target_id));
                        }
                    } else {
                        tx.execute(
                            "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, \
                             turn_kind, summary_provenance) VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![new_id, new_sid, source, turn_kind, provenance],
                        )?;
                    }
                }
                // 模型元数据随行复制：分叉出的历史段同样保留「这条回复出自哪个模型」。
                // 列序是 (message_id, session_id)，而参数顺序是 [new_sid, new_id]：
                // SELECT 必须写成 ?2, ?1，否则外键/message_id 全错位（dsh r9 P0）。
                tx.execute(
                    "INSERT OR REPLACE INTO message_model_meta(message_id, session_id, provider, model, effort, web_search, usage) \
                     SELECT ?2, ?1, provider, model, effort, web_search, usage FROM message_model_meta \
                     WHERE session_id = ?3 AND message_id = ?4",
                    params![new_sid, new_id, sid, id],
                )?;
                id_map.insert(*id, new_id);
            }
            for (new_stage_id, source_aggregate_id) in pending_stage_links {
                if let Some(new_aggregate_id) = id_map.get(&source_aggregate_id) {
                    tx.execute(
                        "UPDATE message_meta SET goal_stage_of = ?1 \
                         WHERE session_id = ?2 AND message_id = ?3",
                        params![new_aggregate_id.to_string(), new_sid, new_stage_id],
                    )?;
                }
            }
            let lineage = serde_json::json!({
                "parent": chat_id,
                "anchor": anchor_message_id,
            })
            .to_string();
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![fork_lineage_key(channel, new_chat_id), lineage, now],
            )?;
            // 「仅本机」的会话分出来的也是仅本机的（多端同步 §7.9）：分叉带着父会话的整段
            // 历史，不带上标记，这段历史就会被发布到其他设备。和复制在同一个事务里——新
            // 会话一出现就带着标记，发布扫描看不到没有标记的它。想同步这个分叉，可以之后
            // 再把标记取消。
            let local_only = crate::sync_db::local_only_key(channel, chat_id);
            if let Some(mark) = crate::sync_db::kv_get(tx, &local_only)? {
                let inherited = crate::sync_db::local_only_key(channel, new_chat_id);
                crate::sync_db::kv_put(tx, &inherited, &mark)?;
            }
            Ok(SessionFork {
                new_chat_id: new_chat_id.to_string(),
                copied: prefix.len(),
                anchor_message_id,
            })
        })?;
        // 事务提交成功后才复制 artifact 目录（复制失败不回滚 fork：句柄丢失是可感知、
        // 可重新执行工具的小损失，会话分叉本身不该因此失败）。
        self.copy_artifact_dir(channel, chat_id, new_chat_id);
        Ok(fork)
    }

    /// fork 时把源会话的 artifact 目录整份复制到新会话键下（配合消息体里的路径重写，
    /// 新分支的落盘句柄自持，父会话删除不再牵连）。best-effort：源目录不存在静默跳过，
    /// 复制失败只告警。
    pub fn copy_artifact_dir(&self, channel: &str, source_chat: &str, target_chat: &str) {
        let source = self
            .layout
            .base
            .join("artifacts")
            .join(artifact_chat_key(channel, source_chat));
        let target = self
            .layout
            .base
            .join("artifacts")
            .join(artifact_chat_key(channel, target_chat));
        if !source.is_dir() {
            return;
        }
        if let Err(error) = std::fs::create_dir_all(&target) {
            tracing::warn!("artifact 目录复制失败（{}）: {error}", target.display());
            return;
        }
        let entries = match std::fs::read_dir(&source) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!("artifact 目录读取失败（{}）: {error}", source.display());
                return;
            }
        };
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            // 只复制 artifact 实体（`<id>-<tool>.txt`）：atomic_write 并发写入中的
            // `.<名>.<nonce>.tmp` sidecar / 崩溃残留的孤儿 tmp 以 `.` 开头，半截内容
            // 不该被当成新分支的句柄实体带走。
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if let Err(error) = std::fs::copy(entry.path(), target.join(entry.file_name())) {
                tracing::warn!(
                    "artifact 文件复制失败（{}）: {error}",
                    entry.path().display()
                );
            }
        }
    }

    /// 消息体里 artifact 句柄的目录前缀（带尾斜杠、正斜杠形态）：与 runtime spill 的
    /// display 路径同构造——Path::join 归一 base 尾部分隔符（手拼字符串会出现
    /// `agent//artifacts`，与落盘路径对不上、重写永不命中），相对 base 按进程 CWD 展开。
    pub fn artifacts_dir_prefix(&self, channel: &str, chat_id: &str) -> String {
        let base = &self.layout.base;
        let base = if base.is_absolute() {
            base.clone()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(base))
                .unwrap_or_else(|_| base.clone())
        };
        format!(
            "{}/",
            base.join("artifacts")
                .join(artifact_chat_key(channel, chat_id))
                .to_string_lossy()
                .replace('\\', "/")
        )
    }

    /// fork 出的会话的父会话（非 fork 会话 / 血缘损坏 → None）。
    pub fn fork_parent(&self, channel: &str, chat_id: &str) -> Result<Option<ForkLineage>> {
        let raw = self.db.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    params![fork_lineage_key(channel, chat_id)],
                    |row| row.get::<_, String>(0),
                )
                .optional()?)
        })?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
            StoreError::Other(format!("fork 血缘不可解析: {channel}/{chat_id}: {e}"))
        })?;
        Ok(Some(ForkLineage {
            parent_chat_id: value
                .get("parent")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            anchor_message_id: value
                .get("anchor")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or_default(),
        }))
    }

    /// 最近若干条【真实用户消息】（id + 时间 + 文本预览）：`/fork` 无参列表的锚点候选。
    ///
    /// 与 `first_user_messages` 同一筛选（排除 boundary 行与 tool_result 载体），方向相反
    /// （新在前）。文本块拼接后取前 120 字符做预览。
    pub fn recent_user_anchors(
        &self,
        channel: &str,
        chat_id: &str,
        limit: usize,
    ) -> Result<Vec<(i64, i64, String)>> {
        Ok(self
            .recent_user_anchors_checked(channel, chat_id, limit, None, false)?
            .unwrap_or_default())
    }

    /// [`Self::recent_user_anchors`] 的提交见证版（R6 P1-02）：记录比较与锚点读取在
    /// **同一个读快照**里完成。`expected`/`must_be_absent` 语义同
    /// [`crate::web_store::WebStore::claim_pending_turn_by_id`] 之外的记录门：有期望时
    /// 会话行必须仍是它；`must_be_absent` 时会话行必须仍不存在。不改约束传
    /// `(None, false)`。见证失配返回 `Ok(None)`，调用方按「记录已变化」处理。
    pub fn recent_user_anchors_checked(
        &self,
        channel: &str,
        chat_id: &str,
        limit: usize,
        expected: Option<i64>,
        must_be_absent: bool,
    ) -> Result<Option<Vec<(i64, i64, String)>>> {
        let rows = self.db.read_snapshot(|conn| {
            let current = session_id(conn, channel, chat_id)?;
            if must_be_absent && current.is_some() {
                return Ok(None);
            }
            if let Some(expected) = expected {
                if current != Some(expected) {
                    return Ok(None);
                }
            }
            let Some(sid) = current else {
                return Ok(Some(Vec::new()));
            };
            // 与 `recent_window` 同一套 JSON 防护：手改坏的行用 json_valid 挡在 SQL 层
            // （否则 json_each 对非法 JSON 直接让整条查询报错，/fork 列表整体失效）；
            // content 不是数组时 json_each 给出标量行，CASE 不去 json_extract。
            let mut stmt = conn.prepare_cached(
                "SELECT id, ts, data FROM message WHERE session_id = ?1 AND role = 'user' \
                 AND meta IS NULL \
                 AND CASE WHEN json_valid(message.data) \
                          THEN NOT EXISTS (SELECT 1 FROM json_each(message.data, '$.content') AS b \
                                           WHERE CASE WHEN b.type = 'object' \
                                                      THEN json_extract(b.value, '$.type') END = 'tool_result') \
                          ELSE 0 END \
                 ORDER BY id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![sid, limit.max(1) as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(Some(out))
        })?;
        let Some(rows) = rows else {
            return Ok(None);
        };
        Ok(Some(
            rows.into_iter()
                .map(|(id, ts, data)| {
                    let preview = parse_message(id, &data)
                        .map(|m| {
                            m.content
                                .iter()
                                .filter_map(|b| b.as_text())
                                .collect::<String>()
                        })
                        .unwrap_or_default();
                    let preview: String = preview.trim().chars().take(120).collect();
                    (id, ts, preview)
                })
                .collect(),
        ))
    }

    /// Web 提交代次当前值（P0-1）：签票时冻结，`create_web_send` 在落库事务内
    /// 核对仍相等。删除事务（delete_session_tx / 全清）会推进它。
    pub fn web_commit_epoch(&self, channel: &str, chat_id: &str) -> Result<i64> {
        self.db
            .with(|conn| raw::commit_epoch_get_tx(conn, channel, chat_id))
    }

    /// `/clear`：清空全部会话级数据（会话 / 消息 / checkpoint / usage 锚点）并 `VACUUM`。
    /// journal / kv 不受影响。
    ///
    /// 删除事务提交后数据对所有读者立即不可见；`secure_delete=ON` 把【主库】里的删除页
    /// 清零，WAL 文件里的旧页面则要等 [`Db::vacuum`] 末尾的 TRUNCATE checkpoint 回写后才
    /// 消失——所以「磁盘上不留痕」是尽力而为：VACUUM / checkpoint 失败（BUSY / 磁盘满）
    /// 不应让调用方误报「清空失败」，仅告警。大库上 VACUUM 需要整库重写，调用方应放到
    /// `spawn_blocking`。
    pub fn clear_all_sessions(&self) -> Result<()> {
        self.db.transaction(|tx| {
            // 级联作用域在【删表之前】采样（P1-6）：被清会话的 (channel, chat_id)
            // 清单，供后面的票据收口与外发授权清理按作用域执行。
            let scopes: Vec<(String, String)> = {
                let mut stmt = tx.prepare("SELECT DISTINCT channel, chat_id FROM session")?;
                let rows = stmt
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?;
                rows
            };
            raw::pending_clear_generation_bump_tx(tx)?;
            raw::on_clear_all_sessions(tx)?;
            tx.execute_batch(
                "DELETE FROM tool_call_meta; DELETE FROM file_checkpoint; DELETE FROM message; \
                 DELETE FROM session; DELETE FROM usage_anchor; DELETE FROM project_member; \
                 DELETE FROM pending_commit; DELETE FROM persisted_commit;",
            )?;
            // 会话全清，会话级 kv（/goal 目标、fork 血缘、标题、会话模型选择、置顶）一并删除——否则 /clear 后旧
            // 目标还挂在 kv 里，goal reminder 会把它注进「全新」的会话；血缘行与标题会让
            // 复用 chat_id 的新会话被当成旧分叉 / 顶着旧标题。plan / workflow 等运行时
            // journal 与其 kv 不属会话，保留。
            tx.execute(
                "DELETE FROM kv WHERE key LIKE 'session-goal/%' OR key LIKE 'session-goal-gen/%' \
                 OR key LIKE 'session-goal-pause/%' \
                 OR key LIKE 'session-goal-confirm/%' OR key LIKE 'session-goal-pending/%' \
                 OR key LIKE 'session-goal-pending-uncertain/%' OR key LIKE 'session-goal-checkpoint/%' \
                 OR key LIKE 'session-fork/%' \
                 OR key LIKE 'session-title/%' OR key LIKE 'session-model/%' OR key LIKE 'session-search/%' \
                 OR key LIKE 'session-pin/%' OR key LIKE 'session-pin-pending/%' \
                 OR key LIKE 'ask-user-unanswered/%'",
                [],
            )?;
            // 全清会话同时解除所有文档来源关联（文档索引与星标保留，来源变为未知）。
            tx.execute("DELETE FROM document_origin", [])?;
            // 与逐条删除（delete_session_tx）同一套级联（P1-6），但**按将被清空的
            // 会话作用域**：群聊房间的外发授权键走独立 `group` 通道（房间/转录
            // 存独立文件，不在 session 表）——全前缀清空会把幸存房间的已授权
            // 发送也撤销回「待确认」。GLOB 元字符按逐条删除同一套转义。
            let glob_escape = |value: &str| {
                value
                    .replace('[', "[[]")
                    .replace('*', "[*]")
                    .replace('?', "[?]")
            };
            for (channel, chat_id) in &scopes {
                tx.execute(
                    "UPDATE pending_turns SET state = 'rejected' \
                     WHERE channel = ?1 AND chat_id = ?2 AND state IN ('pending', 'claimed')",
                    params![channel, chat_id],
                )?;
                // 提交代次推进（P0-1）：全清也是删除，冻结中的票同样失效。
                raw::commit_epoch_bump_tx(tx, channel, chat_id)?;
                // 精确键用【原始 ID】等值匹配（= 不经 GLOB，无元字符问题）；
                // 前缀键才需要转义后的 GLOB。
                tx.execute(
                    "DELETE FROM kv WHERE key GLOB ?1",
                    params![format!(
                        "web_egress/{}/{}/{}",
                        glob_escape(channel),
                        glob_escape(chat_id),
                        "*"
                    )],
                )?;
                tx.execute(
                    "DELETE FROM kv WHERE key = ?1",
                    params![format!("web_egress_preview/{channel}/{chat_id}")],
                )?;
                tx.execute(
                    "DELETE FROM kv WHERE key GLOB ?1",
                    params![format!(
                        "web_egress_preview/{}/{}/{}",
                        glob_escape(channel),
                        glob_escape(chat_id),
                        "*"
                    )],
                )?;
            }
            // 遗留收口：升级前旧版 /clear 可能留下「普通通道命名空间但已无 session
            // 行」的孤儿票/授权键——**同时扫授权与预览两个命名空间**（未确认的
            // 孤儿预览没有对应 web_egress 键），channel 段为 `group`（幸存房间）或
            // 仍在本次 scopes 里的键保留，其余逐键清除。放在会话删除之后跑
            // （scopes 已快照，不依赖 session 表）。
            {
                let mut orphans: Vec<String> = {
                    let mut stmt = tx.prepare(
                        "SELECT key FROM kv WHERE key GLOB 'web_egress/*' \
                         OR key GLOB 'web_egress_preview/*'",
                    )?;
                    let rows = stmt
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?;
                    rows
                };
                orphans.sort();
                orphans.dedup();
                for key in orphans {
                    // 授权键 web_egress/{channel}/{chat_id}/{vendor}；预览键
                    // web_egress_preview/{channel}/{chat_id}（精确）或
                    // web_egress_preview/{channel}/{chat_id}/{vendor}（群聊）。
                    let rest = key
                        .strip_prefix("web_egress/")
                        .or_else(|| key.strip_prefix("web_egress_preview/"))
                        .unwrap_or(&key);
                    let mut parts = rest.splitn(3, '/');
                    let (Some(channel), Some(chat_id), _) =
                        (parts.next(), parts.next(), parts.next())
                    else {
                        continue;
                    };
                    let orphan = channel != "group"
                        && !scopes.contains(&(channel.to_string(), chat_id.to_string()));
                    if orphan {
                        tx.execute("DELETE FROM kv WHERE key = ?1", params![&key])?;
                    }
                }
            }
            Ok(())
        })?;
        if let Err(e) = self.db.vacuum() {
            tracing::warn!("state.sqlite VACUUM 失败（数据已删除，仅文件体积未回收）: {e}");
        }
        // 会话全清，工具结果落盘的 artifact 目录一并清空（best-effort）。只删形如
        // `<会话键>-<16 hex>` 的会话目录（[`artifact_chat_key`] 的产物）：根目录是用户可
        // 配置的 agent 根下的子目录，整棵 remove_dir_all 会把用户放进去的别的东西也抹掉。
        let artifacts_root = self.layout.base.join("artifacts");
        let entries = match std::fs::read_dir(&artifacts_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                tracing::warn!(
                    "artifacts 根目录读取失败（{}）: {error}",
                    artifacts_root.display()
                );
                return Ok(());
            }
        };
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            if !is_artifact_chat_dir_name(&entry.file_name().to_string_lossy()) {
                continue;
            }
            if let Err(error) = std::fs::remove_dir_all(entry.path()) {
                tracing::warn!(
                    "artifact 目录清理失败（{}）: {error}",
                    entry.path().display()
                );
            }
        }
        Ok(())
    }

    /// 活动 / 归档会话计数。
    pub fn session_stats(&self) -> Result<SessionStats> {
        self.db.with(|conn| {
            let (active, archived): (i64, i64) = conn.query_row(
                "SELECT sum(archived_at IS NULL), sum(archived_at IS NOT NULL) FROM session",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?.unwrap_or(0),
                        row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    ))
                },
            )?;
            Ok(SessionStats {
                active: active.max(0) as u32,
                archived: archived.max(0) as u32,
            })
        })
    }

    /// 逐会话遍历消息（transcript 顺序），供统计类调用方聚合而不必整库加载。
    ///
    /// 每个会话单独持锁一次：全库扫描耗时与库体积成正比，不能让运行中 turn 的追加
    /// 等整个扫描结束（连接是单把 `Mutex`）。回调里不要再调 store 方法。
    pub fn scan_messages(
        &self,
        channel: Option<&str>,
        visit: impl FnMut(&SessionSummary, &Message),
    ) -> Result<()> {
        self.scan_messages_where(channel, |_| true, visit)
    }

    /// 同 [`Self::scan_messages`]，但先按会话摘要筛（`keep` 返回 false 的会话连 transcript
    /// 都不加载）：调用方要跳过整类会话（心跳 / 子 agent 活动记录等）时不必先整份读出来再丢。
    pub fn scan_messages_where(
        &self,
        channel: Option<&str>,
        mut keep: impl FnMut(&SessionSummary) -> bool,
        mut visit: impl FnMut(&SessionSummary, &Message),
    ) -> Result<()> {
        for summary in self.list_sessions(channel)? {
            if !keep(&summary) {
                continue;
            }
            for message in self.load_transcript(&summary.channel, &summary.chat_id)? {
                visit(&summary, &message);
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // 导出 / 搜索
    // ---------------------------------------------------------------------

    /// 把完整 transcript 导出为 JSONL：每行 = `Message` 的 serde JSON（含 `id`）；
    /// compaction boundary 行额外带 `meta`（`{"compaction": {head_until, tail_from}}`），
    /// 导出文件据此可区分摘要行与普通 user 消息、重建活动视图。
    pub fn export_transcript_jsonl(&self, channel: &str, chat_id: &str) -> Result<String> {
        Ok(self
            .export_transcript_jsonl_checked(channel, chat_id, None, false)?
            .unwrap_or_default())
    }

    /// [`Self::export_transcript_jsonl`] 的提交见证版（R6 P1-02）：记录比较与读取在
    /// 同一个读快照里完成；失配返回 `Ok(None)`（调用方按「记录已变化」处理）。
    pub fn export_transcript_jsonl_checked(
        &self,
        channel: &str,
        chat_id: &str,
        expected: Option<i64>,
        must_be_absent: bool,
    ) -> Result<Option<String>> {
        let Some(rows) =
            self.load_transcript_with_meta_checked(channel, chat_id, expected, must_be_absent)?
        else {
            return Ok(None);
        };
        let mut out = String::new();
        for (msg, meta) in rows {
            let mut value = serde_json::to_value(&msg)?;
            if let Some(meta) = meta
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            {
                if let Some(object) = value.as_object_mut() {
                    object.insert("meta".to_string(), meta);
                }
            }
            out.push_str(&serde_json::to_string(&value)?);
            out.push('\n');
        }
        Ok(Some(out))
    }

    /// 全库消息粗筛：文本块（`content[].type == "text"`）里同时包含全部 `terms` 的普通消息行
    /// （Unicode 大小写不敏感，经连接级 `rclaw_lower`），按 id 降序（新消息优先），最多
    /// `max_rows` 行。只看解码后的文本块，不看 JSON 原文——`"`/`\` 等被转义的词、JSON 骨架
    /// 字段名（`text` / `role`）、工具参数与 base64 媒体都不会误命中；boundary 行与
    /// `role=tool` 结果不参与。精确计分（词频、片段）由调用方在返回的消息上完成，
    /// 口径同为 `str::to_lowercase`，粗筛结果是精筛的超集。
    pub fn search_messages(&self, terms: &[String], max_rows: usize) -> Result<Vec<SearchRow>> {
        let terms: Vec<String> = terms
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let mut sql = String::from(
            "SELECT s.channel, s.chat_id, s.archived_at, m.id, m.data FROM message m \
             JOIN session s ON s.id = m.session_id WHERE m.meta IS NULL AND m.role <> 'tool'",
        );
        for i in 0..terms.len() {
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM json_each(m.data, '$.content') AS b \
                 WHERE json_extract(b.value, '$.type') = 'text' \
                 AND instr(rclaw_lower(json_extract(b.value, '$.text')), ?{}) > 0)",
                i + 1
            ));
        }
        // 新消息优先：候选上限截断时保留最近的命中。
        sql.push_str(&format!(" ORDER BY m.id DESC LIMIT ?{}", terms.len() + 1));
        self.db.with(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let mut binds: Vec<rusqlite::types::Value> = terms
                .iter()
                .map(|t| rusqlite::types::Value::Text(t.clone()))
                .collect();
            binds.push(rusqlite::types::Value::Integer(max_rows.max(1) as i64));
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |row| {
                let channel: String = row.get(0)?;
                let chat_id: String = row.get(1)?;
                let archived = row.get::<_, Option<i64>>(2)?.is_some();
                let id: i64 = row.get(3)?;
                let data: String = row.get(4)?;
                Ok((channel, chat_id, archived, id, data))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (channel, chat_id, archived, id, data) = row?;
                let Some(message) = parse_message(id, &data) else {
                    continue;
                };
                out.push(SearchRow {
                    channel,
                    chat_id,
                    archived,
                    message,
                });
            }
            Ok(out)
        })
    }

    // ---------------------------------------------------------------------
    // rewind 文件 checkpoint
    // ---------------------------------------------------------------------

    /// 追加一组 checkpoint（同一事务；工具链落库失败后的补写 / `/rewind` 重锚标记使用）。
    ///
    /// 不刷新会话 `updated_at`（它的语义是「最后一条消息的时间」，纯 checkpoint 写入不算
    /// 对话活动，不应把会话顶到列表最前）。
    pub fn append_file_checkpoints(
        &self,
        channel: &str,
        chat_id: &str,
        group_id: i64,
        checkpoints: &[FileCheckpointRecord],
    ) -> Result<()> {
        if checkpoints.is_empty() {
            return Ok(());
        }
        self.db.transaction(|tx| {
            let sid = ensure_session_untouched(tx, channel, chat_id)?;
            // 独立落库路径（cron / 取消清理的 flush）：无同事务消息可锚，anchor 为 None。
            insert_checkpoints(tx, sid, group_id, checkpoints, None)
        })
    }

    /// 条件版 checkpoint 独立落库：会话行被删除/重建后拒绝写入新会话。
    pub fn append_file_checkpoints_conditioned(
        &self,
        channel: &str,
        chat_id: &str,
        expected_record: i64,
        group_id: i64,
        checkpoints: &[FileCheckpointRecord],
    ) -> Result<()> {
        if checkpoints.is_empty() {
            return Ok(());
        }
        self.db.transaction(|tx| {
            let actual = session_id(tx, channel, chat_id)?;
            if actual != Some(expected_record) {
                return Err(StoreError::Other(
                    "会话记录已变化（删除或重建），本轮 checkpoint 不写入新会话".into(),
                ));
            }
            insert_checkpoints(tx, expected_record, group_id, checkpoints, None)
        })
    }

    /// 该会话全部 checkpoint（含 `before` 正文），按行 id 升序（= 时间序）。
    pub fn load_file_checkpoints(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<Vec<FileCheckpointRecord>> {
        self.load_file_checkpoints_from(channel, chat_id, 0)
    }

    /// 行 id `>= min_id` 的 checkpoint（含 `before` 正文），按行 id 升序。回滚集只需要
    /// 从选点行起的正文，更早的 checkpoint 不必读进内存。
    pub fn load_file_checkpoints_from(
        &self,
        channel: &str,
        chat_id: &str,
        min_id: i64,
    ) -> Result<Vec<FileCheckpointRecord>> {
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            let mut stmt = conn.prepare(
                "SELECT id, group_id, path, before, before_hash, after_hash, is_rewind, \
                 anchor_message_id FROM file_checkpoint WHERE session_id = ?1 AND id >= ?2 \
                 ORDER BY id",
            )?;
            let rows = stmt.query_map(params![sid, min_id], |row| {
                Ok(FileCheckpointRecord {
                    id: row.get(0)?,
                    group_id: row.get(1)?,
                    path: row.get(2)?,
                    before: row.get(3)?,
                    before_hash: row.get(4)?,
                    after_hash: row.get(5)?,
                    is_rewind: row.get::<_, i64>(6)? != 0,
                    anchor_message_id: row.get(7)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 行 id 在 `[min_id, max_id]` 内的 assistant(tool_calls) 行的工具调用侧表记录，
    /// 按行 id 归组（面板快照 / 增量批次的列表级充实：skill 徽标、耗时、成败）。
    /// 坏 meta 行告警跳过。
    pub fn load_tool_call_metas(
        &self,
        channel: &str,
        chat_id: &str,
        min_id: i64,
        max_id: i64,
    ) -> Result<HashMap<i64, Vec<ToolCallMetaRecord>>> {
        if min_id > max_id {
            return Ok(HashMap::new());
        }
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(HashMap::new());
            };
            let mut stmt = conn.prepare_cached(
                "SELECT message_id, meta FROM tool_call_meta \
                 WHERE session_id = ?1 AND message_id BETWEEN ?2 AND ?3 ORDER BY rowid",
            )?;
            let rows = stmt.query_map(params![sid, min_id, max_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out: HashMap<i64, Vec<ToolCallMetaRecord>> = HashMap::new();
            for row in rows {
                let (message_id, raw) = row?;
                if let Some(meta) = parse_tool_call_meta(message_id, &raw) {
                    out.entry(message_id).or_default().push(meta);
                }
            }
            Ok(out)
        })
    }

    /// 批量读取行区间内的模型元数据（行 id → 记录）。与 [`Self::load_tool_call_metas`]
    /// 同口径：侧表读不到只降级，历史加载不失败。
    pub fn load_model_metas(
        &self,
        channel: &str,
        chat_id: &str,
        min_id: i64,
        max_id: i64,
    ) -> Result<HashMap<i64, ModelMetaRecord>> {
        if min_id > max_id {
            return Ok(HashMap::new());
        }
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(HashMap::new());
            };
            let mut stmt = conn.prepare_cached(
                "SELECT message_id, provider, model, effort, web_search, usage FROM message_model_meta \
                 WHERE session_id = ?1 AND message_id BETWEEN ?2 AND ?3",
            )?;
            let rows = stmt.query_map(params![sid, min_id, max_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })?;
            let mut out: HashMap<i64, ModelMetaRecord> = HashMap::new();
            for row in rows {
                let (message_id, provider, model, effort, web_search, usage) = row?;
                out.insert(
                    message_id,
                    ModelMetaRecord {
                        provider,
                        model,
                        effort,
                        web_search: web_search != 0,
                        usage: usage.as_deref().and_then(|s| serde_json::from_str(s).ok()),
                    },
                );
            }
            Ok(out)
        })
    }

    /// 一条 assistant(tool_calls) 行的工具链详情（展开面板）：入参行 + 紧随其后的
    /// tool_result 载体 + 侧表 + 锚在载体上的文件 checkpoint。
    ///
    /// `None` = 该行不存在 / 不属于该会话 / 不是含工具调用的 assistant 行。载体缺失
    /// （fork 以 tool_use 行为锚复制、链写入中断）时 `results` 为空而非报错。
    pub fn load_tool_chain_detail(
        &self,
        channel: &str,
        chat_id: &str,
        assistant_id: i64,
    ) -> Result<Option<ToolChainDetail>> {
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(None);
            };
            let assistant = conn
                .query_row(
                    "SELECT id, data FROM message WHERE session_id = ?1 AND id = ?2",
                    params![sid, assistant_id],
                    row_to_message,
                )
                .optional()?
                .flatten();
            let Some(assistant) = assistant else {
                return Ok(None);
            };
            if !assistant.has_tool_calls() {
                return Ok(None);
            }
            // 载体 = 会话内紧随其后的一行（工具链同事务写入，t == a + 1 在会话内成立；
            // 跨会话并发落库会让全局 id 不连续，所以按「本会话下一行」取）。
            let carrier = conn
                .query_row(
                    "SELECT id, data FROM message WHERE session_id = ?1 AND id > ?2 \
                     ORDER BY id LIMIT 1",
                    params![sid, assistant_id],
                    row_to_message,
                )
                .optional()?
                .flatten()
                .filter(|m| m.is_tool_result_carrier());
            let results = carrier
                .as_ref()
                .map(|m| {
                    m.content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::ToolResult {
                                tool_use_id,
                                content,
                                is_error,
                            } => Some(ToolResultDetail {
                                tool_use_id: tool_use_id.clone(),
                                content: content.clone(),
                                is_error: *is_error,
                            }),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut stmt = conn.prepare_cached(
                "SELECT meta FROM tool_call_meta WHERE session_id = ?1 AND message_id = ?2 \
                 ORDER BY rowid",
            )?;
            let metas = stmt
                .query_map(params![sid, assistant_id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
                .iter()
                .filter_map(|raw| parse_tool_call_meta(assistant_id, raw))
                .collect();
            let checkpoints = match carrier.as_ref() {
                Some(carrier) => {
                    let mut stmt = conn.prepare_cached(
                        "SELECT id, group_id, path, before, before_hash, after_hash, is_rewind, \
                         anchor_message_id FROM file_checkpoint \
                         WHERE session_id = ?1 AND anchor_message_id = ?2 ORDER BY id",
                    )?;
                    let rows = stmt.query_map(params![sid, carrier.id], |row| {
                        Ok(FileCheckpointRecord {
                            id: row.get(0)?,
                            group_id: row.get(1)?,
                            path: row.get(2)?,
                            before: row.get(3)?,
                            before_hash: row.get(4)?,
                            after_hash: row.get(5)?,
                            is_rewind: row.get::<_, i64>(6)? != 0,
                            anchor_message_id: row.get(7)?,
                        })
                    })?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                }
                None => Vec::new(),
            };
            Ok(Some(ToolChainDetail {
                assistant,
                results,
                metas,
                checkpoints,
            }))
        })
    }

    /// 该会话全部 checkpoint 的元数据（不含 `before` 正文），按行 id 升序。
    pub fn load_file_checkpoint_meta(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<Vec<FileCheckpointMeta>> {
        self.db.with(|conn| {
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            let mut stmt = conn.prepare(
                "SELECT id, group_id, path, before_hash, after_hash, is_rewind, \
                 anchor_message_id FROM file_checkpoint WHERE session_id = ?1 ORDER BY id",
            )?;
            let rows = stmt.query_map(params![sid], |row| {
                Ok(FileCheckpointMeta {
                    id: row.get(0)?,
                    group_id: row.get(1)?,
                    path: row.get(2)?,
                    before_hash: row.get(3)?,
                    after_hash: row.get(4)?,
                    is_rewind: row.get::<_, i64>(5)? != 0,
                    anchor_message_id: row.get(6)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    // ---------------------------------------------------------------------
    // usage 锚点
    // ---------------------------------------------------------------------

    pub fn load_usage_anchor(
        &self,
        channel: &str,
        chat_id: &str,
        cron_job_id: &str,
    ) -> Result<Option<UsageAnchorRecord>> {
        self.db.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT total_tokens, anchor_message_id FROM usage_anchor \
                     WHERE channel = ?1 AND chat_id = ?2 AND cron_job_id = ?3",
                    params![channel, chat_id, cron_job_id],
                    |row| {
                        Ok(UsageAnchorRecord {
                            total_tokens: row.get::<_, i64>(0)?.max(0) as usize,
                            anchor_message_id: row.get(1)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    pub fn save_usage_anchor(
        &self,
        channel: &str,
        chat_id: &str,
        cron_job_id: &str,
        anchor: &UsageAnchorRecord,
    ) -> Result<()> {
        self.db.with(|conn| {
            conn.execute(
                "INSERT INTO usage_anchor(channel, chat_id, cron_job_id, total_tokens, \
                 anchor_message_id, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT(channel, chat_id, cron_job_id) DO UPDATE SET \
                 total_tokens = excluded.total_tokens, \
                 anchor_message_id = excluded.anchor_message_id, \
                 updated_at = excluded.updated_at",
                params![
                    channel,
                    chat_id,
                    cron_job_id,
                    anchor.total_tokens as i64,
                    anchor.anchor_message_id,
                    now_ms()
                ],
            )?;
            Ok(())
        })
    }

    pub fn delete_usage_anchor(
        &self,
        channel: &str,
        chat_id: &str,
        cron_job_id: &str,
    ) -> Result<()> {
        self.db.with(|conn| {
            conn.execute(
                "DELETE FROM usage_anchor WHERE channel = ?1 AND chat_id = ?2 AND cron_job_id = ?3",
                params![channel, chat_id, cron_job_id],
            )?;
            Ok(())
        })
    }
}

// -------------------------------------------------------------------------
// SQL 辅助
// -------------------------------------------------------------------------

fn role_name(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

pub(crate) fn session_id(conn: &Connection, channel: &str, chat_id: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
            params![channel, chat_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// 派生标题来源（连接级；列表快照与 [`SessionStore::session_first_user_title`] 共用）：
/// 首条非摘要、非工具结果的用户文本，截 60 字。
pub(super) fn first_user_title_from_conn(
    conn: &Connection,
    channel: &str,
    chat_id: &str,
) -> Result<String> {
    const CONTEXT_SUMMARY_PREFIX: &str = "[CONTEXT COMPACTION";
    let Some(sid) = session_id(conn, channel, chat_id)? else {
        return Ok(String::new());
    };
    // 与回放/面板历史同一套 JSON 防护（REPLAYABLE_FILTER_SQL）：旧版兼容的字符串
    // content（`"plain string"`）与手改坏的行都不会让 json_extract 报错——否则一条
    // 旧消息就能让整个会话列表加载失败。
    let messages = query_messages(
        conn,
        &format!(
            "SELECT id, data FROM message WHERE session_id = ?1 AND role = 'user'              AND {REPLAYABLE_FILTER_SQL} ORDER BY id LIMIT ?2"
        ),
        params![sid, 8_i64],
    )?;
    for msg in messages {
        for block in &msg.content {
            if let ContentBlock::Text { text } = block {
                let text = text.trim();
                if text.is_empty() || text.starts_with(CONTEXT_SUMMARY_PREFIX) {
                    continue;
                }
                return Ok(text.chars().take(60).collect());
            }
        }
    }
    Ok(String::new())
}

/// 会话摘要列表（连接级；[`SessionStore::list_sessions`] 与列表快照共用）。
pub(super) fn summaries_from_conn(
    conn: &Connection,
    channel: Option<&str>,
) -> Result<Vec<SessionSummary>> {
    let sql = "SELECT s.id, s.channel, s.chat_id, s.archived_at, s.created_at, s.updated_at, \
               (SELECT count(*) FROM message m WHERE m.session_id = s.id), \
               (SELECT message_id FROM local_unread WHERE session_id = s.id) \
               FROM session s WHERE (?1 IS NULL OR s.channel = ?1) \
               ORDER BY s.updated_at DESC, s.id DESC";
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![channel], row_to_summary)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn row_to_summary(row: &Row<'_>) -> rusqlite::Result<SessionSummary> {
    Ok(SessionSummary {
        row_id: row.get(0)?,
        unread_reply_id: row.get(7)?,
        channel: row.get(1)?,
        chat_id: row.get(2)?,
        archived: row.get::<_, Option<i64>>(3)?.is_some(),
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        message_count: row.get::<_, i64>(6)?.max(0) as u32,
    })
}

impl SessionStore {
    /// 会话行主键（不存在返回 None）。删除前校验，防止同 chat_id 的重建记录被旧操作误删。
    pub fn session_row_id(&self, channel: &str, chat_id: &str) -> Result<Option<i64>> {
        self.db.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }
}

/// 与回复同事务写入。通用消息追加、分叉和同步复制都不走这里。
pub(crate) fn mark_reply_unread_tx(
    tx: &Connection,
    channel: &str,
    chat_id: &str,
    session_id: i64,
    message_id: i64,
    message: &Message,
) -> Result<()> {
    if channel != "desktop"
        || chat_id.starts_with("grp-")
        || message.role != Role::Assistant
        || message.has_tool_calls()
        || !message
            .content
            .iter()
            .filter_map(ContentBlock::as_text)
            .any(|s| !s.trim().is_empty())
    {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO local_unread(session_id, message_id) VALUES (?1, ?2) \
         ON CONFLICT(session_id) DO UPDATE SET message_id = excluded.message_id",
        params![session_id, message_id],
    )?;
    Ok(())
}

/// 在调用方事务内把阶段行标记为 goal_stage 并绑定聚合回复行 id。
fn mark_goal_stage_rows_tx(
    tx: &Connection,
    session_id: i64,
    aggregate_message_id: i64,
    message_ids: &[i64],
) -> Result<()> {
    if message_ids.is_empty() {
        return Ok(());
    }
    for message_id in message_ids {
        tx.execute(
            "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, turn_kind, \
             summary_provenance, goal_stage_of) \
             SELECT id, session_id, 'internal', 'tool', 'goal_stage', ?3 FROM message \
             WHERE id = ?1 AND session_id = ?2 AND role = 'assistant'",
            params![message_id, session_id, aggregate_message_id.to_string()],
        )?;
    }
    Ok(())
}

/// 按元数据种类写入 message_meta（普通 conditioned 与重试幂等写入共用同一实现）。
fn apply_message_meta_kind(
    tx: &Connection,
    sid: i64,
    message_id: i64,
    kind: Option<&str>,
) -> Result<()> {
    let Some(kind) = kind else {
        return Ok(());
    };
    if kind == "goal_stage" {
        tx.execute(
            "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, turn_kind, summary_provenance) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![message_id, sid, "internal", "tool", Some("goal_stage")],
        )?;
        return Ok(());
    }
    let meta = match kind {
        "user_chat" => Some(crate::web_store::MessageMeta::user_chat()),
        "assistant_chat" => Some(crate::web_store::MessageMeta::assistant_chat()),
        "assistant_internal" => Some(crate::web_store::MessageMeta::assistant_internal()),
        _ => None,
    };
    if let Some(meta) = meta {
        tx.execute(
            "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, turn_kind, summary_provenance) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                message_id,
                sid,
                meta.source.as_str(),
                meta.turn_kind.as_str(),
                meta.summary_provenance.map(|value| value.as_str())
            ],
        )?;
    }
    Ok(())
}

/// 成功写入消息后刷新会话活动时间（与 ensure_session 的 max 语义一致）。
fn touch_session(conn: &Connection, sid: i64) -> Result<()> {
    let now = now_ms();
    conn.execute(
        "UPDATE session SET updated_at = max(updated_at, ?1) WHERE id = ?2",
        params![now, sid],
    )?;
    Ok(())
}

/// 取（或创建）会话行并刷新 `updated_at`（追加消息时使用）。
///
/// `updated_at` 取 `max(旧值, now)`：时钟回拨不会让会话在列表里倒退（对齐 ZCode
/// `max(time_updated, ?)`）。
pub(crate) fn ensure_session(conn: &Connection, channel: &str, chat_id: &str) -> Result<i64> {
    let now = now_ms();
    conn.execute(
        "INSERT INTO session(channel, chat_id, created_at, updated_at, has_web_origin) VALUES (?1, ?2, ?3, ?3, 0) \
         ON CONFLICT(channel, chat_id) DO UPDATE SET \
         updated_at = max(session.updated_at, excluded.updated_at)",
        params![channel, chat_id, now],
    )?;
    session_id(conn, channel, chat_id)?
        .ok_or_else(|| StoreError::Other(format!("会话行创建后不可见: {channel}/{chat_id}")))
}

/// 取（或创建）会话行但不刷新 `updated_at`（纯 checkpoint 写入等非对话活动）。
fn ensure_session_untouched(conn: &Connection, channel: &str, chat_id: &str) -> Result<i64> {
    if let Some(sid) = session_id(conn, channel, chat_id)? {
        return Ok(sid);
    }
    let now = now_ms();
    conn.execute(
        "INSERT INTO session(channel, chat_id, created_at, updated_at, has_web_origin) VALUES (?1, ?2, ?3, ?3, 0) \
         ON CONFLICT(channel, chat_id) DO NOTHING",
        params![channel, chat_id, now],
    )?;
    session_id(conn, channel, chat_id)?
        .ok_or_else(|| StoreError::Other(format!("会话行创建后不可见: {channel}/{chat_id}")))
}

/// 最后一个 compaction boundary 行:`(id, 已解析 meta)`。
///
/// 只认 meta 真为 compaction 形态的行(`meta` 列还装其它种类,如 fork 告知行)——
/// 裸 `meta IS NOT NULL` 会把最新一条任意 meta 行误当 boundary:视图拼接退化成完整
/// 历史、boundary 锚点校验被静默跳过。
fn latest_boundary(conn: &Connection, sid: i64) -> Result<Option<(i64, CompactionMeta)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, meta FROM message WHERE session_id = ?1 AND meta IS NOT NULL \
         ORDER BY id DESC LIMIT 32",
    )?;
    let rows = stmt.query_map(params![sid], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, raw): (i64, String) = row?;
        if let Some(meta) = CompactionMeta::parse(&raw) {
            return Ok(Some((id, meta)));
        }
    }
    Ok(None)
}

/// 该 id 是否是本会话的一条普通消息行（非 compaction boundary）。
///
/// `meta` 列里非 compaction 形态的行（如 fork 告知行）也是模型可见的普通行，
/// 可作压缩锚点（head_until / tail_from 落在它上合法）；boundary 行不行——
/// 视图拼接按它切三段，锚到它会让保留窗口错切。
fn plain_message_exists(conn: &Connection, sid: i64, id: i64) -> Result<bool> {
    let meta: Option<Option<String>> = conn
        .query_row(
            "SELECT meta FROM message WHERE session_id = ?1 AND id = ?2",
            params![sid, id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(meta.is_some_and(|meta| match meta {
        None => true,
        Some(raw) => CompactionMeta::parse(&raw).is_none(),
    }))
}

/// `append_compaction` 的锚点校验（见其文档）。
fn validate_compaction_anchors(
    conn: &Connection,
    sid: i64,
    head_until: Option<i64>,
    tail_from: i64,
) -> Result<()> {
    if !plain_message_exists(conn, sid, tail_from)? {
        return Err(StoreError::Other(format!(
            "compaction 锚点非法：tail_from={tail_from} 不是本会话的普通消息"
        )));
    }
    if let Some(head_until) = head_until {
        if !plain_message_exists(conn, sid, head_until)? {
            return Err(StoreError::Other(format!(
                "compaction 锚点非法：head_until={head_until} 不是本会话的普通消息"
            )));
        }
    }
    if let Some((prev_id, prev)) = latest_boundary(conn, sid)? {
        if tail_from < prev.tail_from {
            return Err(StoreError::Other(format!(
                "compaction 锚点非法：tail_from={tail_from} 回退到上一 boundary（id={prev_id}）\
                 的尾窗起点 {} 之前，已摘要的中段会复活",
                prev.tail_from
            )));
        }
        if let Some(head_until) = head_until {
            if prev
                .head_until
                .is_none_or(|prev_head| head_until > prev_head)
            {
                return Err(StoreError::Other(format!(
                    "compaction 锚点非法：head_until={head_until} 超出上一 boundary（id={prev_id}）\
                     的受保护头部 {:?}",
                    prev.head_until
                )));
            }
        }
    }
    Ok(())
}

/// 把消息里的附件副本登记为**本会话实例**的读取所有权（R20-01）。
///
/// 路径形态 `.attachments/{send_id}/{index}/{leaf}`；只看 `AttachmentRef` 块，
/// 与用户行同一事务写入。分叉复制走独立 INSERT，不经这里——分支不继承父会话许可。
pub(crate) fn record_attachment_owners(
    tx: &rusqlite::Connection,
    session_id: i64,
    message: &Message,
) -> Result<()> {
    for block in &message.content {
        let ContentBlock::AttachmentRef {
            path,
            size,
            sha256,
            send_id,
            ..
        } = block
        else {
            continue;
        };
        if send_id.is_empty() {
            continue;
        }
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() != 4 || parts[0] != ".attachments" || parts[1] != send_id {
            continue;
        }
        let Ok(index) = parts[2].parse::<i64>() else {
            continue;
        };
        if parts[3].is_empty() {
            continue;
        }
        tx.execute(
            "INSERT OR REPLACE INTO attachment_owner(session_id, send_id, idx, file_name, sha256, size)              VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![session_id, send_id, index, parts[3], sha256, *size as i64],
        )?;
    }
    Ok(())
}

/// 事务内的模型元数据写入（`message_model_meta` 侧表）：web_store 的组合追加
/// 方法（消息行 + 侧表同事务）共用。
pub(crate) fn insert_model_meta(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
    meta: &ModelMetaRecord,
) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO message_model_meta(message_id, session_id, provider, model, effort, web_search, usage) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            message_id,
            session_id,
            meta.provider,
            meta.model,
            meta.effort,
            meta.web_search as i64,
            meta.usage.as_ref().map(serde_json::to_string).transpose()?,
        ],
    )?;
    Ok(())
}

pub(crate) fn insert_message(
    conn: &Connection,
    session_id: i64,
    message: &Message,
    meta: Option<&str>,
) -> Result<i64> {
    let mut msg = message.clone();
    // id 以行主键为准，`data` 里不存。
    msg.id = 0;
    if msg.ts == 0 {
        msg.ts = Utc::now().timestamp();
    }
    let data = serde_json::to_string(&msg)?;
    conn.execute(
        "INSERT INTO message(session_id, role, ts, data, meta) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![session_id, role_name(&msg.role), msg.ts, data, meta],
    )?;
    Ok(conn.last_insert_rowid())
}

fn insert_checkpoints(
    conn: &Connection,
    session_id: i64,
    group_id: i64,
    checkpoints: &[FileCheckpointRecord],
    anchor_message_id: Option<i64>,
) -> Result<()> {
    if checkpoints.is_empty() {
        return Ok(());
    }
    let mut stmt = conn.prepare_cached(
        "INSERT INTO file_checkpoint(session_id, group_id, path, before, before_hash, \
         after_hash, is_rewind, anchor_message_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for cp in checkpoints {
        // 单条记录可自带 group_id（`/rewind` 的重锚标记用独立分组）；0 则跟随参数。
        let gid = if cp.group_id != 0 {
            cp.group_id
        } else {
            group_id
        };
        // 记录自带 anchor 时用它，否则继承事务级（工具链同事务的 tool_result 消息 id）。
        // 重锚标记本身无锚：它走 `append_file_checkpoints`，事务级也是 None。
        let anchor = cp.anchor_message_id.or(anchor_message_id);
        stmt.execute(params![
            session_id,
            gid,
            cp.path,
            cp.before,
            cp.before_hash,
            cp.after_hash,
            cp.is_rewind as i64,
            anchor
        ])?;
    }
    Ok(())
}

/// 工具调用侧表写入（与工具链同事务）。`INSERT OR REPLACE`：同一行内 provider 重复
/// tool_use id 时后者覆盖，不让主链写入因侧表失败。
fn insert_tool_call_metas(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
    metas: &[ToolCallMetaRecord],
) -> Result<()> {
    if metas.is_empty() {
        return Ok(());
    }
    let mut stmt = conn.prepare_cached(
        "INSERT OR REPLACE INTO tool_call_meta(session_id, message_id, tool_use_id, meta) \
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for meta in metas {
        let raw = serde_json::to_string(meta)?;
        stmt.execute(params![session_id, message_id, meta.tool_use_id, raw])?;
    }
    Ok(())
}

fn parse_tool_call_meta(message_id: i64, raw: &str) -> Option<ToolCallMetaRecord> {
    match serde_json::from_str::<ToolCallMetaRecord>(raw) {
        Ok(meta) => Some(meta),
        Err(e) => {
            tracing::warn!("tool_call_meta 行解析失败，已跳过: message_id={message_id} err={e}");
            None
        }
    }
}

fn parse_message(id: i64, data: &str) -> Option<Message> {
    match serde_json::from_str::<Message>(data) {
        Ok(mut m) => {
            m.id = id;
            Some(m)
        }
        Err(e) => {
            tracing::warn!("message 行解析失败，已跳过: id={id} err={e}");
            None
        }
    }
}

/// 线上旧版允许降级占位随消息链传输，但占位永远不能作为阶段抑制依据。
pub fn assistant_row_displayable(data: &str) -> bool {
    displayable_assistant(data).is_some()
}

/// 只有可完整解码且桌面能展示的真实助手正文才可吸收阶段行。同步和本机查询共用。
pub fn assistant_row_replayable(data: &str) -> bool {
    displayable_assistant(data).is_some_and(|message| {
        !matches!(message.content.as_slice(), [ContentBlock::Text { text }] if text == "（这条消息的内容无法同步）")
    })
}

fn displayable_assistant(data: &str) -> Option<Message> {
    // Message 兼容老式字符串/对象正文，但它们不能充当阶段聚合证明。
    #[derive(serde::Deserialize)]
    struct BlockArray {
        content: Vec<HashMap<String, serde::de::IgnoredAny>>,
    }
    if serde_json::from_str::<BlockArray>(data)
        .ok()?
        .content
        .is_empty()
    {
        return None;
    }
    let message = serde_json::from_str::<Message>(data).ok()?;
    if message.role != Role::Assistant
        || message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
    {
        return None;
    }
    let visible = message.content.iter().any(|block| match block {
        ContentBlock::Text { text }
        | ContentBlock::Reasoning {
            reasoning_content: text,
            ..
        } => !text
            .trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r'])
            .is_empty(),
        ContentBlock::ToolUse { .. } => true,
        _ => false,
    });
    visible.then_some(message)
}

// 回放、导出与增量共用同一判定。只认同会话内严格在后的聚合行与规范十进制 id。
// 未解析的 gid、损坏或不可见的聚合行都不能隐藏阶段正文。
macro_rules! goal_stage_suppressed_sql {
    () => {
        "EXISTS (SELECT 1 FROM message_meta mm \
         JOIN message agg ON agg.id = CAST(mm.goal_stage_of AS INTEGER) \
         WHERE mm.message_id = message.id AND mm.session_id = message.session_id \
           AND mm.source = 'internal' AND mm.summary_provenance = 'goal_stage' \
           AND message.meta IS NULL AND message.role = 'assistant' \
           AND mm.goal_stage_of = CAST(agg.id AS TEXT) \
           AND agg.session_id = message.session_id AND agg.role = 'assistant' \
           AND agg.meta IS NULL AND agg.id > message.id \
           AND rclaw_assistant_replayable(agg.data))"
    };
}
const GOAL_STAGE_SUPPRESSED_SQL: &str = goal_stage_suppressed_sql!();

/// 某会话当前被聚合回复吸收隐藏的【完整】阶段行 id 集合（升序）。快照与行级增量
/// 共用同一查询（codex R10 #64）：必须与调用方处于同一读快照/连接，保证
/// 「消息窗口 + 游标 + 完整隐藏集合」原子一致。
fn suppressed_stage_ids_on(conn: &Connection, session_id: i64) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT message.id FROM message WHERE message.session_id = ?1 \
         AND {GOAL_STAGE_SUPPRESSED_SQL} ORDER BY message.id"
    ))?;
    let rows = stmt.query_map(params![session_id], |row| row.get::<_, i64>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 「可回放行」筛选（SQL 片段）：排除 compaction boundary（`meta IS NOT NULL`）、
/// `role=tool` 与 tool_result 载体。回放 / 面板历史 / 快照 / 增量共用同一口径，
/// 消费游标才成立——被它筛掉的行视为已消费，不进任何批次。
const REPLAYABLE_FILTER_SQL: &str = concat!(
    "meta IS NULL AND role IN ('user', 'assistant') AND NOT ",
    goal_stage_suppressed_sql!(),
    " AND CASE WHEN json_valid(message.data) \
        THEN NOT EXISTS (SELECT 1 FROM json_each(message.data, '$.content') AS b \
                         WHERE CASE WHEN b.type = 'object' \
                         THEN json_extract(b.value, '$.type') END = 'tool_result') \
        ELSE 0 END"
);

/// 尾部窗口查询（连接上执行，不含字节裁剪）：最近 `max_msgs` 条可回放行，id 升序。
fn transcript_tail_on(conn: &Connection, session_id: i64, max_msgs: usize) -> Result<Vec<Message>> {
    query_messages(
        conn,
        &format!(
            "SELECT id, data FROM ( \
                 SELECT id, data FROM message WHERE session_id = ?1 AND {REPLAYABLE_FILTER_SQL} \
                 ORDER BY id DESC LIMIT ?2 \
             ) ORDER BY id"
        ),
        params![session_id, max_msgs.max(1) as i64],
    )
}

/// 向前翻页核心（连接上执行，调用方持同一读快照）：取 `id < before_id` 的可回放行
/// 按 id 降序最多 `max_msgs` 条，从新到旧累计字节（至少保留一条），再转升序。
/// `oldest_id` 是本页实际消费区间下界：有消息 = 本页最早一条的行 id；本页全被
/// 坏行/空投影跳过 = 已扫描到的最旧原始行 id（让扫描边界前进、不空页循环）。
/// `has_older` 用存在性查询确认（不把「恰好取满」误报为还有更早）。
fn chat_page_before_on(
    conn: &Connection,
    session_id: i64,
    before_id: i64,
    max_msgs: usize,
    max_bytes: usize,
) -> Result<(Vec<Message>, i64, bool)> {
    let limit = max_msgs.max(1) as i64;
    let mut kept_desc: Vec<Message> = Vec::new();
    let mut used = 0usize;
    let mut scanned_min: Option<i64> = None;
    let mut raw_count: i64 = 0;
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT id, data FROM message WHERE session_id = ?1 AND id < ?2 AND              {REPLAYABLE_FILTER_SQL} ORDER BY id DESC LIMIT ?3"
        ))?;
        let mut rows = stmt.query(params![session_id, before_id, limit])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let data: String = row.get(1)?;
            raw_count += 1;
            scanned_min = Some(id);
            let Some(message) = parse_message(id, &data) else {
                if raw_count >= limit {
                    break;
                }
                continue;
            };
            let size = serde_json::to_string(&message)
                .map(|text| text.len())
                .unwrap_or(usize::MAX);
            let total = used.saturating_add(size);
            if total > max_bytes && !kept_desc.is_empty() {
                // 这一行留给下一页：不推进下界，避免预算外多读被跳过。
                scanned_min = kept_desc.last().map(|m| m.id);
                break;
            }
            used = total;
            kept_desc.push(message);
            if raw_count >= limit {
                break;
            }
        }
    }
    // 轮次边界：切点落在助手/思考/工具行时，向前补齐同一轮的其余行直到用户
    // 提问（受字节预算约束）；预算不足才允许从轮中分段，由前端提示。
    let mut boundary_guard = 0usize;
    loop {
        boundary_guard += 1;
        if boundary_guard > 400 {
            break;
        }
        let Some(oldest) = kept_desc.last() else {
            break;
        };
        if oldest.role == Role::User || oldest.id <= 0 {
            break;
        }
        let candidate: Option<(i64, String)> = conn
            .query_row(
                &format!(
                    "SELECT id, data FROM message WHERE session_id = ?1 AND id < ?2 AND \
                     {REPLAYABLE_FILTER_SQL} ORDER BY id DESC LIMIT 1"
                ),
                params![session_id, oldest.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((id, data)) = candidate else {
            break;
        };
        let Some(message) = parse_message(id, &data) else {
            // 坏行无法构成边界；保留当前页，避免陷入空扫描。
            break;
        };
        let size = serde_json::to_string(&message)
            .map(|text| text.len())
            .unwrap_or(usize::MAX);
        let total = used.saturating_add(size);
        if total > max_bytes && !kept_desc.is_empty() {
            break;
        }
        used = total;
        kept_desc.push(message.clone());
        if message.role == Role::User {
            break;
        }
    }
    // 本页最早一行若不是用户提问，说明字节/条数预算把最旧一轮截在中间；只要页内
    // 还有更新的完整轮次，就把这段不完整旧轮留给下一页（下一页从该用户提问前
    // 取），避免整轮明明能放进下一页却被拆开。页内无任何完整轮次时（该轮自身
    // 超过预算）才允许从轮中分段。
    if kept_desc
        .last()
        .is_some_and(|oldest| oldest.role != Role::User)
    {
        if let Some(last_user_idx) = kept_desc.iter().rposition(|m| m.role == Role::User) {
            if last_user_idx + 1 < kept_desc.len() {
                kept_desc.truncate(last_user_idx + 1);
            }
        }
    }
    let oldest_id = if let Some(oldest) = kept_desc.last() {
        oldest.id
    } else {
        scanned_min.unwrap_or_default()
    };
    let has_older: Option<i64> = if before_id <= 0 {
        None
    } else {
        conn.query_row(
            &format!(
                "SELECT 1 FROM message WHERE session_id = ?1 AND id < ?2 AND                  {REPLAYABLE_FILTER_SQL} LIMIT 1"
            ),
            params![session_id, oldest_id],
            |row| row.get(0),
        )
        .optional()?
    };
    let mut messages = kept_desc;
    messages.reverse();
    Ok((messages, oldest_id, has_older.is_some()))
}

/// 该会话当前最大消息行 id（无行返回 0）。
fn max_message_id(conn: &Connection, session_id: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM message WHERE session_id = ?1",
        params![session_id],
        |row| row.get(0),
    )?)
}

/// 体积从最新一端往回累计、一次扫过：每条只序列化一次（旧写法每删一条就把整段重新
/// 序列化，面板每次打开都是 O(n²) 的 4 MB 级工作量）。`serialized_size` 失败时返回
/// `usize::MAX` 当「装不下」，饱和加法让它不溢出。至少保留一条。
fn trim_tail_by_bytes(mut msgs: Vec<Message>, max_bytes: usize) -> Vec<Message> {
    let mut keep_from = msgs.len();
    let mut used = 0usize;
    while keep_from > 0 {
        let size = serialized_size(std::slice::from_ref(&msgs[keep_from - 1]));
        let total = used.saturating_add(size);
        if total > max_bytes && keep_from < msgs.len() {
            break;
        }
        used = total;
        keep_from -= 1;
    }
    msgs.drain(..keep_from);
    msgs
}

fn row_to_message(row: &Row<'_>) -> rusqlite::Result<Option<Message>> {
    let id: i64 = row.get(0)?;
    let data: String = row.get(1)?;
    Ok(parse_message(id, &data))
}

fn query_messages<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<Message>> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map(params, row_to_message)?;
    let mut out = Vec::new();
    for row in rows {
        if let Some(m) = row? {
            out.push(m);
        }
    }
    Ok(out)
}

/// 原始行 `(id, data)`：只做 I/O，JSON 解析留给 [`parse_rows`] 在连接锁外完成（活动视图
/// 可能有上千行，持锁解析会把同进程其它连接使用方——桌面轮询、turn 的落库——都串在后面）。
fn query_raw<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<(i64, String)>> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map(params, |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 末尾 `limit` 行（按 id 升序返回）：`ORDER BY id DESC LIMIT` 后翻转。
fn query_raw_tail(
    conn: &Connection,
    sql_desc: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<(i64, String)>> {
    let mut rows = query_raw(conn, sql_desc, params)?;
    rows.reverse();
    Ok(rows)
}

/// 把原始行解析成消息（坏行告警跳过）。
fn parse_rows(rows: Vec<(i64, String)>) -> Vec<Message> {
    rows.into_iter()
        .filter_map(|(id, data)| parse_message(id, &data))
        .collect()
}

/// 活动视图的收尾：去头部孤儿 tool_result 载体 → 全历史工具链修复。
/// `load_active` 与 `/compact` 的写前预览共用同一口径。
fn finish_active_view(mut msgs: Vec<Message>) -> Vec<Message> {
    while msgs.first().is_some_and(|m| m.is_tool_result_carrier()) {
        msgs.remove(0);
    }
    repair_tool_chains(msgs)
}

/// 压缩视图里「模型可见行」的过滤条件：普通行 + 分叉告知（`fork_notice`）。
///
/// 分叉告知按设计是要给模型看的（见 [`SessionStore::append_fork_notice`]），只排除
/// boundary 行等内部 meta——否则告知会随第一次压缩从模型上下文里消失。
const MODEL_VISIBLE_ROW: &str = "(meta IS NULL OR meta LIKE '%\"fork_notice\"%')";

/// 活动视图的原始行：按最后一个 compaction boundary 拼接 `head ++ [B] ++ kept ++ after`。
///
/// `head` / `kept` 两段只取模型可见行（普通行 + 分叉告知，见 [`MODEL_VISIBLE_ROW`]）：
/// 更早的 boundary 行若落在区间内会被当成一条普通 user 消息混进视图——它的摘要会连同
/// 当前 boundary 一起进入 prompt，还会让运行时把它当「最新摘要」误判。`after` 段按定义
/// 不含 boundary（B 是最后一个）。
///
/// `limit = Some(n)`：调用方只要视图末尾 n 行（`load_history` 的条数裁剪）——没有 boundary
/// 时直接 `ORDER BY id DESC LIMIT n`；有 boundary 时先取 `after` 段末尾 n 行，够数就不再
/// 读前面三段。结果与读全量再截尾一致。
fn load_active_raw(
    conn: &Connection,
    sid: i64,
    limit: Option<usize>,
) -> Result<Vec<(i64, String)>> {
    let boundary = latest_boundary(conn, sid)?;
    let full_history = |conn: &Connection| -> Result<Vec<(i64, String)>> {
        match limit {
            Some(n) => query_raw_tail(
                conn,
                "SELECT id, data FROM message WHERE session_id = ?1 ORDER BY id DESC LIMIT ?2",
                params![sid, n as i64],
            ),
            None => query_raw(
                conn,
                "SELECT id, data FROM message WHERE session_id = ?1 ORDER BY id",
                params![sid],
            ),
        }
    };
    let Some((boundary_id, meta)) = boundary else {
        return full_history(conn);
    };
    let after = match limit {
        Some(n) => query_raw_tail(
            conn,
            "SELECT id, data FROM message WHERE session_id = ?1 AND id > ?2 \
             ORDER BY id DESC LIMIT ?3",
            params![sid, boundary_id, n as i64],
        )?,
        None => query_raw(
            conn,
            "SELECT id, data FROM message WHERE session_id = ?1 AND id > ?2 ORDER BY id",
            params![sid, boundary_id],
        )?,
    };
    if limit.is_some_and(|n| after.len() >= n) {
        return Ok(after);
    }
    let mut view = Vec::new();
    if let Some(head_until) = meta.head_until {
        view.extend(query_raw(
            conn,
            &format!(
                "SELECT id, data FROM message WHERE session_id = ?1 AND id <= ?2 AND \
                 {MODEL_VISIBLE_ROW} ORDER BY id"
            ),
            params![sid, head_until],
        )?);
    }
    view.extend(query_raw(
        conn,
        "SELECT id, data FROM message WHERE session_id = ?1 AND id = ?2",
        params![sid, boundary_id],
    )?);
    view.extend(query_raw(
        conn,
        &format!(
            "SELECT id, data FROM message WHERE session_id = ?1 AND id >= ?2 AND id < ?3 AND \
             {MODEL_VISIBLE_ROW} ORDER BY id"
        ),
        params![sid, meta.tail_from, boundary_id],
    )?);
    view.extend(after);
    Ok(view)
}

/// 条数 / 体积裁剪 + 孤儿清理 + 工具链修复（旧 JSONL 加载路径的同一套不变量）。
fn trim_history(mut msgs: Vec<Message>, max_msgs: usize, max_bytes: usize) -> Vec<Message> {
    // 1) 只保留最近 max_msgs 条。
    let cap = max_msgs.max(1);
    if msgs.len() > cap {
        msgs.drain(..msgs.len() - cap);
    }

    // 2) 跳过开头连续的孤儿 tool_result 载体。
    while msgs.first().is_some_and(|m| m.is_tool_result_carrier()) {
        msgs.remove(0);
    }

    // 3) 体积二次裁剪：从头移除最旧，直到序列化 <= max_bytes，
    //    每次移除后重新检查孤儿（移除 assistant(tool_calls) 可能产生新孤儿）。
    while serialized_size(&msgs) > max_bytes && msgs.len() > 1 {
        msgs.remove(0);
        while msgs.first().is_some_and(|m| m.is_tool_result_carrier()) {
            msgs.remove(0);
        }
    }

    // 4) 全历史工具链一致性修复：删除任何「无配对 tool_result 的 assistant tool_use」与
    //    「无前序 tool_calls 的孤儿 tool_result」，保证留下的工具链位置相邻且 id 全覆盖。
    repair_tool_chains(msgs)
}

/// 估算 Vec<Message> 序列化后的字节数。
fn serialized_size(msgs: &[Message]) -> usize {
    serde_json::to_string(msgs)
        .map(|s| s.len())
        .unwrap_or(usize::MAX)
}

// -------------------------------------------------------------------------
// 工具链一致性修复（P2：修复「中间损坏的 tool_result 留下非法历史」）
// -------------------------------------------------------------------------

/// 取 assistant 消息里所有 `ToolUse` 的 id（用于工具链配对校验）。
fn tool_use_ids(m: &Message) -> Vec<String> {
    m.content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// 校验 assistant 消息里【每个】 `ToolUse` 是否结构合法，与 `openai_compat::convert_messages`
/// 的 fail-loud 规则一一对应：
/// - `id` 非空：空 id 无法与后续 tool_result 配对（已由调用方另行检测）；
/// - `name` 非空：空 `name` 在 openai_compat 回放时会被拒绝（无法构成合法 tool_calls）；
/// - `input` 为 JSON 对象：`null`/数组/字符串/数字等非对象在回放时会被拒绝
///   （`arguments` 非法或为 `null`），或致工具执行参数错乱。
///
/// 任一 `ToolUse` 不合法，整条 assistant 工具链（含其连续 tool_result）都必须在
/// [`repair_tool_chains`] 中丢弃——否则 [`SessionStore::load_history`] 仍会返回这条坏数据，
/// openai_compat 每一轮构造请求都会失败，用户无法通过继续对话自愈。
fn has_invalid_tool_use(m: &Message) -> bool {
    m.content.iter().any(|b| match b {
        ContentBlock::ToolUse { id, name, input } => {
            id.is_empty() || name.is_empty() || !input.is_object()
        }
        _ => false,
    })
}

/// 取消息里所有「工具结果 id」，用于工具链配对校验。
///
/// **两种形态都抽取（修复 P2）**：
/// 1. `role=user` 里的 `ToolResult` 块 → 取其 `tool_use_id`；
/// 2. `role=tool` 消息 → 取其 `tool_call_id`（OpenAI 兼容协议里工具结果以独立
///    `role=tool` 消息回传，配对 id 存于 `tool_call_id` 字段，而非 content 块）。
///
/// 与 [`Message::is_tool_result_carrier`]（两种形态都判 true）配套：判定「是结果载体」
/// 与「结果 id 是哪些」必须对齐，否则 `repair_tool_chains` 会把 `role=tool` 当成载体、
/// 却取不到 id，配对校验形同虚设，孤儿 `role=tool` 仍可能留下致 400。
fn tool_result_ids(m: &Message) -> Vec<String> {
    // 严格按 role 分支：
    // - `Role::Tool`：配对 id 只认 `tool_call_id` 字段，content 里的 ToolResult 块【不算数】
    //   （OpenAI 兼容协议里 role=tool 的结果 id 存于 tool_call_id）。若 tool_call_id 为空
    //   → 返回空 Vec → repair 判坏链/孤儿丢弃。混合形态（role=tool 同时 content 带 ToolResult）
    //   也只取 tool_call_id，杜绝 content 干扰。
    // - 其它 role（主要是 `Role::User` 携带 ToolResult 块的「结果载体」）：只读 content 里的
    //   ToolResult，不读 tool_call_id（user 消息本就不该用 tool_call_id 配对）。
    //
    // 与 [`Message::is_tool_result_carrier`]（两种形态都判 true）配套：判定「是结果载体」与
    // 「结果 id 是哪些」必须对齐——畸形 role=tool（无 tool_call_id）虽是载体，却取不到合法 id，
    // repair 会据此判坏链，整条工具链丢弃，避免 convert_messages 回放报错。
    match m.role {
        Role::Tool => m
            .tool_call_id
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|id| vec![id.clone()])
            .unwrap_or_default(),
        _ => m
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect(),
    }
}

/// 全历史工具链一致性修复。
///
/// OpenAI 兼容协议的硬约束：一条带 `tool_calls` 的 assistant 消息，必须紧跟若干
/// `role=tool` 消息把【每个】call id 都回答掉，然后才能出现下一条 assistant；反之，
/// 一条 `role=tool`（本仓库里即 user 携带 `ToolResult` 的「结果载体」）若没有前序
/// `assistant(tool_calls)` 声明同名 id，就是孤儿。违反任一方向都会让下一轮请求 400。
///
/// 本函数对整段历史做配对校验，使留下的工具链【位置相邻且 id 全覆盖】：
/// - assistant(tool_calls)：后面必须紧跟【连续若干条】tool_result 载体；结构合法
///   （无外来 id / 重复 id / 坏 tool_use）但覆盖不全时，缺失结果按 ADR-0004 合成
///   aborted 占位补齐（见下），保留整条链；结构损坏才整链丢弃。
/// - tool_result 载体：只有作为前一个 assistant 的连续结果组成员时才保留，否则视为孤儿删除。
///
/// **两类来源的判据（ADR-0004，对既有 fail-loud 的有限修订）**：
/// 1. 「provider 坏响应 / 数据损坏」——tool_use 结构非法（空 id / 重复 id / 空 name /
///    非 object input）、结果载体含外来 id 或重复 id：无法安全归属，维持 fail-loud
///    整链丢弃（用户可通过继续对话自愈，坏数据不进下一轮请求）。
/// 2. 「本地中断导致的缺失 output」——assistant 的 tool_use 结构全部合法，但其后
///    缺少部分/全部结果载体（取消、崩溃、结果行被跳过等本地数据丢失）：合成
///    `[工具执行被中断]` 占位 tool_result 补齐配对。合成占位让压缩前的中间上下文
///    不再整链蒸发，模型下轮明确知道哪些调用没有结果、不会假设调用已完成。
///
/// 为什么是“若干条”而不是“一条”：OpenAI 兼容格式通常是一次 tool call 对应一条
/// `role=tool` 消息。一个 assistant 如果发起两个工具调用，合法历史就是
/// `assistant(tool_calls=[a,b]) -> role=tool(a) -> role=tool(b)`。
///
/// 算法是单次线性扫描：遇到 assistant(tool_calls) 时，从它后面连续收集工具结果，直到
/// 所有 call id 都被覆盖；若遇到非结果消息、缺 id、或出现不属于本 assistant 的结果 id，
/// 按上表分别处理（合成占位 / 整链丢弃），后续结果消息会在自己的分支里作为孤儿被丢弃。
pub fn repair_tool_chains(msgs: Vec<Message>) -> Vec<Message> {
    let mut repaired = Vec::with_capacity(msgs.len());
    let mut i = 0;

    while i < msgs.len() {
        let msg = &msgs[i];

        if msg.has_tool_calls() {
            let needed = tool_use_ids(msg);
            // 与 `openai_compat::convert_messages` 的 fail-loud 规则对齐，逐条校验本
            // assistant 的【每个】ToolUse，任一不合法即视为坏链：
            // 1) `id` 非空、且同一 assistant 内 tool_use id 不重复；
            // 2) `name` 非空；
            // 3) `input` 为 JSON 对象。
            // 检测到坏链时：跳过本 assistant（不 push），其后续连续 tool_result 会在下一轮
            // 循环里因「无合法前序 assistant」被作为孤儿一并删除，从而丢弃整条坏工具链。
            let is_bad_chain = needed.iter().any(|id| id.is_empty())
                || {
                    let unique: std::collections::HashSet<_> = needed.iter().collect();
                    unique.len() != needed.len()
                }
                || has_invalid_tool_use(msg);
            if is_bad_chain {
                i += 1;
                continue;
            }
            let mut answered: Vec<String> = Vec::new();
            let mut end = i + 1;
            let mut valid_chain = true;

            // 从 assistant 后面连续吃掉工具结果。每条结果都必须：
            // 1. 能提取出至少一个 id；
            // 2. 所有 id 都属于当前 assistant 声明的 tool call；
            // 3. 多条结果合并后最终覆盖全部 needed id。
            //
            // 一旦覆盖完成就停止收集；如果后面还有额外 tool_result，它会在下一轮循环里
            // 被当成孤儿删除，而不会污染这条已经完整的合法链。
            while end < msgs.len() && msgs[end].is_tool_result_carrier() {
                let ids = tool_result_ids(&msgs[end]);
                if ids.is_empty() || !ids.iter().all(|id| needed.contains(id)) {
                    valid_chain = false;
                    break;
                }
                // 同一条结果消息【内部】不得携带重复 id——convert_messages 会把它序列化成
                // 两条相同 tool_call_id 的 role=tool 消息，OpenAI 兼容接口通常 400。
                {
                    let unique: std::collections::HashSet<_> = ids.iter().collect();
                    if unique.len() != ids.len() {
                        valid_chain = false;
                        break;
                    }
                }
                // 任一结果 id 已出现在 answered 中 → 重复 tool_result，判坏链。
                if ids.iter().any(|id| answered.contains(id)) {
                    valid_chain = false;
                    break;
                }
                for id in ids {
                    answered.push(id);
                }
                end += 1;

                if needed.iter().all(|id| answered.contains(id)) {
                    break;
                }
            }

            if valid_chain {
                repaired.push(msg.clone());
                for result in &msgs[i + 1..end] {
                    repaired.push(result.clone());
                }
                // A2（ADR-0004）：链结构合法但结果覆盖不全 → 本地中断遗留的缺失输出，
                // 合成 aborted 占位补齐配对，保留整条链。结构损坏（valid_chain=false）维持 fail-loud。
                let missing = needed
                    .iter()
                    .filter(|id| !answered.contains(*id))
                    .cloned()
                    .collect::<Vec<_>>();
                if !missing.is_empty() {
                    tracing::warn!(
                        "工具链结果缺失 {} 个（本地中断遗留），已合成 aborted 占位: {}",
                        missing.len(),
                        missing.join(", ")
                    );
                    repaired.push(synthesize_aborted_tool_results(&missing));
                }
                i = end;
            } else {
                // 坏 assistant 只删除自身；它后面已经读到或尚未读到的结果消息继续进入
                // 下一轮循环，并会因为没有合法前序 assistant 而被作为孤儿删除。
                i += 1;
            }
            continue;
        }

        if msg.is_tool_result_carrier() {
            // 没有被上面的 assistant 分支消费掉的结果载体，一律是孤儿或多余结果。
            i += 1;
            continue;
        }

        repaired.push(msg.clone());
        i += 1;
    }

    repaired
}

/// A2：合成占位结果的正文（ADR-0004）。模型读到它即知道该调用没有结果，
/// 不应假设调用已完成；is_error=true 与占位语义一致。
pub const ABORTED_TOOL_RESULT_PLACEHOLDER: &str =
    "[工具执行被中断] 本条工具调用在上一个 turn 被本地中断（用户取消或进程崩溃），未取得执行结果；\
     不要假设该调用已完成，请先用工具核实相关状态后再决策。";

/// 为缺失的工具结果合成 aborted 占位载体（ADR-0004）。
///
/// 只在「assistant 结构合法但结果缺失」的本地中断场景调用；载体形态与运行时
/// 写入的 tool_result 完全一致（user 消息携带 ToolResult 块），可直接回放。
pub fn synthesize_aborted_tool_results(ids: &[String]) -> Message {
    Message {
        id: 0,
        role: Role::User,
        content: ids
            .iter()
            .map(|id| ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content: ABORTED_TOOL_RESULT_PLACEHOLDER.to_string(),
                is_error: true,
            })
            .collect(),
        tool_call_id: None,
        ts: 0,
    }
}

/// 统计 transcript 中 assistant 消息里各工具的调用次数（insights 用）。
pub fn tool_use_counts(messages: &[Message]) -> HashMap<String, u32> {
    let mut counts = HashMap::new();
    for m in messages.iter().filter(|m| m.role == Role::Assistant) {
        for block in &m.content {
            if let ContentBlock::ToolUse { name, .. } = block {
                *counts.entry(name.clone()).or_insert(0) += 1;
            }
        }
    }
    counts
}

// -------------------------------------------------------------------------
// 顶层便捷函数（便于 runtime 直接调用）
// -------------------------------------------------------------------------

/// 追加一条消息，返回分配的 id。
pub fn append_message(
    store: &SessionStore,
    channel: &str,
    chat_id: &str,
    message: &Message,
) -> Result<i64> {
    store.append(channel, chat_id, message)
}

/// 原子追加工具调用链（assistant + tool_result），返回两条的 id。
pub fn append_tool_chain(
    store: &SessionStore,
    channel: &str,
    chat_id: &str,
    asst: &Message,
    tool_result: &Message,
) -> Result<(i64, i64)> {
    store.append_tool_chain(channel, chat_id, asst, tool_result)
}

/// 加载历史。
pub fn load_history(
    store: &SessionStore,
    channel: &str,
    chat_id: &str,
    max_msgs: usize,
    max_bytes: usize,
) -> Result<Vec<Message>> {
    store.load_history(channel, chat_id, max_msgs, max_bytes)
}

/// 删除单个会话。
pub fn clear_session(store: &SessionStore, channel: &str, chat_id: &str) -> Result<()> {
    store.delete_session(channel, chat_id).map(|_| ())
}

pub(crate) mod goal;
pub mod raw;
pub use goal::{GoalAction, Pause as GoalPause, SessionGoal};
pub use raw::{
    session_title_key, BulkOutcome, BulkPinGuard, MessageOrigin, RawMessageRow, SessionDeleteSync,
};

#[cfg(test)]
mod tests;
