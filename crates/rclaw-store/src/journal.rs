//! 追加式 journal 与 kv（`agent/state.sqlite` 的 `journal_event` / `kv` 表）。
//!
//! 取代旧的 `agent/plans/<plan_id>.jsonl`、`agent/workflows/<run_id>.jsonl`、
//! `agent/task_executions/{team-state,<agent>-<hash>}.jsonl` 与团队收件箱 JSON：
//! 每条事件 = `(kind, stream, seq, payload)`，`seq` 在 `(kind, stream)` 内从 1 连续递增
//! （对应 ZCode `workflow_event(run_id, sequence)` 的唯一约束），追加与读取天然有序，
//! 不再依赖文件追加的原子性与目录扫描。

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::db::{now_ms, Db};
use crate::fs::Layout;
use crate::Result;

/// PlanRun 事件流（stream = plan_id）。
pub const JOURNAL_PLAN: &str = "plan";
/// WorkflowRun 事件流（stream = run_id）。
pub const JOURNAL_WORKFLOW: &str = "workflow";
/// 团队运行态快照流（stream 固定为空串）。
pub const JOURNAL_TEAM_STATE: &str = "team_state";
/// 子 agent 执行事件流（stream = agent_id）。
pub const JOURNAL_EXEC_LOG: &str = "exec_log";
/// 团队收件箱（kv）。
pub const KV_TEAM_INBOX: &str = "team_inbox";

/// journal / kv 门面；`Clone` 共享同一连接。
#[derive(Debug, Clone)]
pub struct JournalStore {
    db: Db,
}

impl JournalStore {
    /// 独立打开 `layout.db_file`（与 [`crate::SessionStore`] 共享连接时用 `session.journal()`）。
    pub fn open(layout: &Layout) -> Result<Self> {
        Ok(JournalStore {
            db: Db::open(&layout.db_file)?,
        })
    }

    pub fn from_db(db: Db) -> Self {
        JournalStore { db }
    }

    /// 追加一条事件，返回其在 `(kind, stream)` 内的 `seq`（从 1 起）。
    pub fn append(&self, kind: &str, stream: &str, payload: &Value) -> Result<u64> {
        self.db
            .transaction(|tx| insert_event(tx, kind, stream, payload))
    }

    /// 追加一条事件，并在同一事务里只保留该流最新的 `keep_last` 条（含本条）。
    ///
    /// 给「每次变更整份落一条快照、读取只看最新一条」的流（团队运行态）用：不裁剪就是
    /// O(变更次数 × 快照大小) 的只增不减。`seq` 按 `max(seq) + 1` 生成，删旧行不影响单调性。
    pub fn append_keep_last(
        &self,
        kind: &str,
        stream: &str,
        payload: &Value,
        keep_last: usize,
    ) -> Result<u64> {
        self.db.transaction(|tx| {
            let seq = insert_event(tx, kind, stream, payload)?;
            let cutoff = (seq as i64).saturating_sub(keep_last.max(1) as i64);
            tx.execute(
                "DELETE FROM journal_event WHERE kind = ?1 AND stream = ?2 AND seq <= ?3",
                params![kind, stream, cutoff],
            )?;
            Ok(seq)
        })
    }

    /// 删除整条事件流（保留策略清理已终态的历史流用）。返回删除的事件数。
    pub fn delete_stream(&self, kind: &str, stream: &str) -> Result<usize> {
        self.db.transaction(|tx| {
            Ok(tx.execute(
                "DELETE FROM journal_event WHERE kind = ?1 AND stream = ?2",
                params![kind, stream],
            )?)
        })
    }

    /// 「先读整条流、再决定是否追加」，两步在同一个 `BEGIN IMMEDIATE` 写事务里完成。
    ///
    /// `decide` 拿到当前全部事件（`seq` 升序），返回 `(Some(payload), verdict)` 则追加并把
    /// 新事件的 `seq` 一起返回，返回 `(None, verdict)` 则什么都不写。写锁在读之前就已持有：
    /// 同进程另一次调用（连接互斥）与另一进程（桌面与 CLI 共用一个库）的写入都只能排在
    /// 本事务之后、并看到本次结果——用于「没应答过才落应答」这类判定与写入必须原子的
    /// 场景。闭包内不得再调用本 store 的其它方法（连接锁已被持有，会死锁）。
    pub fn append_guarded<T>(
        &self,
        kind: &str,
        stream: &str,
        decide: impl FnOnce(&[(u64, Value)]) -> (Option<Value>, T),
    ) -> Result<(Option<u64>, T)> {
        self.db.transaction(|tx| {
            let events = load_events(tx, kind, stream)?;
            let (payload, verdict) = decide(&events);
            let seq = match payload {
                Some(payload) => Some(insert_event(tx, kind, stream, &payload)?),
                None => None,
            };
            Ok((seq, verdict))
        })
    }

