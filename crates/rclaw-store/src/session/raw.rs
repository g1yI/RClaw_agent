//! 多端同步 / 会话包用的原始行原语（`docs/multi-device-sync.md` §7.2、§12.1）。
//!
//! `SessionStore` 的常规写路径给消息盖当前时间、把 `updated_at` 刷到当前时间、只接受
//! `Message`。导入另一台设备上的会话要按原样写行，并且和同步引擎自己的映射、位置更新
//! 在同一个事务里提交——所以这里的自由函数都接受调用方的事务连接，不自己开事务。
//!
//! 现有写路径一行不改；这些函数只被 `rclaw-sync` 调用。

use std::collections::HashMap;
use std::path::PathBuf;

use rusqlite::{params, Connection, OptionalExtension};

use super::{
    artifact_chat_key, fork_lineage_key, insert_model_meta, insert_tool_call_metas,
    parse_tool_call_meta, remove_artifact_dir, session_goal_checkpoint_key,
    session_goal_confirm_key, session_goal_generation_key, session_goal_key,
    session_goal_pending_key, session_goal_pending_uncertain_key, session_id, session_model_key,
    session_pin_key, session_pin_pending_key, validate_compaction_anchors, CompactionMeta,
    ModelMetaRecord, SessionStore, SessionSummary, ToolCallMetaRecord,
};
use crate::db::now_ms;
use crate::{sync_db, Result, StoreError};

/// 会话标题的 kv 键。标题在库里（不在 `desktop_prefs.json`），才能随会话同步；与
/// `session-goal/…`、`session-fork/…` 同一模式，随会话删除 / 全清一并清理。
pub fn session_title_key(channel: &str, chat_id: &str) -> String {
    format!("session-title/{channel}/{chat_id}")
}

/// `message` 表的一行，原样读出（不解析 `data`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawMessageRow {
    pub id: i64,
    pub session_id: i64,
    pub role: String,
    /// Unix 秒。
    pub ts: i64,
    pub data: String,
    pub meta: Option<String>,
}

/// 删除会话时同步侧怎么处理（§7.5）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDeleteSync {
    /// 登记 `session.delete`：其他设备上末条相同的分支随之删除，并进它们的回收站。
    Propagate,
    /// 登记「彻底删除」：其他设备收到后不进回收站。
    Purge,
    /// 不登记：这次删除本身就是在合入远端发来的删除。
    Local,
}

/// 会话里产生于其他设备的消息来源（跨设备续聊说明用，§7.8）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageOrigin {
    pub device_id: String,
    /// 设备名；那台设备的 `device.hello` 还没到时为空。
    pub name: String,
    /// 平台（`windows` / `android` / …）；未知为空。
    pub platform: String,
    pub messages: u32,
}

const FORK_NOTICE_INHERITED: &str = "上面的历史继承自父会话。";
const FORK_NOTICE_TAIL: &str = "\n请从本分叉继续：不要假设分叉点之后的消息在本会话发生过。";

/// 分叉告知行的正文。`parent = Some((父会话 chat_id, 锚点消息 id))` 是本机形态；`None` 是
/// 不含任何本机 id 的规范文本——线上用它，父会话不在本机时落库的也是它。
pub fn fork_notice_text(parent: Option<(&str, i64)>, files_note: &str) -> String {
    match parent {
        Some((parent_chat_id, anchor_message_id)) => format!(
            "【会话分叉】本会话自父会话 `{parent_chat_id}` 的消息 #{anchor_message_id} 分叉而来，\
             {FORK_NOTICE_INHERITED}{files_note}{FORK_NOTICE_TAIL}"
        ),
        None => format!(
            "【会话分叉】本会话自另一个会话分叉而来（父会话不在本机），\
             {FORK_NOTICE_INHERITED}{files_note}{FORK_NOTICE_TAIL}"
        ),
    }
}

/// 从分叉告知行的正文里取回 `files_note`（两种形态的正文都认；认不出返回空串）。
pub fn fork_notice_files_note(text: &str) -> &str {
    text.split_once(FORK_NOTICE_INHERITED)
        .and_then(|(_, rest)| rest.strip_suffix(FORK_NOTICE_TAIL))
        .unwrap_or("")
}

/// 分叉告知行的本机形态 `meta`。父会话不在本机时两个值为 `null`——`meta` 本身必须保留，
/// 前端靠它把这一行排除在回放之外。
pub fn fork_notice_meta(parent: Option<(&str, i64)>) -> String {
    match parent {
        Some((parent_chat_id, anchor_message_id)) => serde_json::json!({
            "fork_notice": { "parent": parent_chat_id, "anchor": anchor_message_id }
        }),
        None => serde_json::json!({ "fork_notice": { "parent": null, "anchor": null } }),
    }
    .to_string()
}

/// 解析本机形态的分叉告知 `meta`：`(父会话 chat_id, 锚点消息 id)`，都可能为空。
/// 不是分叉告知形态返回 `None`。
pub fn fork_notice_anchor(meta: &str) -> Option<(Option<String>, Option<i64>)> {
    let value: serde_json::Value = serde_json::from_str(meta).ok()?;
    let notice = value.get("fork_notice")?;
    Some((
        notice
            .get("parent")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        notice
            .get("anchor")
            .and_then(|v| v.as_i64())
            .filter(|id| *id > 0),
    ))
}

/// 解析本机形态的 compaction `meta`：`(head_until, tail_from)`。
pub fn compaction_anchors(meta: &str) -> Option<(Option<i64>, i64)> {
    CompactionMeta::parse(meta).map(|m| (m.head_until, m.tail_from))
}