    /// 读取整个事件流（`seq` 升序）。不存在的流返回空 Vec。
    pub fn load(&self, kind: &str, stream: &str) -> Result<Vec<(u64, Value)>> {
        self.db.with(|conn| load_events(conn, kind, stream))
    }

    /// 读取整个事件流，附带 journal 全局 id（投影折叠按它严格升序）。
    pub fn load_with_ids(&self, kind: &str, stream: &str) -> Result<Vec<(i64, u64, Value)>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id, seq, payload FROM journal_event WHERE kind = ?1 AND stream = ?2 \
                 ORDER BY seq ASC",
            )?;
            let rows = stmt.query_map(params![kind, stream], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (id, seq, text) = row?;
                match serde_json::from_str::<Value>(&text) {
                    Ok(value) => out.push((id, seq.max(0) as u64, value)),
                    Err(error) => tracing::warn!(
                        "journal 事件解析失败，已跳过: kind={kind} stream={stream} seq={seq} err={error}"
                    ),
                }
            }
            Ok(out)
        })
    }

    /// 某类事件的全部流（带全局 id，按 id 升序）——启动投影重建 / 旧数据回填用。
    pub fn all_events(&self, kind: &str) -> Result<Vec<(i64, String, u64, Value)>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id, stream, seq, payload FROM journal_event WHERE kind = ?1 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![kind], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (id, stream, seq, text) = row?;
                match serde_json::from_str::<Value>(&text) {
                    Ok(value) => out.push((id, stream, seq.max(0) as u64, value)),
                    Err(error) => tracing::warn!(
                        "journal 事件解析失败，已跳过: kind={kind} stream={stream} seq={seq} err={error}"
                    ),
                }
            }
            Ok(out)
        })
    }

    /// 在调用方已有的写事务里追加一条事件，返回 `seq`（投影/终态与 outbox 必须同事务）。
    pub fn append_tx(
        &self,
        tx: &Transaction<'_>,
        kind: &str,
        stream: &str,
        payload: &Value,
    ) -> Result<u64> {
        insert_event(tx, kind, stream, payload)
    }

    /// 共享底层连接（工作流投影表与 journal 同库，事务必须落在同一条连接上）。
    pub fn db(&self) -> Db {
        self.db.clone()
    }

    /// journal 全局 id 的当前最大值（无事件时为 0）。
    pub fn max_event_id(&self) -> Result<i64> {
        self.db.with(|conn| {
            Ok(conn.query_row(
                "SELECT coalesce(max(id), 0) FROM journal_event",
                [],
                |row| row.get(0),
            )?)
        })
    }

    /// 读取事件流的最后 `limit` 条（`seq` 升序）。只关心尾部的调用方（启动恢复、状态面板）
    /// 用它代替 [`Self::load`]，避免把长流整条读进内存。不可解析的事件跳过（同 `load`）。
    pub fn load_tail(&self, kind: &str, stream: &str, limit: usize) -> Result<Vec<(u64, Value)>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT seq, payload FROM journal_event WHERE kind = ?1 AND stream = ?2 \
                 ORDER BY seq DESC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![kind, stream, limit as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (seq, text) = row?;
                match serde_json::from_str::<Value>(&text) {
                    Ok(v) => out.push((seq.max(0) as u64, v)),
                    Err(e) => tracing::warn!(
                        "journal 事件解析失败，已跳过: kind={kind} stream={stream} seq={seq} err={e}"
                    ),
                }
            }
            out.reverse();
            Ok(out)
        })
    }

    /// 最后一条事件（payload 不可解析时告警并视为不存在，与 [`Self::load`] 的跳过策略一致）。
    pub fn latest(&self, kind: &str, stream: &str) -> Result<Option<Value>> {
        self.db.with(|conn| {
            let text: Option<String> = conn
                .query_row(
                    "SELECT payload FROM journal_event WHERE kind = ?1 AND stream = ?2 \
                     ORDER BY seq DESC LIMIT 1",
                    params![kind, stream],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(text.and_then(|t| match serde_json::from_str(&t) {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::warn!(
                        "journal 最新事件解析失败，按不存在处理: kind={kind} stream={stream} err={e}"
                    );
                    None
                }
            }))
        })
    }

    /// 事件流是否存在（至少一条事件）。
    pub fn exists(&self, kind: &str, stream: &str) -> Result<bool> {
        self.db.with(|conn| {
            let n: i64 = conn.query_row(
                "SELECT count(*) FROM journal_event WHERE kind = ?1 AND stream = ?2",
                params![kind, stream],
                |row| row.get(0),
            )?;
            Ok(n > 0)
        })
    }

    /// 逐流访问某类 journal 的最后一条事件 `(stream, payload)`，流按首次出现顺序。
    ///
    /// 一条 SQL 代替「[`Self::streams`] + 逐流 [`Self::latest`]」的 N+1 点查：历史执行流
    /// 可达上千条，而会话删除级联每次都要扫一遍。访问者形态：payload 直接按调用方给的
    /// `T` 反序列化、解析一条交出一条——调用方传一个只含判定字段的探针类型，整份快照
    /// （可达数十 KB）在 Rust 侧不建 `Value` 树、不物化，每行解析完即丢；SQLite 侧为
    /// `ORDER BY m.first_id` 建临时 B-tree，全部最新事件的文本仍会过一遍 sorter（有内存
    /// 上限、超限落临时文件），峰值远低于上千份 `Value` 树。`T = Value` 则是通用取值。
    /// payload 解析不成 `T` 的流告警并跳过、继续访问后面的流，与 [`Self::latest`] 的
    /// 策略一致。
    ///
    /// 整个扫描持连接锁同步进行：闭包不得再调用本 store 的其它方法；在 async 环境里请
    /// 放到 `spawn_blocking`（见 [`Db`] 文档）。
    pub fn for_each_latest<T: DeserializeOwned>(
        &self,
        kind: &str,
        mut visit: impl FnMut(&str, T),
    ) -> Result<()> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT e.stream, e.payload FROM journal_event e \
                 JOIN (SELECT stream, max(seq) AS seq, min(id) AS first_id \
                       FROM journal_event WHERE kind = ?1 GROUP BY stream) m \
                   ON m.stream = e.stream AND m.seq = e.seq \
                 WHERE e.kind = ?1 ORDER BY m.first_id",
            )?;
            let rows = stmt.query_map(params![kind], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (stream, text) = row?;
                match serde_json::from_str::<T>(&text) {
                    Ok(value) => visit(&stream, value),
                    Err(e) => tracing::warn!(
                        "journal 最新事件解析失败，跳过该流: kind={kind} stream={stream} err={e}"
                    ),
                }
            }
            Ok(())
        })
    }

    /// 某类 journal 的全部 stream 名（去重，按首次出现顺序）。
    pub fn streams(&self, kind: &str) -> Result<Vec<String>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT stream FROM journal_event WHERE kind = ?1 GROUP BY stream ORDER BY min(id)",
            )?;
            let rows = stmt.query_map(params![kind], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 读 kv（值不可解析时告警并视为不存在：调用方会按「空」重建，而不是静默丢数据不留痕）。
    pub fn kv_get(&self, key: &str) -> Result<Option<Value>> {
        self.db.with(|conn| {
            let text: Option<String> = conn
                .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |row| {
                    row.get(0)
                })
                .optional()?;
            Ok(text.and_then(|t| match serde_json::from_str(&t) {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::warn!("kv 值解析失败，按不存在处理: key={key} err={e}");
                    None
                }
            }))
        })
    }

    /// 严格读 kv（codex R10 #26）：与 [`Self::kv_get`] 的「解析失败按不存在」不同，
    /// 值存在但不是合法 JSON 时返回错误。用于「损坏即保留原值、绝不能按空重建」的
    /// 状态（如文档待核对队列）；调用方据 `Err` 走 fail-closed。
    pub fn kv_get_strict(&self, key: &str) -> Result<Option<Value>> {
        self.db.with(|conn| {
            let text: Option<String> = conn
                .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |row| {
                    row.get(0)
                })
                .optional()?;
            match text {
                None => Ok(None),
                Some(raw) => match serde_json::from_str::<Value>(&raw) {
                    Ok(value) => Ok(Some(value)),
                    Err(error) => Err(crate::StoreError::Other(format!(
                        "kv 值解析失败（严格模式）: key={key} err={error}"
                    ))),
                },
            }
        })
    }

    pub fn kv_set(&self, key: &str, value: &Value) -> Result<()> {
        let text = serde_json::to_string(value)?;
        self.db.with(|conn| {
            conn.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            Ok(())
        })
    }

    /// 在调用方已有的写事务里写 kv（投影游标与折叠必须同事务）。
    pub fn kv_set_tx(&self, tx: &Transaction<'_>, key: &str, value: &Value) -> Result<()> {
        let text = serde_json::to_string(value)?;
        tx.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![key, text, now_ms()],
        )?;
        Ok(())
    }

    /// 带会话记录见证的 kv 写入（R6 P1-03）：记录比较与 KV 写入**同一事务**。
    ///
    /// `expected`：会话行必须仍是它；`must_be_absent`：会话行必须仍不存在；
    /// `(None, false)` = 不约束（旧入口语义）。见证失配返回 `Ok(false)`，
    /// 不写入任何内容。
    pub fn kv_set_if_session(
        &self,
        key: &str,
        value: &Value,
        channel: &str,
        chat_id: &str,
        expected: Option<i64>,
        must_be_absent: bool,
    ) -> Result<bool> {
        let text = serde_json::to_string(value)?;
        self.db.transaction(|tx| {
            if !session_record_matches(tx, channel, chat_id, expected, must_be_absent)? {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            Ok(true)
        })
    }

    /// 原子领取预览（R24 P1）：**同一事务**内核对预览 ID、会话行（value 里
    /// 冻结的 `session_row_id`）并写墓碑。领取与删除/重建不会交错。
    pub fn kv_take_preview_if_session(
        &self,
        key: &str,
        channel: &str,
        chat_id: &str,
        expected_id: &str,
    ) -> Result<Option<Value>> {
        self.db.transaction(|tx| {
            let current: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(current) = current else {
                return Ok(None);
            };
            let Ok(value) = serde_json::from_str::<Value>(&current) else {
                return Ok(None);
            };
            if value.is_null() || value.get("taken").is_some() {
                return Ok(None);
            }
            if value.get("preview_id").and_then(|id| id.as_str()) != Some(expected_id) {
                return Ok(None);
            }
            let current_session: Option<i64> = tx
                .query_row(
                    "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(sid) = current_session else {
                return Ok(None);
            };
            if let Some(expected) = value.get("session_row_id").and_then(|id| id.as_i64()) {
                if expected != sid {
                    // 同一 chat_id 已删除后重建：旧预览不能领取到新会话。
                    return Ok(None);
                }
            }
            let text = serde_json::to_string(&serde_json::json!({ "taken": expected_id }))?;
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            Ok(Some(value))
        })
    }

    /// 原子领取预览（不要求会话行；群聊房间 scope 用，R25 P1）。比较预览 ID
    /// 后写墓碑；预览若冻结了 `session_row_id` 也不在这里核对。
    pub fn kv_take_preview_if_key(&self, key: &str, expected_id: &str) -> Result<Option<Value>> {
        self.db.transaction(|tx| {
            let current: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(current) = current else {
                return Ok(None);
            };
            let Ok(value) = serde_json::from_str::<Value>(&current) else {
                return Ok(None);
            };
            if value.is_null() || value.get("taken").is_some() {
                return Ok(None);
            }
            if value.get("preview_id").and_then(|id| id.as_str()) != Some(expected_id) {
                return Ok(None);
            }
            let text = serde_json::to_string(&serde_json::json!({ "taken": expected_id }))?;
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            Ok(Some(value))
        })
    }

    /// 确认写授权（R25 P1）：**同一事务**内核对会话行（单聊；首发要求仍无行）、
    /// 预览键当前是**本次领取**的墓碑，再写授权。群聊传 `session=None`。
    #[allow(clippy::too_many_arguments)]
    pub fn kv_confirm_after_take(
        &self,
        key: &str,
        value: &Value,
        preview_key: &str,
        expected_preview: &str,
        session: Option<(&str, &str)>,
        expected_session: Option<i64>,
    ) -> Result<bool> {
        let text = serde_json::to_string(value)?;
        self.db.transaction(|tx| {
            if let Some((channel, chat_id)) = session {
                let current: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                        params![channel, chat_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match expected_session {
                    Some(expected) => {
                        if current != Some(expected) {
                            return Ok(false);
                        }
                    }
                    // 首发确认：那一刻仍应没有会话行（消息尚未追加）。
                    None => {
                        if current.is_some() {
                            return Ok(false);
                        }
                    }
                }
            }
            let current_preview: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    params![preview_key],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(current_preview) = current_preview else {
                return Ok(false);
            };
            let Ok(current_preview) = serde_json::from_str::<Value>(&current_preview) else {
                return Ok(false);
            };
            if current_preview.get("taken").and_then(|id| id.as_str())
                != Some(expected_preview)
            {
                // 更新的一次领取已发生：旧确认不得覆盖。
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            Ok(true)
        })
    }

    /// 条件恢复预览（R22 P1-04）：**同一事务**内核对会话行（可选 row_id）、
    /// 当前预览值并写回。会话已删除 / 同键重建 / 当前已有不同预览 → 不写，
    /// 返回 `Ok(false)`；读库错误向上返回。
    pub fn kv_restore_preview_if_session(
        &self,
        key: &str,
        value: &Value,
        channel: &str,
        chat_id: &str,
        expected_session: Option<i64>,
        expected_preview: &str,
    ) -> Result<bool> {
        let text = serde_json::to_string(value)?;
        self.db.transaction(|tx| {
            let current_session: Option<i64> = tx
                .query_row(
                    "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(sid) = current_session else {
                return Ok(false);
            };
            if let Some(expected) = expected_session {
                if expected != sid {
                    // 同键删除后重建：旧预览不属于新会话。
                    return Ok(false);
                }
            }
            let current: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(current) = current {
                let Ok(current) = serde_json::from_str::<Value>(&current) else {
                    return Ok(false);
                };
                if !current.is_null() {
                    if current.get("taken").and_then(|id| id.as_str()) == Some(expected_preview) {
                        // 本次领取留下的墓碑：允许回滚写回。
                    } else if current.get("taken").is_some() {
                        // 期间已有别的领取：不能把更早的预览写回
                        //（R23 P1-04：A 领取后 B 创建并领取的空值歧义）。
                        return Ok(false);
                    } else {
                        // 同一预览已在位（幂等）或已被更新的预览替换（保留新值）。
                        return Ok(current == *value);
                    }
                }
            }
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            Ok(true)
        })
    }

    /// 带会话记录见证的 kv 删除（R6 P1-03）：比较与删除同一事务，失配返回
    /// `Ok(false)` 且不删除。目标本就不存在时按幂等成功返回 `Ok(true)`（`/goal clear`）。
    pub fn kv_delete_if_session(
        &self,
        key: &str,
        channel: &str,
        chat_id: &str,
        expected: Option<i64>,
        must_be_absent: bool,
    ) -> Result<bool> {
        self.db.transaction(|tx| {
            if !session_record_matches(tx, channel, chat_id, expected, must_be_absent)? {
                return Ok(false);
            }
            tx.execute("DELETE FROM kv WHERE key = ?1", params![key])?;
            Ok(true)
        })
    }

    /// 原子 CAS（R15-05/P1）：仅当现值 JSON 等于 `expected` 时写入 `value`。
    /// 比较与写入在**同一事务**里——此前「读出来比一下再写」两步之间可被
    /// 显式用户设置插队，旧修正会覆盖新选择。
    pub fn kv_compare_and_set(
        &self,
        key: &str,
        expected: &serde_json::Value,
        value: &serde_json::Value,
    ) -> Result<bool> {
        let expected_text = serde_json::to_string(expected)?;
        let value_text = serde_json::to_string(value)?;
        self.db.transaction(|tx| {
            let current: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()?;
            match current {
                // 现值 JSON 语义相等即放行（kv 是字符串存储，重序列化可能差异）。
                Some(current_text) => {
                    let same = serde_json::from_str::<serde_json::Value>(&current_text)
                        .map(|parsed| parsed == *expected)
                        .unwrap_or(false)
                        || current_text == expected_text;
                    if !same {
                        return Ok(false);
                    }
                }
                None => return Ok(false),
            }
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3)                  ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, value_text, now_ms()],
            )?;
            Ok(true)
        })
    }

    /// 在调用方已有的写事务里删 kv（供行主键守卫的复合写入复用）。
    pub fn kv_delete_tx(&self, tx: &Transaction<'_>, key: &str) -> Result<()> {
        tx.execute("DELETE FROM kv WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn kv_delete(&self, key: &str) -> Result<()> {
        self.db.with(|conn| {
            conn.execute("DELETE FROM kv WHERE key = ?1", params![key])?;
            Ok(())
        })
    }

    /// 单快照读取两个 kv（会话目标原值与本地代次必须来自同一读快照）。
    pub fn kv_get_two(&self, key_a: &str, key_b: &str) -> Result<(Option<Value>, Option<Value>)> {
        self.db.read_snapshot(|conn| {
            let read = |key: &str| -> Result<Option<Value>> {
                let text: Option<String> = conn
                    .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |row| {
                        row.get(0)
                    })
                    .optional()?;
                text.map(|raw| {
                    serde_json::from_str(&raw).map_err(|error| {
                        crate::StoreError::Other(format!("kv 解析失败: key={key} err={error}"))
                    })
                })
                .transpose()
            };
            Ok((read(key_a)?, read(key_b)?))
        })
    }

    /// 设定目标并在同一事务递增本地代次（同值同毫秒重设不会在写入与递增之间
    /// 留下旧完成删除新目标的窗口）。
    pub fn kv_set_and_increment(&self, key: &str, value: &Value, gen_key: &str) -> Result<i64> {
        let text = serde_json::to_string(value)?;
        self.db.transaction(|tx| {
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            increment_goal_generation_tx(tx, gen_key)
        })
    }

    /// 带会话记录见证的目标设定 + 代次递增（同一事务；见证失配返回 Ok(None)）。
    #[allow(clippy::too_many_arguments)]
    pub fn kv_set_if_session_and_increment(
        &self,
        key: &str,
        value: &Value,
        channel: &str,
        chat_id: &str,
        expected: Option<i64>,
        must_be_absent: bool,
        gen_key: &str,
    ) -> Result<Option<i64>> {
        let text = serde_json::to_string(value)?;
        self.db.transaction(|tx| {
            if !session_record_matches(tx, channel, chat_id, expected, must_be_absent)? {
                return Ok(None);
            }
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            Ok(Some(increment_goal_generation_tx(tx, gen_key)?))
        })
    }

    /// 原子自增一个整数 kv（不存在按 0 起算），返回新值。写事务内读-加-写一体，
    /// 同进程并发设定目标也不会拿到同一个代次。
    pub fn kv_increment(&self, key: &str) -> Result<i64> {
        self.db.transaction(|tx| {
            let current: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()?;
            let current = current
                .and_then(|text| serde_json::from_str::<i64>(&text).ok())
                .unwrap_or(0);
            let next = current.saturating_add(1);
            let text = serde_json::to_string(&next)?;
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            Ok(next)
        })
    }

    /// 会话目标的原子条件清除：同一写事务里复核会话行身份、目标原值（完整 JSON
    /// 文本）与本地代次；全部匹配才删除目标键。返回是否真的删掉——没删成 = 目标
    /// 已更换 / 会话已重建 / 代次已前进，调用方不得发「已达成」回执。
    #[allow(clippy::too_many_arguments)]
    pub fn kv_delete_if_session_goal(
        &self,
        key: &str,
        expected: &serde_json::Value,
        channel: &str,
        chat_id: &str,
        expected_record: Option<i64>,
        gen_key: &str,
        expected_gen: i64,
    ) -> Result<bool> {
        let expected_text = serde_json::to_string(expected)?;
        self.db.transaction(|tx| {
            if !session_record_matches(tx, channel, chat_id, expected_record, false)? {
                return Ok(false);
            }
            let current_gen: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    params![gen_key],
                    |row| row.get(0),
                )
                .optional()?;
            // 仅旧目标缺代次键时按零兼容，损坏的代次不能作为清除依据。
            let current_gen = match current_gen {
                Some(text) => serde_json::from_str::<i64>(&text).ok(),
                None => Some(0),
            };
            // 审计结束到最终提交之间用户仍可暂停，此时保留目标和已核实的进度。
            if current_gen != Some(expected_gen)
                || crate::session::goal::Pause::read(tx, channel, chat_id, expected_gen)?
                    .is_some_and(|state| state.paused_at.is_some())
            {
                return Ok(false);
            }
            let deleted = tx.execute(
                "DELETE FROM kv WHERE key = ?1 AND value = ?2",
                params![key, expected_text],
            )?;
            Ok(deleted > 0)
        })
    }

    /// 条件删除（原子）：仅当现值与 `expected` 完全一致时删除，返回是否真的删了。
    ///
    /// 「读到 → 比对 → 删」三步各自进出数据库互斥锁，并发写可以插在中间把值换掉，
    /// 最后一步的无条件删就会端掉别人的数据——比对与删除必须在同一条 SQL 里。
    /// 序列化形态确定（serde_json BTreeMap 键序），`kv_set` 写入的值与 `kv_get` 读回
    /// 再序列化的结果逐字节一致，字符串比较可靠。
    pub fn kv_delete_if(&self, key: &str, expected: &Value) -> Result<bool> {
        let text = serde_json::to_string(expected)?;
        self.db.with(|conn| {
            let deleted = conn.execute(
                "DELETE FROM kv WHERE key = ?1 AND value = ?2",
                params![key, text],
            )?;
            Ok(deleted > 0)
        })
    }
}

/// 事务内递增整数 kv（不存在按 0 起算）。
/// 调用方在写目标的同一事务内推进本机代次，坏值或溢出时一并回滚。
pub fn increment_goal_generation_tx(tx: &Connection, key: &str) -> Result<i64> {
    let current: Option<String> = tx
        .query_row("SELECT value FROM kv WHERE key = ?1", params![key], |row| {
            row.get(0)
        })
        .optional()?;
    let current = current
        .as_deref()
        .map(serde_json::from_str::<i64>)
        .transpose()?
        .unwrap_or(0);
    let next = current
        .checked_add(1)
        .filter(|value| *value > 0)
        .ok_or_else(|| crate::StoreError::Other("目标代次无效或已溢出".into()))?;
    let text = serde_json::to_string(&next)?;
    tx.execute(
        "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, text, now_ms()],
    )?;
    Ok(next)
}

/// 会话记录见证（R6 P1-03）：在调用方事务里核对会话行身份。
fn session_record_matches(
    tx: &Transaction<'_>,
    channel: &str,
    chat_id: &str,
    expected: Option<i64>,
    must_be_absent: bool,
) -> Result<bool> {
    let current: Option<i64> = tx
        .query_row(
            "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
            params![channel, chat_id],
            |row| row.get(0),
        )
        .optional()?;
    if must_be_absent {
        return Ok(current.is_none());
    }
    if let Some(expected) = expected {
        return Ok(current == Some(expected));
    }
    Ok(true)
}