/// 用已经换成本机行 id 的锚点生成本机形态的 compaction `meta`。按 `append_compaction`
/// 同一套规则校验；不通过返回 `None`，调用方把这一行降级为普通行（`fork_session` 对
/// boundary 也是这样处理的）。必须在 boundary 行自己插入之前调用。
pub fn local_compaction_meta(
    conn: &Connection,
    session_id: i64,
    head_until: Option<i64>,
    tail_from: i64,
) -> Result<Option<String>> {
    if head_until.is_some_and(|h| h >= tail_from) {
        return Ok(None);
    }
    match validate_compaction_anchors(conn, session_id, head_until, tail_from) {
        Ok(()) => Ok(Some(
            CompactionMeta {
                head_until,
                tail_from,
            }
            .to_json(),
        )),
        Err(StoreError::Other(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// 按会话键查本机会话行 id。
pub fn find_session(conn: &Connection, channel: &str, chat_id: &str) -> Result<Option<i64>> {
    session_id(conn, channel, chat_id)
}

/// 会话行 id → `(channel, chat_id)`。
pub fn session_key(conn: &Connection, session_id: i64) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT channel, chat_id FROM session WHERE id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// 别的设备报来的时间（毫秒）拿来排会话列表之前先卡在「现在」：那台设备的时钟快（或者
/// 时间是编出来的）时，这个会话不能凭一个未来的时间一直排在列表最前面——本机之后再怎么
/// 续写别的会话也压不过它。
fn not_in_future(at_ms: i64) -> i64 {
    at_ms.min(now_ms())
}

/// 新建一个会话行，`created_at` 与 `updated_at` 都取 `created_at_ms`（来源设备上的创建
/// 时间；比现在还晚的按现在算）。键已被占用时报错——导入从不覆盖已有会话。
pub fn create_session(
    conn: &Connection,
    channel: &str,
    chat_id: &str,
    created_at_ms: i64,
) -> Result<i64> {
    if session_id(conn, channel, chat_id)?.is_some() {
        return Err(StoreError::Other(format!(
            "会话 {channel}/{chat_id} 已存在，导入拒绝覆盖"
        )));
    }
    conn.execute(
        "INSERT INTO session(channel, chat_id, created_at, updated_at) VALUES (?1, ?2, ?3, ?3)",
        params![channel, chat_id, not_in_future(created_at_ms)],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 按原始行导入一条消息，返回新行 id。
///
/// - 行格式与 `insert_message` 相同，`role` / `ts` / `data` / `meta` 原样写入（调用方已校验）；
/// - `tool_call_meta` 按新行 id 写入；
/// - `session.updated_at` 取「现值」与「这条消息自己的时间」的较大者，**不用当前时间**：
///   否则首次同步后所有导入的会话都排到列表最前，以后每导入一条旧消息又把会话顶上去。
///   消息自己的时间比现在还晚时按现在算（见 [`not_in_future`]）；`message.ts` 原样保留；
/// - 这一行是 compaction boundary 时作废该会话的 usage 锚点（活动视图变了）。
pub fn insert_raw_message(
    conn: &Connection,
    session_id: i64,
    role: &str,
    ts: i64,
    data: &str,
    meta: Option<&str>,
    tool_metas: &[ToolCallMetaRecord],
) -> Result<i64> {
    conn.execute(
        "INSERT INTO message(session_id, role, ts, data, meta) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![session_id, role, ts, data, meta],
    )?;
    let id = conn.last_insert_rowid();
    insert_tool_call_metas(conn, session_id, id, tool_metas)?;
    conn.execute(
        "UPDATE session SET updated_at = max(updated_at, ?2) WHERE id = ?1",
        params![session_id, not_in_future(ts.saturating_mul(1000))],
    )?;
    if meta.is_some_and(|raw| CompactionMeta::parse(raw).is_some()) {
        conn.execute(
            "DELETE FROM usage_anchor WHERE (channel, chat_id) = \
             (SELECT channel, chat_id FROM session WHERE id = ?1)",
            params![session_id],
        )?;
    }
    Ok(id)
}

fn row_to_raw(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawMessageRow> {
    Ok(RawMessageRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        role: row.get(2)?,
        ts: row.get(3)?,
        data: row.get(4)?,
        meta: row.get(5)?,
    })
}

/// 读一行原始消息。
pub fn raw_message(conn: &Connection, message_id: i64) -> Result<Option<RawMessageRow>> {
    Ok(conn
        .query_row(
            "SELECT id, session_id, role, ts, data, meta FROM message WHERE id = ?1",
            params![message_id],
            row_to_raw,
        )
        .optional()?)
}

/// 某条消息的 goal_stage 聚合行引用（仅 source=internal / provenance=goal_stage）。
pub fn message_goal_stage_of(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT goal_stage_of FROM message_meta \
             WHERE message_id = ?1 AND session_id = ?2 AND source = 'internal' \
             AND summary_provenance = 'goal_stage'",
            params![message_id, session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// 该消息是否携带初始暂存的 goal_stage 出处、但尚未关联聚合行（`goal_stage_of`
/// 为 NULL 或空白，codex R10 #55）。同步导出据此把暂存候选的 provenance 带上
/// 线上（见 wire.rs），接收端才能在最终聚合行到达后接受反向关联。
pub fn message_goal_stage_pending(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
) -> Result<bool> {
    let row: Option<Option<String>> = conn
        .query_row(
            "SELECT goal_stage_of FROM message_meta \
             WHERE message_id = ?1 AND session_id = ?2 AND source = 'internal' \
             AND summary_provenance = 'goal_stage'",
            params![message_id, session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?;
    Ok(match row {
        None => false,
        Some(None) => true,
        Some(Some(value)) => value.trim().is_empty(),
    })
}

/// 未解析前向引用的存储前缀（codex R8 #37/#52）：`goal_stage_of` 列同时承载
/// 本地聚合行 id（十进制字符串）与尚未落地的聚合行 GID。GID 此前直接存裸串，
/// SQLite `CAST(... AS INTEGER)` 会把 `42abcdef...` 截成整数 42，命中无关的
/// 本地消息 42 而错误抑制阶段行；加显式前缀与十进制 id 区分，所有抑制判定另
/// 要求精确的规范十进制相等。
pub const GOAL_STAGE_GID_PREFIX: &str = "gid:";

/// `goal_stage_of` 值中的未解析前向 GID（`gid:` 前缀，或兼容 R7 旧库存的裸
/// GID：含 `.` 且非纯十进制）。
pub fn unresolved_goal_stage_gid(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if let Some(rest) = trimmed.strip_prefix(GOAL_STAGE_GID_PREFIX) {
        return (!rest.is_empty()).then_some(rest);
    }
    if trimmed.contains('.') && !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Some(trimmed);
    }
    None
}

/// 规范化 `goal_stage_of` 取值：本地行 id 统一成规范十进制字符串；其余按
/// 未解析 GID 加前缀存储（幂等）。
pub fn normalize_goal_stage_reference(reference: &str) -> String {
    let trimmed = reference.trim();
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(id) = trimmed.parse::<i64>() {
            if id > 0 {
                return id.to_string();
            }
        }
    }
    if trimmed.starts_with(GOAL_STAGE_GID_PREFIX) {
        return trimmed.to_string();
    }
    format!("{GOAL_STAGE_GID_PREFIX}{trimmed}")
}

/// 一条聚合回复行抑制的全部阶段进展行（本地 message id 升序）。只匹配规范
/// 本地 id（未解析 GID 带前缀，永不等于十进制 id）。
pub fn goal_stage_rows_for_aggregate(
    conn: &Connection,
    session_id: i64,
    aggregate_message_id: i64,
) -> Result<Vec<i64>> {
    let aggregate = aggregate_message_id.to_string();
    let mut stmt = conn.prepare_cached(
        "SELECT mm.message_id FROM message_meta mm          JOIN message stage ON stage.id = mm.message_id AND stage.session_id = mm.session_id          WHERE mm.session_id = ?1 AND mm.source = 'internal'            AND mm.summary_provenance = 'goal_stage' AND mm.goal_stage_of = ?2            AND stage.role = 'assistant' AND stage.meta IS NULL AND stage.id < ?3 ORDER BY mm.message_id",
    )?;
    let rows = stmt.query_map(
        params![session_id, aggregate, aggregate_message_id],
        |row| row.get(0),
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// 标记一条导入的消息为 goal_stage，并记录聚合行引用（本地行 id 或未解析 gid）。
///
/// codex R9 #45：冲突时只允许更新本来就被标记为 goal_stage 的同一行；已有其它
/// `message_meta` 类别（来源/对话分类等）的行绝不被覆盖，返回 false 由调用方拒绝
/// 该关联。新行（无既有元数据）正常写入并返回 true。
pub fn mark_message_goal_stage(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
    aggregate_ref: &str,
) -> Result<bool> {
    let normalized = normalize_goal_stage_reference(aggregate_ref);
    let changed = conn.execute(
        "INSERT INTO message_meta(message_id, session_id, source, turn_kind, \
         summary_provenance, goal_stage_of) VALUES (?1, ?2, 'internal', 'tool', 'goal_stage', ?3) \
         ON CONFLICT(message_id) DO UPDATE SET goal_stage_of = excluded.goal_stage_of \
         WHERE message_meta.session_id = excluded.session_id \
           AND message_meta.source = 'internal' \
           AND message_meta.summary_provenance = 'goal_stage' \
           AND EXISTS (SELECT 1 FROM message m WHERE m.id = excluded.message_id \
             AND m.session_id = excluded.session_id AND m.role = 'assistant')",
        params![message_id, session_id, normalized],
    )?;
    Ok(changed > 0)
}

/// 聚合行反向阶段清单里的关联是否与该阶段行已确立的出处兼容（codex R9 #45 /
/// R10 #55）。
///
/// 该行**现有**元数据本身就是 `goal_stage`（source=internal / turn_kind=tool /
/// summary_provenance=goal_stage）时，允许两种情况：
/// - 初始暂存候选：`goal_stage_of` 为空 / NULL（暂存阶段行尚未绑定聚合行，
///   codex R10 #55）——后续聚合行的反向引用可以把它升级为正式关联；
/// - 已关联：`goal_stage_of` 指向同一个聚合行（本地 id、规范化的 `gid:` 引用，
///   或旧库存的裸 GID）。
///
/// 缺少 message_meta（例如普通旧回复或伪造未声明阶段的 assistant 行）或指向其它
/// 聚合/其它元数据类别一律拒绝，导入绝不覆盖已确立的消息元数据。
pub fn goal_stage_association_compatible(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
    aggregate_id: i64,
    aggregate_gid: &str,
) -> Result<bool> {
    let row: Option<(String, String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT source, turn_kind, summary_provenance, goal_stage_of FROM message_meta \
             WHERE message_id = ?1 AND session_id = ?2",
            params![message_id, session_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((source, turn_kind, provenance, goal_stage_of)) = row else {
        return Ok(false);
    };
    if source != "internal" || turn_kind != "tool" || provenance.as_deref() != Some("goal_stage") {
        return Ok(false);
    }
    let Some(existing) = goal_stage_of else {
        // 初始暂存候选（尚无聚合行引用）：允许后续聚合行反向关联并升级。
        return Ok(true);
    };
    let existing = existing.trim();
    if existing.is_empty() {
        return Ok(true);
    }
    let normalized_existing = normalize_goal_stage_reference(existing);
    let normalized_local = normalize_goal_stage_reference(&aggregate_id.to_string());
    let normalized_gid = normalize_goal_stage_reference(aggregate_gid);
    Ok(normalized_existing == normalized_local
        || normalized_existing == normalized_gid
        || existing == aggregate_gid.trim())
}

/// 记录一条阶段行的 goal_stage 出处但暂不绑定聚合行（初始暂存候选，codex R10 #55）。
/// 已有其它类别 `message_meta` 的行绝不覆盖（`INSERT OR IGNORE` 保留既有元数据）；
/// 返回是否写入了新的出处记录。后续聚合行的反向关联由
/// [`goal_stage_association_compatible`] + [`mark_message_goal_stage`] 升级。
pub fn mark_message_goal_stage_pending(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
) -> Result<bool> {
    let changed = conn.execute(
        "INSERT OR IGNORE INTO message_meta(message_id, session_id, source, turn_kind, \
         summary_provenance, goal_stage_of) \
         SELECT id, session_id, 'internal', 'tool', 'goal_stage', NULL FROM message \
         WHERE id = ?1 AND session_id = ?2 AND role = 'assistant'",
        params![message_id, session_id],
    )?;
    Ok(changed > 0)
}

/// 聚合行落地后，把引用了它 gid 的阶段行归一为本地聚合行 id。
pub fn resolve_goal_stage_reference(
    conn: &Connection,
    session_id: i64,
    aggregate_gid: &str,
    aggregate_message_id: i64,
) -> Result<usize> {
    let legacy = aggregate_gid.trim();
    let prefixed = format!("{GOAL_STAGE_GID_PREFIX}{legacy}");
    let changed = conn.execute(
        "UPDATE message_meta SET goal_stage_of = ?1 WHERE session_id = ?2 \
         AND goal_stage_of IN (?3, ?4) \
         AND source = 'internal' AND summary_provenance = 'goal_stage'",
        params![
            aggregate_message_id.to_string(),
            session_id,
            legacy,
            prefixed
        ],
    )?;
    Ok(changed)
}

/// 一个会话的全部原始行（id 升序 = 链的顺序），含被摘要的中段与所有 boundary。
pub fn raw_messages(conn: &Connection, session_id: i64) -> Result<Vec<RawMessageRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, session_id, role, ts, data, meta FROM message WHERE session_id = ?1 \
         ORDER BY id",
    )?;
    let rows = stmt.query_map(params![session_id], row_to_raw)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 一个会话里 id 在 `(after, upto]` 之间的原始行，id 升序，最多 `limit` 行、`data` 合计
/// 约 `bytes` 字节（至少一行）。长会话分页读：每页一次短的读取，不长时间占着库锁，也
/// 不把整个会话一次读进内存。
pub fn raw_messages_range(
    conn: &Connection,
    session_id: i64,
    after: i64,
    upto: i64,
    limit: usize,
    bytes: usize,
) -> Result<Vec<RawMessageRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, session_id, role, ts, data, meta FROM message \
         WHERE session_id = ?1 AND id > ?2 AND id <= ?3 ORDER BY id LIMIT ?4",
    )?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut rows = stmt.query(params![session_id, after, upto, limit])?;
    let mut out = Vec::new();
    let mut total = 0usize;
    while let Some(row) = rows.next()? {
        let row = row_to_raw(row)?;
        total = total.saturating_add(row.data.len());
        out.push(row);
        if total >= bytes {
            break;
        }
    }
    Ok(out)
}

/// 一条 assistant(tool_calls) 行的工具调用侧表记录（坏行跳过）。
pub fn tool_call_metas(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
) -> Result<Vec<ToolCallMetaRecord>> {
    let mut stmt = conn.prepare_cached(
        "SELECT meta FROM tool_call_meta WHERE session_id = ?1 AND message_id = ?2 ORDER BY rowid",
    )?;
    let rows = stmt.query_map(params![session_id, message_id], |row| {
        row.get::<_, String>(0)
    })?;
    let mut out = Vec::new();
    for row in rows {
        if let Some(meta) = parse_tool_call_meta(message_id, &row?) {
            out.push(meta);
        }
    }
    Ok(out)
}

/// 一条消息的模型元数据侧表记录（`message_model_meta`；无记录 = None）。
/// 多端同步 / 会话包发布时随 [`tool_call_metas`] 一起读取。
pub fn model_meta(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
) -> Result<Option<ModelMetaRecord>> {
    Ok(conn
        .query_row(
            "SELECT provider, model, effort, web_search, usage FROM message_model_meta \
             WHERE session_id = ?1 AND message_id = ?2",
            params![session_id, message_id],
            |row| {
                Ok(ModelMetaRecord {
                    provider: row.get(0)?,
                    model: row.get(1)?,
                    effort: row.get(2)?,
                    web_search: row.get::<_, i64>(3)? != 0,
                    usage: row
                        .get::<_, Option<String>>(4)?
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok()),
                })
            },
        )
        .optional()?)
}

/// 按新行 id 写入模型元数据（同步合入 / 会话包导入落地用）。
pub fn insert_model_meta_for_message(
    conn: &Connection,
    session_id: i64,
    message_id: i64,
    meta: &ModelMetaRecord,
) -> Result<()> {
    insert_model_meta(conn, session_id, message_id, meta)
}

/// 原始前缀复制：把 `src_session` 里 id ≤ `upto_message_id` 的行原样复制进 `dst_session`，
/// 返回 `(源行 id, 新行 id)`（按源行 id 升序）。并发续写自动分支时用（§7.4）。
///
/// 与 `fork_session` 不同，这里复制的是完整转录而不是活动视图：boundary 保持为 boundary，
/// 锚点重映射到新行 id（映射不到则降级为普通行）；其余 `meta` 原样保留。消息体里指向源
/// 会话 artifact 目录的路径改写到目标会话的目录（实体文件由调用方在提交后复制）；
/// `tool_call_meta` 随行复制，文件 checkpoint 不复制。
pub fn copy_raw_prefix(
    conn: &Connection,
    src_session: i64,
    upto_message_id: i64,
    dst_session: i64,
    src_artifacts_prefix: &str,
    dst_artifacts_prefix: &str,
) -> Result<Vec<(i64, i64)>> {
    let rows: Vec<RawMessageRow> = {
        let mut stmt = conn.prepare_cached(
            "SELECT id, session_id, role, ts, data, meta FROM message \
             WHERE session_id = ?1 AND id <= ?2 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![src_session, upto_message_id], row_to_raw)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut map: Vec<(i64, i64)> = Vec::with_capacity(rows.len());
    let remap = |map: &[(i64, i64)], old: i64| {
        map.binary_search_by_key(&old, |(src, _)| *src)
            .ok()
            .map(|pos| map[pos].1)
    };
    let mut last_ts = 0i64;
    for row in rows {
        let data = if !src_artifacts_prefix.is_empty() && row.data.contains(src_artifacts_prefix) {
            row.data.replace(src_artifacts_prefix, dst_artifacts_prefix)
        } else {
            row.data
        };
        let meta = match row.meta {
            Some(raw) => match CompactionMeta::parse(&raw) {
                Some(compaction) => {
                    let head_until = match compaction.head_until {
                        Some(old) => remap(&map, old).map(Some),
                        None => Some(None),
                    };
                    match (head_until, remap(&map, compaction.tail_from)) {
                        (Some(head_until), Some(tail_from)) => Some(
                            CompactionMeta {
                                head_until,
                                tail_from,
                            }
                            .to_json(),
                        ),
                        _ => None,
                    }
                }
                None => Some(raw),
            },
            None => None,
        };
        conn.execute(
            "INSERT INTO message(session_id, role, ts, data, meta) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![dst_session, row.role, row.ts, data, meta],
        )?;
        let new_id = conn.last_insert_rowid();
        conn.execute(
            "INSERT OR REPLACE INTO tool_call_meta(session_id, message_id, tool_use_id, meta) \
             SELECT ?1, ?2, tool_use_id, meta FROM tool_call_meta \
             WHERE session_id = ?3 AND message_id = ?4",
            params![dst_session, new_id, src_session, row.id],
        )?;
        // 模型元数据随行复制（与 fork_session 同口径）：分叉历史段保留「这条回复
        // 出自哪个模型」。列序 (message_id, session_id) 对应参数 [dst_session, new_id]
        // → SELECT ?2, ?1（dsh r9 P0）。
        conn.execute(
            "INSERT OR REPLACE INTO message_model_meta(message_id, session_id, provider, model, effort, web_search, usage) \
             SELECT ?2, ?1, provider, model, effort, web_search, usage FROM message_model_meta \
             WHERE session_id = ?3 AND message_id = ?4",
            params![dst_session, new_id, src_session, row.id],
        )?;
        last_ts = last_ts.max(row.ts);
        map.push((row.id, new_id));
    }
    conn.execute(
        "UPDATE session SET updated_at = max(updated_at, ?2) WHERE id = ?1",
        params![dst_session, not_in_future(last_ts.saturating_mul(1000))],
    )?;
    // 来源标记随原始前缀传播（§4.3）：源为 1 则目标也必须是 1；源未知不降级目标
    // （`0` 收到无可信来源的行本应转 NULL，当前没有写 0 的生产路径）。
    conn.execute(
        "UPDATE session SET has_web_origin = CASE            WHEN (SELECT has_web_origin FROM session WHERE id = ?1) = 1 OR has_web_origin = 1 THEN 1            ELSE NULL END,          source_version = IFNULL(source_version, 0) + 1          WHERE id = ?2",
        params![src_session, dst_session],
    )?;
    Ok(map)
}

/// 写分叉血缘 kv（与 `fork_session` 同一形态）：导入一个带 `fork_of` 的线程、且父线程在
/// 本机时用。
pub fn set_fork_lineage(
    conn: &Connection,
    channel: &str,
    chat_id: &str,
    parent_chat_id: &str,
    anchor_message_id: i64,
) -> Result<()> {
    let lineage = serde_json::json!({
        "parent": parent_chat_id,
        "anchor": anchor_message_id,
    })
    .to_string();
    sync_db::kv_put(conn, &fork_lineage_key(channel, chat_id), &lineage)
}

/// 读分叉血缘：`(父会话 chat_id, 锚点消息 id)`。
pub fn fork_lineage(
    conn: &Connection,
    channel: &str,
    chat_id: &str,
) -> Result<Option<(String, i64)>> {
    let Some(raw) = sync_db::kv_get(conn, &fork_lineage_key(channel, chat_id))? else {
        return Ok(None);
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(None);
    };
    Ok(value
        .get("parent")
        .and_then(|v| v.as_str())
        .zip(value.get("anchor").and_then(|v| v.as_i64()))
        .map(|(parent, anchor)| (parent.to_string(), anchor)))
}

/// 删除事务内的封段复核钩子：读到「未封段」→ Ok(true)（允许按未封段
/// 路径重走）；其他异常 → Err。事务内调用，不得阻塞。
pub type SealedRecheckHook<'a> = &'a dyn Fn(&Connection) -> Result<bool>;
impl SessionStore {
    /// 自定义会话标题（没有则 `None`）。
    pub fn session_title(&self, channel: &str, chat_id: &str) -> Result<Option<String>> {
        let raw = self
            .db
            .with(|conn| sync_db::kv_get(conn, &session_title_key(channel, chat_id)))?;
        Ok(raw
            .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
            .filter(|title| !title.is_empty()))
    }

    /// 设置自定义会话标题；空串 = 清除（界面回到按首条消息派生的标题）。
    pub fn set_session_title(&self, channel: &str, chat_id: &str, title: &str) -> Result<()> {
        let key = session_title_key(channel, chat_id);
        self.db.with(|conn| {
            if title.is_empty() {
                sync_db::kv_del(conn, &key)
            } else {
                sync_db::kv_put(
                    conn,
                    &key,
                    &serde_json::Value::String(title.to_string()).to_string(),
                )
            }
        })
    }

    /// 带记录代次校验的设置标题：标题写入与「这条会话仍是界面看到的那条」在同一事务里。
    ///
    /// `expected_row_id`：
    /// - `Some(id)`：会话必须存在且行主键 == id（打开菜单/进入编辑时记下的身份），
    ///   否则拒绝——同步删除后同 chat_id 重建的记录不会被这次编辑误改；
    /// - `None`：界面上的本地占位（还没落库的空会话）。允许标题先落 kv（首条消息落库后
    ///   会话出现即带上它），但若此时已有真实记录行（占位期间别处已建会话），说明身份
    ///   已变化，同样拒绝。
    pub fn set_session_title_checked(
        &self,
        channel: &str,
        chat_id: &str,
        title: &str,
        expected_row_id: Option<i64>,
    ) -> Result<()> {
        let key = session_title_key(channel, chat_id);
        self.db.transaction(|tx| {
            let actual = session_id(tx, channel, chat_id)?;
            let changed = match expected_row_id {
                Some(expected) => actual != Some(expected),
                None => actual.is_some(),
            };
            if changed {
                return Err(StoreError::Other(
                    "会话记录已变化，请刷新列表后再试".to_string(),
                ));
            }
            if title.is_empty() {
                sync_db::kv_del(tx, &key)
            } else {
                sync_db::kv_put(
                    tx,
                    &key,
                    &serde_json::Value::String(title.to_string()).to_string(),
                )
            }
        })
    }

    /// 一个通道下全部自定义标题：`chat_id → 标题`（会话列表用，一次范围查询）。
    pub fn session_titles(&self, channel: &str) -> Result<HashMap<String, String>> {
        self.db.with(|conn| titles_from_conn(conn, channel))
    }

    /// 会话是否置顶（侧栏列表 pinned 优先展示）。
    pub fn session_pin(&self, channel: &str, chat_id: &str) -> Result<bool> {
        let raw = self
            .db
            .with(|conn| sync_db::kv_get(conn, &session_pin_key(channel, chat_id)))?;
        Ok(raw
            .and_then(|raw| serde_json::from_str::<bool>(&raw).ok())
            .unwrap_or(false))
    }

    /// 设置 / 取消会话置顶。
    pub fn set_session_pin(&self, channel: &str, chat_id: &str, pinned: bool) -> Result<()> {
        let key = session_pin_key(channel, chat_id);
        self.db.with(|conn| {
            if pinned {
                sync_db::kv_put(conn, &key, "true")
            } else {
                sync_db::kv_del(conn, &key)
            }
        })
    }

    /// 带会话存在性 / 行身份校验的置顶写（用户命令入口）：会话已删除时拒绝（避免
    /// 留下孤立 kv 或删后被复活），`expected_row_id` 非空时还要求行主键一致（同
    /// chat_id 被重建时拒绝旧确认，与 [`Self::delete_session_with_checked`] 同一
    /// 防线）。校验与写入在同一事务里。
    pub fn set_session_pin_checked(
        &self,
        channel: &str,
        chat_id: &str,
        pinned: bool,
        expected_row_id: Option<i64>,
    ) -> Result<()> {
        self.db.transaction(|tx| {
            let actual = session_id(tx, channel, chat_id)?;
            if let Some(expected) = expected_row_id {
                if actual != Some(expected) {
                    return Err(StoreError::Other(
                        "会话记录已变化，请刷新列表后再试".to_string(),
                    ));
                }
            } else if actual.is_none() {
                return Err(StoreError::Other("会话不存在（可能已被删除）".to_string()));
            }
            let key = session_pin_key(channel, chat_id);
            if pinned {
                sync_db::kv_put(tx, &key, "true")?;
            } else {
                sync_db::kv_del(tx, &key)?;
            }
            // 显式操作待登记标记：同步属性基线修复（升级场景）据此识别「这是用户
            // 扫描前的显式置顶」，登记发布而不是当旧版残留纠正掉。带动作发生时的
            // 逻辑时钟 (wall, counter)：同步侧据此与已存远端决定比先后——没有它，
            // 无法区分「动作早于远端决定」和「动作晚于远端决定」。HLC 是逻辑时钟，
            // 比较先后不牵涉真实墙钟偏差。
            // 从未发过任何 HLC（全新库/恢复的库）时写「无动作 HLC」形式：同步侧
            // 不与已存记录比先后，按用户动作胜出处理（伪造 (0,0) 会让任何历史
            // 记录都扮成「更晚」，反过来吞掉用户这次动作）。
            // 动作时钟在点击这一事务里**新发**一个 HLC（不是读上一个）：上一个已
            // 知的 HLC 可能早于「用户点之前刚由远端合入的决定」，那样会把用户的
            // 新动作判成旧动作丢弃。没启用过同步（没有 device_id）时没有逻辑时钟
            // 可发，写「无动作 HLC」形式：消费侧不与已存记录比先后，用户动作胜出。
            let marker = match sync_db::device_id(tx)? {
                Some(device) => {
                    let hlc = sync_db::hlc_tick(tx, &device)?;
                    // 保存完整 HLC（含设备段）：消费时按它比较/入队/登记。只用
                    // (wall,counter) 在设备身份轮换后重拼会改变同毫秒同计数时的
                    // 并列顺序。
                    format!(
                        "{{\"v\":{pinned},\"h\":\"{hlc}\",\"at\":{}}}",
                        crate::db::now_ms()
                    )
                }
                None => format!("{{\"v\":{pinned},\"at\":{}}}", crate::db::now_ms()),
            };
            sync_db::kv_put(tx, &session_pin_pending_key(channel, chat_id), &marker)
        })
    }

    /// 一个通道下全部置顶会话：`chat_id → true`（会话列表用，一次范围查询）。
    pub fn session_pins(&self, channel: &str) -> Result<HashMap<String, bool>> {
        self.db.with(|conn| pins_from_conn(conn, channel))
    }

    /// 会话列表一次快照：自定义标题、置顶、摘要、派生标题在同一读事务里取。分开
    /// 读的话，删除并重建同一 chat_id 会落在两次读之间，列表可能把旧记录的置顶
    /// 配给新记录的行主键；派生标题（首条用户文本）也得跟摘要同快照。
    pub fn session_list_snapshot(&self, channel: &str) -> Result<SessionListSnapshot> {
        self.db.read_snapshot(|conn| {
            let titles = titles_from_conn(conn, channel)?;
            let pins = pins_from_conn(conn, channel)?;
            let summaries = super::summaries_from_conn(conn, Some(channel))?;
            let mut derived = HashMap::new();
            for summary in &summaries {
                // 单会话标题查询失败只降级该会话（与旧 extract_title 一致），
                // 整个列表照常返回。
                derived.insert(
                    summary.chat_id.clone(),
                    super::first_user_title_from_conn(conn, channel, &summary.chat_id)
                        .unwrap_or_default(),
                );
            }
            Ok((titles, pins, summaries, derived))
        })
    }

    /// 删除会话，并指定同步侧的处理方式（[`SessionStore::delete_session`] 等价于
    /// `SessionDeleteSync::Propagate`）。没开同步、或该会话不参与同步时三种方式没有区别。
    ///
    /// 级联范围同 `delete_session`：消息 / checkpoint / 工具侧表随外键删除；usage 锚点、
    /// 会话目标、fork 血缘与标题 kv 一并删除；artifact 目录提交后清理。同步侧的队列清理
    /// 与删除登记在同一个事务里（§7.5）。返回会话是否存在。
    pub fn delete_session_with(
        &self,
        channel: &str,
        chat_id: &str,
        sync: SessionDeleteSync,
    ) -> Result<bool> {
        self.delete_session_with_checked(channel, chat_id, sync, None)
    }

    /// 清理尚未落库的草稿（包括标题、模型和发送票据）。若首发或同步已建行，
    /// 旧的草稿确认失效，不能删除真实会话。
    pub fn delete_session_placeholder_checked(&self, channel: &str, chat_id: &str) -> Result<()> {
        self.db.transaction(|tx| {
            if session_id(tx, channel, chat_id)?.is_some() {
                return Err(StoreError::Other("会话记录已变化，请刷新列表后再试".into()));
            }
            delete_session_tx(tx, channel, chat_id, SessionDeleteSync::Local)?;
            Ok(())
        })
    }

    /// 同 [`Self::delete_session_with`]，但可在事务内校验会话行主键：确认框打开后
    /// 同 chat_id 被重建（同步恢复/导入）时拒绝删除，避免旧确认删到新记录。会话不
    /// 存在或行主键已不一致时返回 `Err`（与历史语义一致——调用方按「记录已变化」
    /// 提示，而不是当成无事可做）。
    pub fn delete_session_with_checked(
        &self,
        channel: &str,
        chat_id: &str,
        sync: SessionDeleteSync,
        expected_row_id: Option<i64>,
    ) -> Result<bool> {
        let result = self.db.transaction(|tx| {
            if let Some(expected) = expected_row_id {
                if session_id(tx, channel, chat_id)? != Some(expected) {
                    return Err(StoreError::Other(
                        "会话记录已变化，请刷新列表后再试".to_string(),
                    ));
                }
            }
            delete_session_tx(tx, channel, chat_id, sync)
        });
        let existed = result?;
        if existed && expected_row_id.is_none() {
            // 无记录前置条件的删除（内部/全清）仍按原路径清理；带前置条件的用户删除
            // 不删 artifact 目录：同键重建可能已写入新文件，宁可留下无引用目录也不误删。
            remove_artifact_dir(&self.layout, channel, chat_id);
        }
        Ok(existed)
    }

    /// 同 [`Self::delete_session_with_checked`]，供批量清理（一键清空全部会话）逐条
    /// 调用：结构化结果 + 写事务内的置顶守卫 + 可选的事务内前置校验钩子。
    ///
    /// - `pin_guard = NotPinned` 且会话已被置顶时不删（kv 与会话记录都不动，返回
    ///   [`BulkOutcome::PinBlocked`]）。入口快照读到的置顶视图与逐条写入之间，置顶
    ///   可能被同进程操作或同步合入改写，只有删除事务内的核对才算数。
    /// - `before_delete` 在同一事务内、行主键校验之后执行，返回 `Ok(false)` 表示
    ///   「事务开启后调用方关注的前置状态已经变化」（如同步侧的封段状态）：删除
    ///   语句不执行，返回 [`BulkOutcome::Superseded`]，调用方换路径重试。钩子必须
    ///   **只读**——它在提交语义的事务里运行（返回 `Ok(false)` 不是回滚），返回前
    ///   事务里也没有其他写语句，所以 `Superseded` 退出时什么都没改；把它放在任何
    ///   写语句之后、或让钩子自己写库，都会让 `Superseded` 路径带着已提交的副作用
    ///   返回。
    /// - 会话不存在、行主键或确认时的归档状态已变化 → [`BulkOutcome::Missing`]（结构化「无事可做」，
    ///   与旧 checked 接口的 `Err` 语义有意区分：批量逐条失败按条跳过，不中断整批）。
    pub fn delete_session_bulk_checked(
        &self,
        channel: &str,
        chat_id: &str,
        sync: SessionDeleteSync,
        expected_row_id: Option<i64>,
        pin_guard: BulkPinGuard,
        before_delete: Option<SealedRecheckHook<'_>>,
    ) -> Result<BulkOutcome> {
        let result = self.db.transaction(|tx| {
            if pin_blocked(tx, channel, chat_id, pin_guard)? {
                return Ok(BulkOutcome::PinBlocked);
            }
            if (expected_row_id.is_some() || matches!(pin_guard, BulkPinGuard::ExpectedArchived(_)))
                && checked_archive_state(tx, channel, chat_id, expected_row_id, pin_guard)?
                    .is_none()
            {
                return Ok(BulkOutcome::Missing);
            }
            if let Some(check) = before_delete {
                if !check(tx)? {
                    return Ok(BulkOutcome::Superseded);
                }
            }
            Ok(if delete_session_tx(tx, channel, chat_id, sync)? {
                BulkOutcome::Applied
            } else {
                BulkOutcome::Missing
            })
        });
        let outcome = result?;
        if outcome == BulkOutcome::Applied && expected_row_id.is_none() {
            // 无记录前置条件的删除（内部/全清）仍按原路径清理；带前置条件的用户删除
            // 不删 artifact 目录：同键重建可能已写入新文件，宁可留下无引用目录也不误删。
            remove_artifact_dir(&self.layout, channel, chat_id);
        }
        Ok(outcome)
    }

    /// 批量归档的单条应用：置顶守卫、行主键校验、当前归档态核对与 `archived_at`
    /// 更新在同一个 `BEGIN IMMEDIATE` 写事务里完成（另一进程最多拿到 BUSY，不会
    /// 插在核对与更新之间）。行主键不一致或会话不存在 → [`BulkOutcome::Missing`]；
    /// 置顶守卫命中 → [`BulkOutcome::PinBlocked`]；会话已处于目标归档状态 →
    /// [`BulkOutcome::AlreadyApplied`]（不改写既有 `archived_at`，也不算本次应用）。
    pub fn set_archived_bulk_checked(
        &self,
        channel: &str,
        chat_id: &str,
        archived: bool,
        expected_row_id: Option<i64>,
        pin_guard: BulkPinGuard,
    ) -> Result<BulkOutcome> {
        let now = now_ms();
        self.db.transaction(|tx| {
            if pin_blocked(tx, channel, chat_id, pin_guard)? {
                return Ok(BulkOutcome::PinBlocked);
            }
            let Some(already_archived) =
                checked_archive_state(tx, channel, chat_id, expected_row_id, pin_guard)?
            else {
                return Ok(BulkOutcome::Missing);
            };
            if already_archived == archived {
                return Ok(BulkOutcome::AlreadyApplied);
            }
            let n = match expected_row_id {
                Some(expected) => tx.execute(
                    "UPDATE session SET archived_at = ?3 WHERE channel = ?1 AND chat_id = ?2 AND id = ?4",
                    params![channel, chat_id, archived.then_some(now), expected],
                )?,
                None => tx.execute(
                    "UPDATE session SET archived_at = ?3 WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id, archived.then_some(now)],
                )?,
            };
            Ok(if n > 0 {
                BulkOutcome::Applied
            } else {
                BulkOutcome::Missing
            })
        })
    }

    /// 某会话的 artifact 目录（工具结果全文落盘处）。
    pub fn artifacts_dir(&self, channel: &str, chat_id: &str) -> PathBuf {
        self.layout
            .base
            .join("artifacts")
            .join(artifact_chat_key(channel, chat_id))
    }

    /// 会话里产生于**其他设备**的消息来源，按消息数降序。`gid` 的前缀就是产生这条消息的
    /// 设备；本机换过身份的话，旧身份也算本机。设备名与平台来自各设备的 `device.hello`。
    /// 没有同步表、或会话全部产生于本机时返回空。
    ///
    /// 这个进程从没见过同步表（[`sync_db::sync_tables_seen`]）时直接返回，不拿库锁、不查库：
    /// 每个 turn 开头都会问一次，没开过多端同步的用户不该为它付任何代价。见过的话要查几
    /// 次库（其中一次按这个会话的消息数走），调用方应当放到阻塞线程上做。
    pub fn remote_origins(&self, channel: &str, chat_id: &str) -> Result<Vec<MessageOrigin>> {
        if !sync_db::sync_tables_seen() {
            return Ok(Vec::new());
        }
        self.db.with(|conn| {
            if !sync_db::sync_tables_exist(conn)? {
                return Ok(Vec::new());
            }
            let Some(sid) = session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            let own = sync_db::device_ids(conn)?;
            let mut stmt = conn.prepare_cached(
                "SELECT substr(gid, 1, instr(gid, '.') - 1) AS device, count(*) \
                 FROM sync_msg WHERE session_id = ?1 GROUP BY device ORDER BY count(*) DESC, device",
            )?;
            let rows = stmt.query_map(params![sid], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (device_id, messages) = row?;
                if device_id.is_empty() || own.contains(&device_id) {
                    continue;
                }
                let hello: Option<String> = conn
                    .query_row(
                        "SELECT value FROM sync_state WHERE scope = 'device' AND key = ?1",
                        params![device_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
                let hello = hello
                    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                    .unwrap_or_default();
                let field = |name: &str| {
                    hello
                        .get(name)
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string()
                };
                out.push(MessageOrigin {
                    name: field("name"),
                    platform: field("platform"),
                    device_id,
                    messages: messages.max(0) as u32,
                });
            }
            Ok(out)
        })
    }
}

/// 在级联删除会话映射之前撤回待发属性与附属记录。已经登记的删除不带 session_id，照常发出。
pub(super) fn on_clear_all_sessions(conn: &Connection) -> Result<()> {
    if sync_db::sync_tables_exist(conn)? {
        let mut pending = conn.prepare(
            "SELECT session_id,sid FROM sync_session
             WHERE session_id IN (SELECT session_id FROM sync_outbox WHERE session_id IS NOT NULL)",
        )?;
        let rows = pending.query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, sid) = row?;
            sync_db::withdraw_pending_attrs(conn, id, &sid)?;
        }
        conn.execute(
            "DELETE FROM sync_state WHERE scope IN ('record','record-base')
             AND hlc IN (SELECT hlc FROM sync_outbox WHERE session_id IS NOT NULL)",
            [],
        )?;
        conn.execute("DELETE FROM sync_outbox WHERE session_id IS NOT NULL", [])?;
        // 待发属性的原值与以会话行 id 为键的登记随会话一起删。
        conn.execute(
            "DELETE FROM sync_state WHERE scope IN ('branch', 'landed', 'pub-halt', 'attr-undo')",
            [],
        )?;
    }
    Ok(())
}

/// 当前 Unix 毫秒（给调用方在导入时补「现在」用，与库内时间同源）。
pub fn now_millis() -> i64 {
    now_ms()
}

/// [`SessionStore::session_list_snapshot`] 的返回值：`(自定义标题, 置顶, 摘要)`。
pub type SessionListSnapshot = (
    HashMap<String, String>,
    HashMap<String, bool>,
    Vec<SessionSummary>,
    HashMap<String, String>,
);

/// 一个通道下全部自定义标题（连接级；[`SessionStore::session_titles`] 与列表快照共用）。
fn titles_from_conn(conn: &Connection, channel: &str) -> Result<HashMap<String, String>> {
    let prefix = session_title_key(channel, "");
    // 前缀范围：`<prefix>` ≤ key < `<prefix 末字符 +1>`（`/` 的下一个字符是 `0`）。
    let mut upper = prefix.clone();
    upper.pop();
    upper.push('0');
    let mut stmt = conn.prepare_cached("SELECT key, value FROM kv WHERE key >= ?1 AND key < ?2")?;
    let rows = stmt.query_map(params![prefix, upper], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (key, value) = row?;
        let Some(title) = serde_json::from_str::<String>(&value)
            .ok()
            .filter(|title| !title.is_empty())
        else {
            continue;
        };
        out.insert(key[prefix.len()..].to_string(), title);
    }
    Ok(out)
}

/// 会话清理的逐条守卫。全量清理保护置顶，显式选择保护确认时的归档状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkPinGuard {
    /// 不核对置顶（`include_pinned = true` 或单会话操作）。
    Ignore,
    /// 要求会话此刻未置顶；已置顶时拒绝应用，返回 [`BulkOutcome::PinBlocked`]。
    NotPinned,
    /// 归档或恢复不改变行主键，写入时还需核对是否仍在用户确认的列表中。
    ExpectedArchived(bool),
}

/// [`SessionStore::delete_session_bulk_checked`] / [`SessionStore::set_archived_bulk_checked`]
/// 的单条结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkOutcome {
    /// 已应用（删除 / 归档成功）。
    Applied,
    /// 会话不存在、行主键或归档状态已变化，调用方按「记录已变化」跳过。
    Missing,
    /// 置顶守卫命中：会话在事务内核对时已置顶，按「不动置顶」跳过，什么都没改。
    PinBlocked,
    /// 会话已处于目标归档状态（批量归档撞上入口快照之后刚被归档的会话）：不改写
    /// 既有 `archived_at`、不算本次应用，调用方按「无事可做」处理。
    AlreadyApplied,
    /// 删除事务内的前置校验（`before_delete`）报告状态已变化：事务回滚、什么都没改，
    /// 调用方换路径重试（如未封段快速路径撞上刚封段 → 重走回收站分支）。
    Superseded,
}

/// 在写事务里核对行身份和归档状态，过期的确认与记录不存在一样处理。
fn checked_archive_state(
    conn: &Connection,
    channel: &str,
    chat_id: &str,
    expected_row_id: Option<i64>,
    guard: BulkPinGuard,
) -> Result<Option<bool>> {
    let archived: Option<bool> = conn
        .query_row(
            "SELECT archived_at IS NOT NULL FROM session
             WHERE channel = ?1 AND chat_id = ?2 AND (?3 IS NULL OR id = ?3)",
            params![channel, chat_id, expected_row_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match guard {
        BulkPinGuard::ExpectedArchived(expected) => archived.filter(|&actual| actual == expected),
        _ => archived,
    })
}

/// 置顶守卫的核对实现：会话此刻置顶（pin kv 值为 JSON `true`）且守卫为
/// `NotPinned` 时命中。`Ignore` 恒不命中。
fn pin_blocked(
    conn: &Connection,
    channel: &str,
    chat_id: &str,
    guard: BulkPinGuard,
) -> Result<bool> {
    if !matches!(guard, BulkPinGuard::NotPinned) {
        return Ok(false);
    }
    let pinned = sync_db::kv_get(conn, &session_pin_key(channel, chat_id))?
        .and_then(|value| serde_json::from_str::<bool>(&value).ok())
        .unwrap_or(false);
    Ok(pinned)
}

/// 删除会话的事务体（[`SessionStore::delete_session_with_checked`] 与批量守卫版
/// 共用）：级联清理、同步侧登记与删除在同一个事务里。行主键校验由调用方在自己的
/// 事务闭包里做（旧接口失配返回 `Err`，批量接口失配返回 [`BulkOutcome::Missing`]）。
/// Web 提交代次的 kv 键（P0-1）：**不随删除级联清理**——它记录「这个会话键
/// 经历过几次删除」，正是要活过删除本身。
fn commit_epoch_key(channel: &str, chat_id: &str) -> String {
    format!("web_commit_epoch/{channel}/{chat_id}")
}

/// 读取提交代次（无记录 = 0，从未被删除过）。签票时冻结，落库事务内核对。
pub(crate) fn commit_epoch_get_tx(tx: &Connection, channel: &str, chat_id: &str) -> Result<i64> {
    let text: Option<String> = tx
        .query_row(
            "SELECT value FROM kv WHERE key = ?1",
            params![commit_epoch_key(channel, chat_id)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(text
        .as_deref()
        .and_then(|text| serde_json::from_str::<i64>(text).ok())
        .unwrap_or(0))
}

/// 推进提交代次（删除事务内调用）：签票冻结的旧代次随即失配，与落库竞争的
/// 迟到写入会在同一事务内核验时被拒。
pub(crate) fn commit_epoch_bump_tx(tx: &Connection, channel: &str, chat_id: &str) -> Result<()> {
    let next = commit_epoch_get_tx(tx, channel, chat_id)? + 1;
    tx.execute(
        "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3)          ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![
            commit_epoch_key(channel, chat_id),
            serde_json::to_string(&next)?,
            now_ms()
        ],
    )?;
    Ok(())
}

/// 全局会话清空代次（"一键清空全部会话"事务内递增）：用于阻止清空后迟到的
/// 未保存重试载荷重新写入 pending_commit。
fn pending_clear_generation_key() -> &'static str {
    "pending_commit_clear_generation"
}

pub(crate) fn pending_clear_generation_get_tx(tx: &Connection) -> Result<i64> {
    let text: Option<String> = tx
        .query_row(
            "SELECT value FROM kv WHERE key = ?1",
            params![pending_clear_generation_key()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(text
        .as_deref()
        .and_then(|text| serde_json::from_str::<i64>(text).ok())
        .unwrap_or(0))
}

pub(crate) fn pending_clear_generation_bump_tx(tx: &Connection) -> Result<()> {
    let next = pending_clear_generation_get_tx(tx)? + 1;
    tx.execute(
        "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![
            pending_clear_generation_key(),
            serde_json::to_string(&next)?,
            now_ms()
        ],
    )?;
    Ok(())
}

fn delete_session_tx(
    tx: &Connection,
    channel: &str,
    chat_id: &str,
    sync: SessionDeleteSync,
) -> Result<bool> {
    tx.execute(
        "DELETE FROM usage_anchor WHERE channel = ?1 AND chat_id = ?2",
        params![channel, chat_id],
    )?;
    // 侧栏项目分组的成员关系随会话删除（单项目归属，chat_id 复用时不得把旧
    // 归属套到重建的新会话上——回收站恢复走重新导入，会复用 chat_id）。
    tx.execute(
        "DELETE FROM project_member WHERE channel = ?1 AND chat_id = ?2",
        params![channel, chat_id],
    )?;
    // 会话级 kv（/goal 目标、fork 血缘、标题、会话模型选择、置顶）随会话删除：目标
    // 活不过它的会话；血缘/标题/置顶留着会让 chat_id 复用时「新会话被当成旧分叉 /
    // 顶着旧标题 / 顶着旧置顶」。
    tx.execute(
        "DELETE FROM kv WHERE key IN (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            session_goal_key(channel, chat_id),
            session_goal_generation_key(channel, chat_id),
            super::session_goal_pause_key(channel, chat_id),
            session_goal_confirm_key(channel, chat_id),
            session_goal_checkpoint_key(channel, chat_id),
            session_goal_pending_key(channel, chat_id),
            session_goal_pending_uncertain_key(channel, chat_id),
            fork_lineage_key(channel, chat_id),
            session_title_key(channel, chat_id),
            session_model_key(channel, chat_id),
            format!("session-search/{channel}/{chat_id}"),
            session_pin_key(channel, chat_id),
            session_pin_pending_key(channel, chat_id),
            // codex R8 #34：提问未决/取代记录是会话级状态，不随重建会话继承。
            format!("ask-user-unanswered/{channel}/{chat_id}")
        ],
    )?;
    // 文档来源随会话删除解除（docs/document-browser-design.md）：独立产物与星标保留，
    // 只断开关联（同名新建会话也不能接管旧来源——join 里 record_id 校验双保险）。
    tx.execute(
        "DELETE FROM document_origin WHERE channel = ?1 AND chat_id = ?2",
        params![channel, chat_id],
    )?;
    // 未保存重试载荷与幂等账本随会话删除：旧提交不得写进重建的新会话。
    tx.execute(
        "DELETE FROM pending_commit WHERE channel = ?1 AND chat_id = ?2",
        params![channel, chat_id],
    )?;
    tx.execute(
        "DELETE FROM persisted_commit WHERE channel = ?1 AND chat_id = ?2",
        params![channel, chat_id],
    )?;
    // 未完成发送票据随会话一起收口：删除/重建后旧票据不得再写入。
    tx.execute(
        "UPDATE pending_turns SET state = 'rejected' \
         WHERE channel = ?1 AND chat_id = ?2 AND state IN ('pending', 'claimed')",
        params![channel, chat_id],
    )?;
    // 外发确认/预览是会话级授权，删除即失效（同键重建不继承旧确认）。
    // 前缀匹配用 GLOB 而不是 LIKE：LIKE 对 ASCII 默认大小写折叠，删除 `Room`
    // 会连带清掉仍存活的 `room` 的授权；GLOB 区分大小写，通频字符只有 `*` `?`
    // `[`（会话/通道 id 白名单不含它们，仍转义兜底）。
    let escape = |value: &str| {
        value
            .replace('[', "[[]")
            .replace('*', "[*]")
            .replace('?', "[?]")
    };
    // 前缀必须带 `/` 边界：删除 room-a 不能连带清掉 room-ab 的授权。
    let prefix = format!("web_egress/{}/{}/", escape(channel), escape(chat_id));
    tx.execute(
        "DELETE FROM kv WHERE key GLOB ?1",
        params![format!("{prefix}*")],
    )?;
    let preview = format!("web_egress_preview/{}/{}", escape(channel), escape(chat_id));
    // 预览键：会话本身一条精确键；群聊按 `{room}/{vendor}` 存储。
    let preview_exact = format!("web_egress_preview/{}/{}", channel, chat_id);
    tx.execute("DELETE FROM kv WHERE key = ?1", params![preview_exact])?;
    tx.execute(
        "DELETE FROM kv WHERE key GLOB ?1",
        params![format!("{preview}/*")],
    )?;
    // 提交代次推进（P0-1）：与删除同事务——签票冻结的旧代次即刻失配。
    commit_epoch_bump_tx(tx, channel, chat_id)?;
    if let Some(sid) = session_id(tx, channel, chat_id)? {
        sync_db::on_session_delete(
            tx,
            sid,
            sync != SessionDeleteSync::Local,
            sync == SessionDeleteSync::Purge,
        )?;
    }
    let n = tx.execute(
        "DELETE FROM session WHERE channel = ?1 AND chat_id = ?2",
        params![channel, chat_id],
    )?;
    // 主动删除才一并移除分组及副本中的席位。远端删除也可能是切换到「仅本机」，
    // 这种情况下成员关系仍由分组同步决定。
    if n > 0
        && sync != SessionDeleteSync::Local
        && channel == "desktop"
        && chat_id.starts_with("ms-")
    {
        if let Some((origin, suffix)) = chat_id.rsplit_once('-').filter(|(id, _)| !id.contains('_'))
        {
            tx.execute(
                "DELETE FROM free_multi_participants \
                 WHERE vendor='session' AND id=chat_id||'-'||position AND CAST(position AS TEXT)=?2 \
                   AND (chat_id=?1 OR (chat_id GLOB ?3 AND length(chat_id)=length(?1)+38 \
                        AND substr(chat_id,-32) NOT GLOB '*[^0-9a-fA-F]*'))",
                params![origin, suffix, format!("{}_copy_*", escape(origin))],
            )?;
        }
    }
    Ok(n > 0)
}

/// 一个通道下全部置顶（连接级；[`SessionStore::session_pins`] 与列表快照共用）。
fn pins_from_conn(conn: &Connection, channel: &str) -> Result<HashMap<String, bool>> {
    let prefix = session_pin_key(channel, "");
    let mut upper = prefix.clone();
    upper.pop();
    upper.push('0');
    let mut stmt = conn.prepare_cached("SELECT key, value FROM kv WHERE key >= ?1 AND key < ?2")?;
    let rows = stmt.query_map(params![prefix, upper], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (key, value) = row?;
        if serde_json::from_str::<bool>(&value).unwrap_or(false) {
            out.insert(key[prefix.len()..].to_string(), true);
        }
    }
    Ok(out)
}