/// 在给定连接 / 事务上追加一条事件，返回其 `seq`。`seq = max(seq) + 1` 必须与 INSERT 同在
/// 一个写事务里（调用方保证），否则两个写者会算出同一个 `seq`。
fn insert_event(conn: &Connection, kind: &str, stream: &str, payload: &Value) -> Result<u64> {
    let text = serde_json::to_string(payload)?;
    let next: i64 = conn.query_row(
        "SELECT coalesce(max(seq), 0) + 1 FROM journal_event WHERE kind = ?1 AND stream = ?2",
        params![kind, stream],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO journal_event(kind, stream, seq, ts, payload) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![kind, stream, next, now_ms(), text],
    )?;
    Ok(next.max(0) as u64)
}

/// 在给定连接 / 事务上读取整条事件流（`seq` 升序）；不可解析的事件告警后跳过。
fn load_events(conn: &Connection, kind: &str, stream: &str) -> Result<Vec<(u64, Value)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT seq, payload FROM journal_event WHERE kind = ?1 AND stream = ?2 ORDER BY seq",
    )?;
    let rows = stmt.query_map(params![kind, stream], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (seq, text) = row?;
        match serde_json::from_str::<Value>(&text) {
            Ok(v) => out.push((seq.max(0) as u64, v)),
            Err(e) => tracing::warn!(
                "journal 事件解析失败，已跳过: kind={kind} stream={stream} seq={seq} err={e}"
            ),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, JournalStore) {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("agent"));
        let journal = JournalStore::open(&layout).unwrap();
        (dir, journal)
    }

    #[test]
    fn seq_is_per_stream_and_ordered() {
        let (_dir, j) = store();
        assert_eq!(j.append(JOURNAL_PLAN, "p1", &json!({"e": 1})).unwrap(), 1);
        assert_eq!(j.append(JOURNAL_PLAN, "p1", &json!({"e": 2})).unwrap(), 2);
        assert_eq!(j.append(JOURNAL_PLAN, "p2", &json!({"e": 1})).unwrap(), 1);
        assert_eq!(
            j.append(JOURNAL_WORKFLOW, "p1", &json!({"w": 1})).unwrap(),
            1
        );

        let p1 = j.load(JOURNAL_PLAN, "p1").unwrap();
        assert_eq!(p1.len(), 2);
        assert_eq!(p1[0], (1, json!({"e": 1})));
        assert_eq!(p1[1], (2, json!({"e": 2})));
        assert_eq!(j.latest(JOURNAL_PLAN, "p1").unwrap(), Some(json!({"e": 2})));
        assert_eq!(j.latest(JOURNAL_PLAN, "nope").unwrap(), None);
        assert!(j.load(JOURNAL_PLAN, "nope").unwrap().is_empty());
        assert!(j.exists(JOURNAL_PLAN, "p2").unwrap());
        assert!(!j.exists(JOURNAL_EXEC_LOG, "p2").unwrap());
        assert_eq!(j.streams(JOURNAL_PLAN).unwrap(), vec!["p1", "p2"]);
        assert_eq!(j.streams(JOURNAL_WORKFLOW).unwrap(), vec!["p1"]);
        // load_tail：只取尾部、仍按 seq 升序；limit 超过长度等价于 load；空流为空。
        j.append(JOURNAL_PLAN, "p1", &json!({"e": 3})).unwrap();
        assert_eq!(
            j.load_tail(JOURNAL_PLAN, "p1", 2).unwrap(),
            vec![(2, json!({"e": 2})), (3, json!({"e": 3}))]
        );
        assert_eq!(
            j.load_tail(JOURNAL_PLAN, "p1", 10).unwrap(),
            j.load(JOURNAL_PLAN, "p1").unwrap()
        );
        assert!(j.load_tail(JOURNAL_PLAN, "nope", 5).unwrap().is_empty());
    }

    fn collect_latest<T: DeserializeOwned>(j: &JournalStore, kind: &str) -> Vec<(String, T)> {
        let mut out = Vec::new();
        j.for_each_latest::<T>(kind, |stream, value| out.push((stream.to_string(), value)))
            .unwrap();
        out
    }

    #[test]
    fn for_each_latest_visits_each_streams_last_event_in_first_seen_order() {
        let (_dir, j) = store();
        // p2 先出现、odd 其次、p1 最后出现但事件更多：顺序按首次出现，取值按各自最大 seq。
        // odd 夹在中间：探针解析不了它时必须跳过并继续访问 p1，而不是在它那里停下。
        j.append(JOURNAL_EXEC_LOG, "p2", &json!({"e": "p2-1", "n": 1}))
            .unwrap();
        j.append(JOURNAL_EXEC_LOG, "odd", &json!({"n": 3})).unwrap();
        j.append(JOURNAL_EXEC_LOG, "p1", &json!({"e": "p1-1", "n": 1}))
            .unwrap();
        j.append(JOURNAL_EXEC_LOG, "p1", &json!({"e": "p1-2", "n": 2}))
            .unwrap();
        j.append(JOURNAL_EXEC_LOG, "p2", &json!({"e": "p2-2", "n": 2}))
            .unwrap();
        // 其它 kind 的同名流不混进来。
        j.append(JOURNAL_PLAN, "p1", &json!({"e": "plan"})).unwrap();
        assert_eq!(
            collect_latest::<Value>(&j, JOURNAL_EXEC_LOG),
            vec![
                ("p2".to_string(), json!({"e": "p2-2", "n": 2})),
                ("odd".to_string(), json!({"n": 3})),
                ("p1".to_string(), json!({"e": "p1-2", "n": 2})),
            ]
        );
        assert!(collect_latest::<Value>(&j, JOURNAL_WORKFLOW).is_empty());
        // 与逐流 latest 一致。
        for (stream, value) in collect_latest::<Value>(&j, JOURNAL_EXEC_LOG) {
            assert_eq!(j.latest(JOURNAL_EXEC_LOG, &stream).unwrap(), Some(value));
        }

        // 探针类型：只取判定字段，其余字段忽略；解析不成探针的 odd 被跳过，后面的 p1 照常访问。
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Probe {
            e: String,
        }
        assert_eq!(
            collect_latest::<Probe>(&j, JOURNAL_EXEC_LOG),
            vec![
                ("p2".to_string(), Probe { e: "p2-2".into() }),
                ("p1".to_string(), Probe { e: "p1-2".into() }),
            ]
        );
    }

    #[test]
    fn kv_roundtrip_and_overwrite() {
        let (_dir, j) = store();
        assert_eq!(j.kv_get(KV_TEAM_INBOX).unwrap(), None);
        j.kv_set(KV_TEAM_INBOX, &json!({"unread": 1})).unwrap();
        assert_eq!(j.kv_get(KV_TEAM_INBOX).unwrap(), Some(json!({"unread": 1})));
        j.kv_set(KV_TEAM_INBOX, &json!({"unread": 0})).unwrap();
        assert_eq!(j.kv_get(KV_TEAM_INBOX).unwrap(), Some(json!({"unread": 0})));
        j.kv_delete(KV_TEAM_INBOX).unwrap();
        assert_eq!(j.kv_get(KV_TEAM_INBOX).unwrap(), None);
    }

    #[test]
    fn kv_delete_if_only_removes_the_expected_value() {
        let (_dir, j) = store();
        j.kv_set("k", &json!({"created_at": 1, "objective": "A"}))
            .unwrap();
        // 值不符（目标已被 /goal 换掉）：不删，返回 false。
        assert!(!j
            .kv_delete_if("k", &json!({"created_at": 0, "objective": "A"}))
            .unwrap());
        assert!(j.kv_get("k").unwrap().is_some());
        // 值一致（读回的 Value 再序列化与库内文本逐字节一致）：原子删除。
        let current = j.kv_get("k").unwrap().unwrap();
        assert!(j.kv_delete_if("k", &current).unwrap());
        assert_eq!(j.kv_get("k").unwrap(), None);
        // 键不存在：false 而非错误（幂等）。
        assert!(!j.kv_delete_if("k", &current).unwrap());
    }

    #[test]
    fn session_store_journal_writes_are_visible_to_separately_opened_journal() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("agent"));
        let session = crate::SessionStore::open(layout).unwrap();
        let j = session.journal();
        j.append(JOURNAL_TEAM_STATE, "", &json!({"teams": {}}))
            .unwrap();
        // 第二个连接打开同一 state.sqlite：事务已提交，立即可见。
        let again = JournalStore::open(session.layout()).unwrap();
        assert_eq!(again.load(JOURNAL_TEAM_STATE, "").unwrap().len(), 1);
    }

    #[test]
    fn corrupt_payloads_are_skipped_with_warning_not_error() {
        let (_dir, j) = store();
        j.append(JOURNAL_PLAN, "p", &json!({"ok": 1})).unwrap();
        j.kv_set("k", &json!({"ok": 1})).unwrap();
        // 直接篡改落库内容，模拟损坏。
        j.db.with(|conn| {
            conn.execute("UPDATE journal_event SET payload = '{not json'", [])?;
            conn.execute("UPDATE kv SET value = '{not json'", [])?;
            Ok(())
        })
        .unwrap();
        assert!(j.load(JOURNAL_PLAN, "p").unwrap().is_empty());
        assert_eq!(j.latest(JOURNAL_PLAN, "p").unwrap(), None);
        assert!(j.exists(JOURNAL_PLAN, "p").unwrap(), "行仍在，只是不可解析");
        assert_eq!(j.kv_get("k").unwrap(), None);
    }

    #[test]
    fn append_guarded_decides_on_current_stream_and_is_atomic_across_connections() {
        let (_dir, j) = store();
        j.append(JOURNAL_PLAN, "p", &json!({"event": "asked", "q": "q1"}))
            .unwrap();
        let resolve = |events: &[(u64, Value)]| {
            let resolved = events
                .iter()
                .any(|(_, event)| event["event"] == "resolved" && event["q"] == "q1");
            if resolved {
                (None, "already_resolved")
            } else {
                (Some(json!({"event": "resolved", "q": "q1"})), "resolved")
            }
        };
        // 首次：流里没有应答 → 追加，seq 紧随其后。
        assert_eq!(
            j.append_guarded(JOURNAL_PLAN, "p", resolve).unwrap(),
            (Some(2), "resolved")
        );
        // 另一条连接（另一进程的等价物）再试：读到的是已提交的应答 → 不写。
        let other =
            JournalStore::open(&Layout::new(j.db.path().parent().unwrap().to_path_buf())).unwrap();
        assert_eq!(
            other.append_guarded(JOURNAL_PLAN, "p", resolve).unwrap(),
            (None, "already_resolved")
        );
        assert_eq!(j.load(JOURNAL_PLAN, "p").unwrap().len(), 2, "只有一条应答");
        // 不写的分支不会占用 seq。
        assert_eq!(
            j.append(JOURNAL_PLAN, "p", &json!({"event": "done"}))
                .unwrap(),
            3
        );
    }
}
