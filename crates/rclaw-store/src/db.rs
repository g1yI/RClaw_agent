//! `agent/state.sqlite`：机器状态单库（连接、PRAGMA、schema 迁移、事务封装）。
//!
//! 设计参考 ZCode 的 `sqlite-session-store`：
//! - 单文件 WAL 库，`busy_timeout` 兜底同进程多连接；
//! - 写事务一律 `BEGIN IMMEDIATE`（拿写锁后再读，避免升级死锁）；
//! - schema 以 `PRAGMA user_version` 版本化；RClaw 没有旧数据，v1 一次建全。
//!
//! 库里只放「机器写入的运行状态」：会话消息、rewind 文件 checkpoint、usage 锚点、
//! PlanRun / WorkflowRun / 团队 journal、团队收件箱。给人读改的文件
//! （MEMORY.md、daily、SOUL/USER、cron.json、skills）仍留在文件系统。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::Result;

/// 当前 schema 版本（`PRAGMA user_version`）。
pub const SCHEMA_VERSION: i64 = 25;

/// v1 → v2：`file_checkpoint` 加 `anchor_message_id` 列（checkpoint 与同事务写入的
/// tool_result 消息行的关联；「fork + 文件回滚到锚点」按它切回滚集。旧行 NULL =
/// 迁移前的记录，归属未知，按消息锚点回滚时不参与）。
const SCHEMA_V2_MIGRATION: &str =
    "ALTER TABLE file_checkpoint ADD COLUMN anchor_message_id INTEGER;";

/// v2 → v3：工作流运行态（8 张表一次建全，避免多次 user_version 迁移）。
///
/// P1 实现前五张（run / script_version / effect / notification / request），
/// `workflow_process` 在 P3 启用，`workflow_hole` / `workflow_question` 在 P4 启用；
/// 后三张在更低阶段空置不影响读写。
const SCHEMA_V3: &str = r#"
CREATE TABLE IF NOT EXISTS workflow_run (
  run_id              TEXT PRIMARY KEY,
  cwd                 TEXT NOT NULL DEFAULT '',
  session_key         TEXT NOT NULL DEFAULT '',
  label               TEXT NOT NULL,
  source_path         TEXT,
  snapshot_path       TEXT NOT NULL DEFAULT '',
  snapshot_hash       TEXT NOT NULL DEFAULT '',
  script_generation   INTEGER NOT NULL DEFAULT 1,
  exec_generation     INTEGER NOT NULL DEFAULT 0,
  legacy              INTEGER NOT NULL DEFAULT 0,
  resumable           INTEGER NOT NULL DEFAULT 1,
  status              TEXT NOT NULL,
  queued_reason       TEXT,
  stop_reason         TEXT,
  stop_origin         TEXT,
  requires_fresh_auth INTEGER NOT NULL DEFAULT 0,
  capacity_owner      TEXT,
  capacity_claim_for  TEXT,
  resumed_from        TEXT,
  superseded_by       TEXT,
  started_by          TEXT NOT NULL DEFAULT 'main',
  execution_config    TEXT NOT NULL DEFAULT '{}',
  owner_instance      TEXT,
  lease_until         INTEGER,
  last_event_id       INTEGER NOT NULL DEFAULT 0,
  elapsed_runtime_ms  INTEGER NOT NULL DEFAULT 0,
  cache_closed        INTEGER NOT NULL DEFAULT 0,
  created_at          INTEGER NOT NULL,
  updated_at          INTEGER NOT NULL,
  heartbeat_at        INTEGER NOT NULL DEFAULT 0,
  spent_tokens        INTEGER NOT NULL DEFAULT 0,
  result_json         TEXT,
  result_handle       TEXT,
  error               TEXT
);
CREATE INDEX IF NOT EXISTS workflow_run_cwd_updated ON workflow_run(cwd, updated_at DESC);
CREATE INDEX IF NOT EXISTS workflow_run_status ON workflow_run(status);

CREATE TABLE IF NOT EXISTS workflow_script_version (
  run_id            TEXT NOT NULL,
  script_generation INTEGER NOT NULL,
  path              TEXT NOT NULL,
  hash              TEXT NOT NULL,
  parent_hash       TEXT,
  reason            TEXT NOT NULL,
  replay_prefix     INTEGER NOT NULL DEFAULT 0,
  created_at        INTEGER NOT NULL,
  PRIMARY KEY (run_id, script_generation)
);

CREATE TABLE IF NOT EXISTS workflow_effect (
  run_id                  TEXT NOT NULL,
  effect_key              TEXT NOT NULL,
  first_script_generation INTEGER NOT NULL,
  last_exec_generation    INTEGER NOT NULL,
  call_index              INTEGER NOT NULL,
  op                      TEXT NOT NULL,
  is_write                INTEGER NOT NULL DEFAULT 0,
  args_hash               TEXT NOT NULL,
  args_preview            TEXT,
  status                  TEXT NOT NULL,
  result                  TEXT,
  decision                TEXT,
  decision_exec_generation INTEGER,
  substitute_result       TEXT,
  decided_by              TEXT,
  created_at              INTEGER NOT NULL,
  updated_at              INTEGER NOT NULL,
  PRIMARY KEY (run_id, effect_key)
);

CREATE TABLE IF NOT EXISTS workflow_process (
  run_id          TEXT NOT NULL,
  exec_generation INTEGER NOT NULL,
  process_id      TEXT NOT NULL,
  root_pid        INTEGER NOT NULL,
  state           TEXT NOT NULL,
  created_at      INTEGER NOT NULL,
  exited_at       INTEGER,
  PRIMARY KEY (run_id, exec_generation, process_id)
);

CREATE TABLE IF NOT EXISTS workflow_hole (
  run_id             TEXT NOT NULL,
  hole_id            TEXT NOT NULL,
  script_generation  INTEGER NOT NULL,
  name               TEXT NOT NULL,
  prompt             TEXT,
  state              TEXT NOT NULL,
  last_rejected_hash TEXT,
  created_at         INTEGER NOT NULL,
  updated_at         INTEGER NOT NULL,
  PRIMARY KEY (run_id, hole_id)
);

CREATE TABLE IF NOT EXISTS workflow_question (
  question_id     TEXT PRIMARY KEY,
  run_id          TEXT NOT NULL,
  exec_generation INTEGER NOT NULL,
  actor           TEXT NOT NULL,
  question        TEXT NOT NULL,
  state           TEXT NOT NULL,
  answer          TEXT,
  created_at      INTEGER NOT NULL,
  answered_at     INTEGER,
  question_key    TEXT
);
CREATE INDEX IF NOT EXISTS workflow_question_run ON workflow_question(run_id, state);

CREATE TABLE IF NOT EXISTS workflow_notification (
  id           TEXT PRIMARY KEY,
  run_id       TEXT NOT NULL,
  session_key  TEXT NOT NULL,
  channel      TEXT NOT NULL,
  chat_id      TEXT NOT NULL,
  payload      TEXT NOT NULL,
  state        TEXT NOT NULL,
  attempts     INTEGER NOT NULL DEFAULT 0,
  last_error   TEXT,
  next_at       INTEGER NOT NULL,
  scheduled_at INTEGER,
  consumed_at  INTEGER,
  created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS workflow_notification_state ON workflow_notification(state, next_at);

CREATE TABLE IF NOT EXISTS workflow_request (
  scope      TEXT NOT NULL,
  request_id TEXT NOT NULL,
  digest     TEXT NOT NULL,
  state      TEXT NOT NULL,
  run_id     TEXT,
  response   TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (scope, request_id)
);
"#;

/// v3 → v4：工具调用侧表 `tool_call_meta`——每条 tool_use 在执行期才知道、而
/// `ToolUse` / `ToolResult` 块本身不携带的事实：归属的 Skill（Manifest 专用入口 /
/// 触发激活的 SKILL.md 读取）、起止时间、是否失败。桌面 / 安卓会话面板的「工具调用
/// 可展开观察」据此在重启 / 重装后仍能还原「用了哪个 skill、耗时多久、成功与否」；
/// 入参与结果正文仍以消息行里的 `ToolUse` / `ToolResult` 块为唯一事实源，不复制。
///
/// 主键含 `message_id`：provider 生成的 tool_use id 只保证一次响应内唯一（`call_0`
/// 这类短 id 跨轮必然重复），不能单独作键。行与所属工具链同事务写入
/// （`append_tool_chain_full`），要么都在、要么都不在。
const SCHEMA_V4: &str = r#"
CREATE TABLE IF NOT EXISTS tool_call_meta (
  session_id  INTEGER NOT NULL REFERENCES session(id) ON DELETE CASCADE,
  message_id  INTEGER NOT NULL,
  tool_use_id TEXT    NOT NULL,
  meta        TEXT    NOT NULL,
  PRIMARY KEY (session_id, message_id, tool_use_id)
);
"#;

/// v1 schema。字段语义见 `docs/superpowers/specs/2026-10-12-sqlite-state-store-design.md`。
const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS session (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  channel     TEXT    NOT NULL,
  chat_id     TEXT    NOT NULL,
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL,
  archived_at INTEGER,
  UNIQUE(channel, chat_id)
);

CREATE TABLE IF NOT EXISTS message (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id INTEGER NOT NULL REFERENCES session(id) ON DELETE CASCADE,
  role       TEXT    NOT NULL,
  ts         INTEGER NOT NULL,
  data       TEXT    NOT NULL,
  meta       TEXT
);
CREATE INDEX IF NOT EXISTS message_session_idx ON message(session_id, id);
CREATE INDEX IF NOT EXISTS message_boundary_idx ON message(session_id, id) WHERE meta IS NOT NULL;

CREATE TABLE IF NOT EXISTS file_checkpoint (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id  INTEGER NOT NULL REFERENCES session(id) ON DELETE CASCADE,
  group_id    INTEGER NOT NULL,
  path        TEXT    NOT NULL,
  before      TEXT,
  before_hash TEXT,
  after_hash  TEXT,
  is_rewind   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS file_checkpoint_session_idx ON file_checkpoint(session_id, id);

CREATE TABLE IF NOT EXISTS usage_anchor (
  channel           TEXT    NOT NULL,
  chat_id           TEXT    NOT NULL,
  cron_job_id       TEXT    NOT NULL DEFAULT '',
  total_tokens      INTEGER NOT NULL,
  anchor_message_id INTEGER NOT NULL,
  updated_at        INTEGER NOT NULL,
  PRIMARY KEY(channel, chat_id, cron_job_id)
);

CREATE TABLE IF NOT EXISTS journal_event (
  id      INTEGER PRIMARY KEY AUTOINCREMENT,
  kind    TEXT    NOT NULL,
  stream  TEXT    NOT NULL,
  seq     INTEGER NOT NULL,
  ts      INTEGER NOT NULL,
  payload TEXT    NOT NULL,
  UNIQUE(kind, stream, seq)
);

CREATE TABLE IF NOT EXISTS kv (
  key        TEXT PRIMARY KEY,
  value      TEXT    NOT NULL,
  updated_at INTEGER NOT NULL
);
"#;

/// 一个打开的状态库连接（可 `Clone` 共享；内部 `Mutex` 串行化同一连接上的操作）。
///
/// rusqlite 的 `Connection` 不是 `Sync`，而 RClaw 的 store 需要在 tokio 任务间共享，
/// 所以用 `Arc<Mutex<_>>`。追加 / 加载单会话等热路径是毫秒级同步调用，不跨 `await`
/// 持锁；全库扫描类操作（`search_messages` / `scan_messages` / `VACUUM`）耗时与库体积
/// 成正比，调用方应放到 `spawn_blocking`，并且不要在持锁回调里再调 store 方法
/// （`std::sync::Mutex` 不可重入，会死锁）。
#[derive(Clone)]
pub struct Db {
    inner: Arc<Mutex<Connection>>,
    path: PathBuf,
    /// 这个库的 `-wal` 文件；没能进 WAL 模式时是 `None`。见 [`Db::flush`]。
    wal: Option<PathBuf>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").field("path", &self.path).finish()
    }
}

impl Db {
    /// 打开（必要时创建）状态库并把 schema 迁移到当前版本。
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        let wal = configure(&conn)?.then(|| wal_path(&conn, path));
        migrate(&conn, path)?;
        // 同步表在不在，打开时看一眼（一次 kv 主键查询），结果记成进程里的一个记号：没开过
        // 多端同步的进程，之后每个 turn 都不必再为这件事碰库（`sync_db::sync_tables_seen`）。
        let _ = crate::sync_db::sync_tables_exist(&conn);
        Ok(Db {
            inner: Arc::new(Mutex::new(conn)),
            path: path.to_path_buf(),
            wal,
        })
    }

    /// 库文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // 持锁期间 panic 只会发生在调用方闭包里（SQLite 本身不 panic）；连接仍然可用，
        // 直接接管而不是让整个 store 永久不可用。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 在连接上执行只读 / 单语句操作。
    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.lock();
        f(&conn)
    }

    /// 在一个 `BEGIN DEFERRED` 读事务里执行【多条】只读语句：WAL 下从第一条 SELECT 起就固定
    /// 在同一个快照，直到事务结束。进程内的写者由连接互斥锁串行、本就不会交错，但桌面 +
    /// CLI 共用一个 `agent/` 时另一进程可以在两条语句之间提交——拼接活动视图的几段 SELECT
    /// 若各看各的快照，刚提交的 boundary 会以普通 user 行混进 `after` 段（一个视图里两份
    /// 摘要）。只读，结束时回滚。
    pub(crate) fn read_snapshot<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let out = f(&tx)?;
        tx.finish()?;
        Ok(out)
    }

    /// 在 `BEGIN IMMEDIATE` 写事务里执行一组操作；闭包返回 `Err` 自动回滚。
    pub fn transaction<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// 「落盘点」：把这之前已经提交的事务真正落到盘上。**不持连接锁**。
    ///
    /// 库平时是 `synchronous=NORMAL`：提交只写进 WAL、不 fsync，断电 / 系统崩溃时最后几笔
    /// 已提交的事务可能回滚。多端同步在把本机状态写到远端之前必须先越过这个落盘点，否则
    /// 远端会比本机「新」。WAL 是顺序日志，对它 fsync 一次，此前的所有提交就都落盘了
    /// （已经被 checkpoint 搬进主库文件的那部分，SQLite 搬之前同步过 WAL、搬完同步过主库
    /// 文件）。
    ///
    /// 做法是另开一个句柄对 `-wal` 文件 fsync，而不是在连接上用 `synchronous=FULL` 提交：
    /// 那样 fsync 发生在连接锁里，那几十毫秒里别的线程（turn 追加消息）都得等。fsync 管的
    /// 是文件、不是句柄——SQLite 自己也靠这一点：一个进程做 checkpoint 时同步的 WAL 里就有
    /// 别的进程写的帧。
    ///
    /// 只碰 `-wal`，**绝不另开主库文件**：Unix 上进程里任何一个句柄关闭，这个进程在那个
    /// 文件上的 POSIX 锁就全部释放，SQLite 的锁就没了。`-wal` 上 SQLite 不加锁（WAL 模式
    /// 的锁在主库文件和 `-shm` 上）。连接开着的时候 `-wal` 文件一定在（清空也只是截成 0
    /// 字节），打不开就报错，不当成「没什么可同步」。
    ///
    /// 库没能进 WAL 模式时什么都不做：回滚日志模式下 `NORMAL` 的提交本身就同步了主库文件。
    ///
    /// 只有同步引擎调用它，关闭同步时没有额外的 fsync。
    pub fn flush(&self) -> Result<()> {
        let Some(wal) = &self.wal else {
            return Ok(());
        };
        // 只打开，不创建、不截断。Windows 上 fsync（`FlushFileBuffers`）要求句柄有写权限。
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(wal)
            .map_err(|e| {
                crate::StoreError::Other(format!("打不开 state.sqlite 的 WAL 文件，没法落盘: {e}"))
            })?;
        file.sync_all()?;
        Ok(())
    }

    /// `VACUUM` + `wal_checkpoint(TRUNCATE)`：`/clear` 等大批删除后回收文件体积。
    ///
    /// `secure_delete=ON` 只把【主库文件】里的删除页清零；WAL 模式下这些写入先落在
    /// `state.sqlite-wal`，被覆盖前的旧页面（含删掉的消息明文）仍留在 WAL 文件里。VACUUM
    /// 把空闲页交还文件系统后，再做一次 TRUNCATE checkpoint 把 WAL 回写并截成 0 字节，
    /// 磁盘上才真的不剩残留。有别的连接持读事务时 checkpoint 会 BUSY / 不完整——只告警，
    /// 下次 checkpoint 自然追平。必须在事务外执行。
    pub(crate) fn vacuum(&self) -> Result<()> {
        let conn = self.lock();
        conn.execute_batch("VACUUM")?;
        if let Err(e) = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)") {
            tracing::warn!(
                "state.sqlite WAL checkpoint 失败（主库已回收，WAL 残留待下次 checkpoint）: {e}"
            );
        }
        Ok(())
    }
}

/// SQLite 给这个库用的 `-wal` 文件：库文件的完整路径后面加 `-wal`。完整路径问 SQLite 要
/// ——它在打开时解析（Unix 上还会跟着符号链接走到真正的文件），自己拼的可能不是同一个。
fn wal_path(conn: &Connection, path: &Path) -> PathBuf {
    let full = match conn.path() {
        Some(full) if !full.is_empty() => PathBuf::from(full),
        _ => std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
    };
    let mut wal = full.into_os_string();
    wal.push("-wal");
    PathBuf::from(wal)
}

/// 每个连接打开时的 PRAGMA。返回库是不是在 WAL 模式下。
fn configure(conn: &Connection) -> Result<bool> {
    // busy_timeout 必须最先设：切换 journal_mode 需要独占锁，另一进程 / 连接（桌面 + CLI
    // 共用同一 agent/、测试里的第二连接）正持锁时，没有 busy handler 会立刻 SQLITE_BUSY
    // 导致打开失败（ZCode 的 migration-runner 同样先设 timeout 再跑 PRAGMA）。
    conn.pragma_update(None, "busy_timeout", 5_000)?;
    // WAL：跨连接 / 跨进程的读不被写阻塞（进程内本就共用一条连接、按互斥锁串行），
    // 追加路径只写 WAL 顺序页；崩溃一致性由 SQLite 保证。
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    let wal = mode.eq_ignore_ascii_case("wal");
    if !wal {
        tracing::warn!("state.sqlite 未能启用 WAL（journal_mode={mode}），继续使用当前模式");
    }
    // NORMAL + WAL：提交只保证写入 WAL，掉电最多丢最后几笔已提交事务但不会损坏库；
    // 对聊天历史而言是合适的折中（与旧 JSONL append+fsync 的保证相当）。
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    // `/clear` 承诺「永久删除」：删除页内容清零，而不是仅标记空闲。
    conn.pragma_update(None, "secure_delete", "ON")?;
    register_functions(conn)?;
    Ok(wal)
}

/// 连接级 Rust 标量函数。
///
/// `rclaw_lower(text)`：Unicode 小写（SQLite 内建 `lower()` 只折 ASCII，不带 ICU 的
/// bundled 构建对西里尔 / 希腊 / 带重音拉丁 / 全角字母无能为力）。`search_messages` 用它
/// 做大小写不敏感的 AND 粗筛，与调用方 Rust 侧 `str::to_lowercase` 计分口径一致。
fn register_functions(conn: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;
    conn.create_scalar_function(
        "rclaw_lower",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let text = ctx.get_raw(0).as_str_or_null()?;
            Ok(text.map(str::to_lowercase))
        },
    )?;
    conn.create_scalar_function(
        "rclaw_assistant_replayable",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            Ok(ctx
                .get_raw(0)
                .as_str()
                .is_ok_and(crate::session::assistant_row_replayable))
        },
    )?;
    Ok(())
}

/// 为 [`Db::open`] 之外自建连接的读方注册同一套连接级标量函数。
///
/// 只读连接（如 wxbot_* 工具对 `message_index.db` 的 READ_ONLY 打开）不经
/// [`Db::open`]，拿不到 [`register_functions`]——在 SQL 里用 `rclaw_lower` 前必须
/// 显式调用本函数，保证与 store 侧查询同一大小写折叠语义。
pub fn register_scalar_functions(conn: &Connection) -> Result<()> {
    register_functions(conn)
}

/// v4 → v5：删除运行用的墓碑表。
///
/// `journal_event` 是唯一事实源：光删投影行，下一轮启动折叠（游标之后的事件重放）
/// 会把 run 原样建回来。墓碑按 run_id 让折叠直接跳过被用户删掉的运行。
const SCHEMA_V5_MIGRATION: &str =
    "CREATE TABLE IF NOT EXISTS workflow_deleted (run_id TEXT PRIMARY KEY, deleted_at INTEGER NOT NULL);";

/// v6：免费网页模型（消息来源元数据 / 发送票据 / 多模型对比）。
///
/// 全部是新表（`CREATE TABLE IF NOT EXISTS`），不迁移旧数据；消息来源用侧表而不是
/// `message.meta`——后者已被 compaction boundary 占用，且非 NULL 会隐藏 UI 回放。
const SCHEMA_V6: &str = r#"
CREATE TABLE IF NOT EXISTS message_meta (
  message_id INTEGER PRIMARY KEY,
  session_id INTEGER NOT NULL REFERENCES session(id) ON DELETE CASCADE,
  source     TEXT    NOT NULL,
  turn_kind  TEXT    NOT NULL,
  summary_provenance TEXT
);
CREATE INDEX IF NOT EXISTS message_meta_session_idx ON message_meta(session_id, message_id);

CREATE TABLE IF NOT EXISTS pending_turns (
  send_id               TEXT PRIMARY KEY,
  record_id             INTEGER NOT NULL DEFAULT 0,
  channel               TEXT    NOT NULL,
  chat_id               TEXT    NOT NULL,
  model_id              TEXT    NOT NULL,
  selection_revision    INTEGER NOT NULL,
  credential_generation INTEGER NOT NULL,
  state                 TEXT    NOT NULL,
  created_at            INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS pending_turns_chat_idx ON pending_turns(channel, chat_id, created_at);

CREATE TABLE IF NOT EXISTS free_multi_chats (
  id TEXT PRIMARY KEY,
  title TEXT,
  created_ts INTEGER NOT NULL,
  updated_ts INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS free_multi_participants (
  id TEXT PRIMARY KEY,
  chat_id TEXT NOT NULL REFERENCES free_multi_chats(id) ON DELETE CASCADE,
  vendor TEXT NOT NULL,
  model TEXT NOT NULL,
  label TEXT NOT NULL,
  effort TEXT,
  search INTEGER NOT NULL DEFAULT 0,
  position INTEGER NOT NULL DEFAULT 0,
  created_ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS free_multi_participants_chat_idx ON free_multi_participants(chat_id, position);

CREATE TABLE IF NOT EXISTS free_multi_rounds (
  id TEXT PRIMARY KEY,
  chat_id TEXT NOT NULL REFERENCES free_multi_chats(id) ON DELETE CASCADE,
  user_text TEXT NOT NULL,
  created_ts INTEGER NOT NULL,
  state TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS free_multi_rounds_chat_idx ON free_multi_rounds(chat_id, created_ts);

CREATE TABLE IF NOT EXISTS free_multi_attempts (
  id TEXT PRIMARY KEY,
  round_id TEXT NOT NULL REFERENCES free_multi_rounds(id) ON DELETE CASCADE,
  participant_id TEXT NOT NULL,
  attempt_no INTEGER NOT NULL,
  vendor TEXT NOT NULL,
  model TEXT NOT NULL,
  label TEXT NOT NULL DEFAULT '',
  effort TEXT,
  search INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL,
  error_code TEXT,
  started_ts INTEGER,
  finished_ts INTEGER
);
CREATE INDEX IF NOT EXISTS free_multi_attempts_round_idx ON free_multi_attempts(round_id, participant_id);

-- 外发预览票据（§26.1 / §26.3）：kind=send|retry|summary。
-- send 票据首次绑定一个 round_id 后可复用于该轮的 retry；summary 票据一次性消费。
CREATE TABLE IF NOT EXISTS free_multi_previews (
  id TEXT PRIMARY KEY,
  chat_id TEXT NOT NULL REFERENCES free_multi_chats(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  round_id TEXT,
  target TEXT NOT NULL DEFAULT '',
  payload TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  created_ts INTEGER NOT NULL,
  consumed_ts INTEGER
);
CREATE INDEX IF NOT EXISTS free_multi_previews_chat_idx ON free_multi_previews(chat_id, created_ts);

CREATE TABLE IF NOT EXISTS free_multi_messages (
  id TEXT PRIMARY KEY,
  chat_id TEXT NOT NULL REFERENCES free_multi_chats(id) ON DELETE CASCADE,
  participant_id TEXT NOT NULL DEFAULT '',
  round_id TEXT NOT NULL DEFAULT '',
  attempt_id TEXT,
  role TEXT NOT NULL,
  content TEXT NOT NULL,
  status TEXT,
  error_code TEXT,
  ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS free_multi_messages_round_idx ON free_multi_messages(round_id, participant_id);

CREATE TABLE IF NOT EXISTS free_multi_summaries (
  id TEXT PRIMARY KEY,
  chat_id TEXT NOT NULL REFERENCES free_multi_chats(id) ON DELETE CASCADE,
  round_id TEXT,
  summarizer TEXT NOT NULL,
  template TEXT NOT NULL,
  content TEXT NOT NULL,
  ts INTEGER NOT NULL
);
"#;

/// v7：多模型对比的尝试冻结投影（确认时看到的实际历史，重试复用）。
const SCHEMA_V7: &str = r#"
ALTER TABLE free_multi_attempts ADD COLUMN projection_json TEXT;
"#;

/// v8：发送票据冻结**稳定账号身份**（凭据指纹）。跨进程重启后代际/版本都会重置，
/// 只有账号指纹能证明「这次发送仍是同一账号」；旧行 NULL = 无法证明，启动恢复按拒绝处理。
const SCHEMA_V8: &str = r#"
ALTER TABLE pending_turns ADD COLUMN account_fingerprint TEXT;
"#;

/// v9：发送票据冻结**附件身份摘要**（按顺序的 path+sha256 摘要）。
/// 重启重投时用它证明「这次要发的附件仍是用户确认过的那批」。
const SCHEMA_V9: &str = r#"
ALTER TABLE pending_turns ADD COLUMN attachments_digest TEXT;
"#;

/// v10：发送票据冻结**完整正文摘要**与**凭据发布身份**（凭据内容的确定性哈希，
/// 同一份持久化凭据跨重启不变、轮换/换号即变化）。跨重启只有这组哈希 + 账号指纹
/// 能证明「仍是同一次提交、同一个账号」；代际/选择版本数字在重启后会重置，
/// 不能作为跨进程判据（A02）。
const SCHEMA_V10: &str = r#"
ALTER TABLE pending_turns ADD COLUMN content_digest TEXT;
ALTER TABLE pending_turns ADD COLUMN credential_publish_id TEXT;
"#;

/// v11：发送票据冻结**完整选择身份**（canonical/effort/search JSON，R18-06）。
/// 重投时用它辨识「同 canonical 但档位/搜索变了」的选择漂移。
const SCHEMA_V11: &str = r#"
ALTER TABLE pending_turns ADD COLUMN selection_json TEXT;
"#;

// v11：发送票据冻结**完整选择身份**（canonical/effort/search JSON，R18-06）。
// 重投时用它辨识「同 canonical 但档位/搜索变了」的选择漂移。

/// v12：附件副本的**会话实例所有权**（R20-01）。
///
/// 副本目录只按 `send_id/index` 命名，容易把「同一发送路径出现在别的会话」误当授权：
/// 分叉会复制消息行、Web 拒收后用户行仍在。所有权按**会话行主键**记录，随用户行
/// 同一事务写入；查找按（会话行, send_id, idx）精确命中，分叉/删除/重建都不会继承。
const SCHEMA_V12: &str = r#"
CREATE TABLE IF NOT EXISTS attachment_owner (
  session_id INTEGER NOT NULL REFERENCES session(id) ON DELETE CASCADE,
  send_id    TEXT    NOT NULL,
  idx        INTEGER NOT NULL,
  file_name  TEXT    NOT NULL,
  sha256     TEXT    NOT NULL,
  size       INTEGER NOT NULL,
  PRIMARY KEY (session_id, send_id, idx)
);
"#;

/// v12 → v13：会话来源标记（`/compact` 的外部摘要准入）。`NULL` = 未知/本地；
/// `1` = 含 Web 来源（免费网页模型写入过本会话）；`0` 预留为「材料全可证的纯付费」。
const SCHEMA_V13_MIGRATION: &str = "ALTER TABLE session ADD COLUMN has_web_origin INTEGER;";

/// v13 → v14：来源版本（`/compact` 的来源 CAS）。每次 `has_web_origin` 写入
/// （含保持 1 的 Web 追加与同步传播）都自增；只改标记、消息水位不变时，
/// 落库事务靠它识别「摘要计划之后来源已变化」。旧库从 0 起算。
const SCHEMA_V14_MIGRATION: &str =
    "ALTER TABLE session ADD COLUMN source_version INTEGER NOT NULL DEFAULT 0;";

/// v14 → v15：侧栏项目分组（ZCode「项目/任务」形态移植）。
///
/// `project` = 用户定义的手动分组（名称 + 置顶 + 手动排序 position + 软删 deleted_at），
/// 通过同步标识跨设备匹配。`project_member` = 会话归属，成员键
/// `(channel, chat_id)`（跨端同步/同键重建后仍稳定），`record_id` 是归属提交时
/// 捕获的 session 行主键——成员只对已落库会话存在（前端待归属不落库，见
/// docs/projects-sidebar-design.md §5.8），record_id 失配的成员行由 UI 按会话
/// 真实状态回退显示、由会话删除路径兜底清理。UNIQUE 索引 = 单项目归属不变式：
/// 一个会话最多属于一个项目（拖拽/菜单移动先删旧行再插入）。
/// v16：项目工作目录（docs/projects-directory-design.md v3 §5）。`dir` 是本机
/// 绝对路径（仅配置机器生效），NULL = 纯分组项目；单列设计，多根演进另立迁移。
const SCHEMA_V16_MIGRATION: &str = r#"
ALTER TABLE project ADD COLUMN dir TEXT;
"#;

/// v16 → v17：消息模型元数据侧表——这条回复由哪个模型（provider/模型名/思考档位/
/// 是否用过联网搜索）产出。轮收尾才知道、而消息行与 `rclaw_core::Message` 本身不
/// 携带的事实；会话面板在时间标签后据此渲染模型信息。侧表同 [`SCHEMA_V6`] 的
/// `message_meta` 理由：`message.meta` 已被 compaction boundary 占用，非 NULL 会
/// 隐藏 UI 回放。
const SCHEMA_V17_MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS message_model_meta (
  message_id INTEGER PRIMARY KEY REFERENCES message(id) ON DELETE CASCADE,
  session_id INTEGER NOT NULL REFERENCES session(id) ON DELETE CASCADE,
  provider   TEXT    NOT NULL DEFAULT '',
  model      TEXT    NOT NULL,
  effort     TEXT,
  web_search INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS message_model_meta_session_idx ON message_model_meta(session_id, message_id);
"#;

/// v17 → v18：消息落库失败的「未保存」重试写入幂等账本（docs/chat-history-replay.md）。
/// 重试按提交身份去重：同一 commit_key 只写一次消息行，重试返回首次写入的 message_id。
const SCHEMA_V18_MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS persisted_commit (
  commit_key TEXT PRIMARY KEY,
  message_id INTEGER NOT NULL,
  created_at INTEGER NOT NULL
);
"#;

/// v18 → v19：内置文档浏览器与收藏夹索引（docs/document-browser-design.md）。
/// 文档索引和文件留在本机。可按名称与版本同步收藏、隐藏和删除状态。
const SCHEMA_V19_MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS document (
  doc_id         TEXT PRIMARY KEY,
  root_key       TEXT NOT NULL,
  rel_path       TEXT NOT NULL,
  name           TEXT NOT NULL,
  ext            TEXT NOT NULL DEFAULT '',
  kind           TEXT NOT NULL DEFAULT 'file',
  size           INTEGER NOT NULL DEFAULT 0,
  version        TEXT NOT NULL DEFAULT '',
  created_at     INTEGER NOT NULL,
  modified_at    INTEGER NOT NULL,
  last_viewed_at INTEGER,
  favorite       INTEGER NOT NULL DEFAULT 0,
  status         TEXT NOT NULL DEFAULT 'available',
  hidden         INTEGER NOT NULL DEFAULT 0,
  UNIQUE(root_key, rel_path)
);
CREATE INDEX IF NOT EXISTS document_active_idx ON document(status, hidden, favorite);
CREATE INDEX IF NOT EXISTS document_modified_idx ON document(modified_at DESC, doc_id);
CREATE INDEX IF NOT EXISTS document_viewed_idx ON document(last_viewed_at DESC, modified_at DESC, doc_id);
CREATE TABLE IF NOT EXISTS document_origin (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  doc_id        TEXT NOT NULL REFERENCES document(doc_id) ON DELETE CASCADE,
  origin_type   TEXT NOT NULL DEFAULT 'conversation',
  channel       TEXT NOT NULL DEFAULT '',
  chat_id       TEXT NOT NULL DEFAULT '',
  record_id     INTEGER,
  message_id    INTEGER,
  task_id       TEXT,
  primary_origin INTEGER NOT NULL DEFAULT 0,
  created_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS document_origin_doc_idx ON document_origin(doc_id);
CREATE INDEX IF NOT EXISTS document_origin_session_idx ON document_origin(channel, chat_id);
CREATE TABLE IF NOT EXISTS document_open_event (
  open_id   TEXT PRIMARY KEY,
  doc_id    TEXT NOT NULL,
  viewed_at INTEGER NOT NULL
);
"#;

/// v20 → v21：文档索引记录文件系统对象身份（同路径被外部对象替换时不继承旧
/// 文档 ID / 收藏 / 来源 / 旧链接；仅内容编辑保留身份）。
const SCHEMA_V21_MIGRATION: &str = r#"
ALTER TABLE document ADD COLUMN file_identity TEXT NOT NULL DEFAULT '';
"#;

/// v21 → v22：待重试载荷记录保存时的清空代次（全局全清代次 + 会话删除代次），
/// 写入事务内复核，防止会话清空/删除后迟到的写回把载荷重新插回私有表。
const SCHEMA_V22_MIGRATION: &str = r#"
ALTER TABLE pending_commit ADD COLUMN clear_epoch INTEGER NOT NULL DEFAULT 0;
ALTER TABLE pending_commit ADD COLUMN clear_generation INTEGER NOT NULL DEFAULT 0;
"#;

/// v22 → v23：阶段进展行保存它与聚合回复行的关系（本地消息行 id 或跨端
/// 同步 gid，落地后归一为本地行 id），供分叉只复制的对应关系与同步恢复使用。
const SCHEMA_V23_MIGRATION: &str = r#"
ALTER TABLE message_meta ADD COLUMN goal_stage_of TEXT;
"#;

/// v23 → v24：单轮用量随模型标签提交。账户计数独立于消息，分叉和同步不会重复扣算。
const SCHEMA_V24_MIGRATION: &str = r#"
ALTER TABLE message_model_meta ADD COLUMN usage TEXT;
CREATE TABLE provider_usage (
  provider TEXT NOT NULL,
  model TEXT NOT NULL,
  usage TEXT NOT NULL,
  PRIMARY KEY(provider, model)
);
"#;

/// v24 → v25：仅记录本机新交付的最新未读终局，旧历史不回填。
const SCHEMA_V25_MIGRATION: &str = r#"
CREATE TABLE local_unread (
  session_id INTEGER PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
  message_id INTEGER NOT NULL UNIQUE REFERENCES message(id) ON DELETE CASCADE
);
"#;

/// v19 → v20：未保存重试的受保护载荷表 + 幂等账本的会话/载荷身份绑定。
/// 旧文件落盘方案（agent/.pending_unsaved）可被工作区工具改写，改为状态库私有表
/// 保存原消息与提交身份；账本同时记录 channel/chat_id/session_id/role/摘要。
const SCHEMA_V20_MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS pending_commit (
  commit_key TEXT PRIMARY KEY,
  channel TEXT NOT NULL,
  chat_id TEXT NOT NULL,
  role TEXT NOT NULL,
  payload TEXT NOT NULL,
  payload_sha256 TEXT NOT NULL,
  record_id INTEGER,
  require_absent INTEGER NOT NULL DEFAULT 0,
  tail_message_id INTEGER NOT NULL DEFAULT 0,
  meta_kind TEXT,
  model_meta TEXT,
  reason TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL
);
ALTER TABLE persisted_commit ADD COLUMN channel TEXT NOT NULL DEFAULT '';
ALTER TABLE persisted_commit ADD COLUMN chat_id TEXT NOT NULL DEFAULT '';
ALTER TABLE persisted_commit ADD COLUMN session_id INTEGER;
ALTER TABLE persisted_commit ADD COLUMN role TEXT NOT NULL DEFAULT '';
ALTER TABLE persisted_commit ADD COLUMN payload_sha256 TEXT NOT NULL DEFAULT '';
ALTER TABLE document ADD COLUMN sync_blob TEXT;
ALTER TABLE document ADD COLUMN sync_channel TEXT;
ALTER TABLE document ADD COLUMN sync_chat TEXT;
ALTER TABLE document ADD COLUMN sync_path TEXT;
CREATE TABLE IF NOT EXISTS document_tombstone (
  doc_id     TEXT PRIMARY KEY,
  root_key   TEXT NOT NULL,
  rel_path   TEXT NOT NULL,
  name       TEXT NOT NULL,
  ext        TEXT NOT NULL DEFAULT '',
  version    TEXT NOT NULL DEFAULT '',
  deleted_at INTEGER NOT NULL,
  favorite   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS document_tombstone_path_idx ON document_tombstone(root_key, rel_path);
"#;

const SCHEMA_V15_MIGRATION: &str = r#"
CREATE TABLE project (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  name       TEXT    NOT NULL,
  position   INTEGER NOT NULL DEFAULT 0,
  pinned     INTEGER NOT NULL DEFAULT 0,
  deleted_at INTEGER,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE TABLE project_member (
  project_id INTEGER NOT NULL REFERENCES project(id) ON DELETE CASCADE,
  channel    TEXT    NOT NULL,
  chat_id    TEXT    NOT NULL,
  record_id  INTEGER NOT NULL,
  added_at   INTEGER NOT NULL,
  PRIMARY KEY (project_id, channel, chat_id)
);
CREATE UNIQUE INDEX project_member_chat_unique ON project_member(channel, chat_id);
"#;

/// 迁移提交前守卫（进程级，由宿主安装）：返回 false → 回滚本次迁移、启动失败。
///
/// Windows 首迁用它把「仍有旧 RClaw 进程」的复核放到**迁移事务内、提交之前**：
/// 时间点扫描通过后旧 worker 仍可能被拉起，提交前复核失败就让整个迁移回滚
///（R23 P0-01）。
pub type MigrationPreCommitGuard = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

static MIGRATION_PRE_COMMIT_GUARD: std::sync::OnceLock<
    std::sync::Mutex<Option<MigrationPreCommitGuard>>,
> = std::sync::OnceLock::new();

pub fn set_migration_pre_commit_guard(guard: Option<MigrationPreCommitGuard>) {
    let slot = MIGRATION_PRE_COMMIT_GUARD.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = guard;
}

fn migration_pre_commit_ok() -> bool {
    MIGRATION_PRE_COMMIT_GUARD
        .get()
        .and_then(|slot| {
            slot.lock()
                .ok()
                .and_then(|guard| guard.as_ref().map(|check| check()))
        })
        .unwrap_or(true)
}

/// 只读读取现库 `user_version`（不建库、不改库、不迁移）。
///
/// 首迁门禁用它判断「已有库真实处于哪个 schema」：`Ok(None)` = 文件不存在。
/// 文件存在但不是可读 SQLite 库时返回错误（调用方按 fail closed 处理）。
pub fn read_schema_version(path: &Path) -> Result<Option<i64>> {
    // 不用 `Path::exists`：它把「无法查询状态」（权限 / IO 错误）折叠成缺席，
    // 会让门禁把不可读的既有库当成全新目录（R18 P1-09）。
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(crate::StoreError::Io(error)),
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    Ok(Some(version))
}

/// 只读确认 schema v0 的库是「初始化事务从未提交」的空库：没有任何表。
///
/// v0 只可能由本程序创建文件后、建表事务提交前中断留下（没有任何正式版本写出
/// v0）；非空 v0 不能按全新安装放行（R21 P1-09）。
pub fn schema_zero_is_empty(path: &Path) -> Result<bool> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    let tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
        [],
        |row| row.get(0),
    )?;
    Ok(tables == 0)
}

/// 读取 `user_version`，高于本程序支持的版本则拒绝。
fn supported_schema_version(conn: &Connection) -> Result<i64> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        // 新版本程序写过的库不能由旧程序继续写：列 / 语义都可能变了，部分写入比拒绝更糟。
        return Err(crate::StoreError::Other(format!(
            "state.sqlite schema 版本 v{version} 高于本程序支持的 v{SCHEMA_VERSION}，请升级 RClaw"
        )));
    }
    Ok(version)
}

/// 按 `user_version` 执行迁移。v1 之后的版本在此追加 `if version < N { ... }` 分支。
fn migrate(conn: &Connection, path: &Path) -> Result<()> {
    if supported_schema_version(conn)? == SCHEMA_VERSION {
        return Ok(());
    }
    let before = supported_schema_version(conn)?;
    if (1..SCHEMA_VERSION).contains(&before) {
        // 停库一致性备份：VACUUM INTO 生成快照（WAL 下直接复制会漏数据）。
        backup_before_migration(conn, path, before)?;
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let applied = (|| -> Result<()> {
        // 拿到写锁后重读：另一进程（桌面 + CLI 共用同一 agent/）可能在我们排队等锁期间
        // 已经完成迁移，非幂等的迁移步骤（如 ALTER TABLE ADD COLUMN）不能再跑一遍。
        let version = supported_schema_version(conn)?;
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        if version < 1 {
            conn.execute_batch(SCHEMA_V1)?;
        }
        if version < 2 {
            conn.execute_batch(SCHEMA_V2_MIGRATION)?;
        }
        if version < 3 {
            conn.execute_batch(SCHEMA_V3)?;
        }
        if version < 4 {
            conn.execute_batch(SCHEMA_V4)?;
        }
        if version < 5 {
            conn.execute_batch(SCHEMA_V5_MIGRATION)?;
        }
        if version < 6 {
            conn.execute_batch(SCHEMA_V6)?;
        }
        if version < 7 {
            conn.execute_batch(SCHEMA_V7)?;
        }
        if version < 8 {
            conn.execute_batch(SCHEMA_V8)?;
        }
        if version < 9 {
            conn.execute_batch(SCHEMA_V9)?;
        }
        if version < 10 {
            conn.execute_batch(SCHEMA_V10)?;
        }
        if version < 11 {
            conn.execute_batch(SCHEMA_V11)?;
        }
        if version < 12 {
            conn.execute_batch(SCHEMA_V12)?;
        }
        if version < 13 {
            conn.execute_batch(SCHEMA_V13_MIGRATION)?;
        }
        if version < 14 {
            conn.execute_batch(SCHEMA_V14_MIGRATION)?;
        }
        if version < 15 {
            conn.execute_batch(SCHEMA_V15_MIGRATION)?;
        }
        if version < 16 {
            conn.execute_batch(SCHEMA_V16_MIGRATION)?;
        }
        if version < 17 {
            conn.execute_batch(SCHEMA_V17_MIGRATION)?;
        }
        if version < 18 {
            conn.execute_batch(SCHEMA_V18_MIGRATION)?;
        }
        if version < 19 {
            conn.execute_batch(SCHEMA_V19_MIGRATION)?;
        }
        if version < 20 {
            conn.execute_batch(SCHEMA_V20_MIGRATION)?;
        }
        if version < 21 {
            conn.execute_batch(SCHEMA_V21_MIGRATION)?;
        }
        if version < 22 {
            conn.execute_batch(SCHEMA_V22_MIGRATION)?;
        }
        if version < 23 {
            conn.execute_batch(SCHEMA_V23_MIGRATION)?;
        }
        if version < 24 {
            conn.execute_batch(SCHEMA_V24_MIGRATION)?;
        }
        if version < 25 {
            conn.execute_batch(SCHEMA_V25_MIGRATION)?;
        }

        // 提交前守卫：与最终提交只差 COMMIT 本身；失败即回滚整个迁移。
        if !migration_pre_commit_ok() {
            return Err(crate::StoreError::Other(
                "迁移提交前复核失败：停旧条件不再成立（检测到旧 RClaw 进程）".into(),
            ));
        }
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(())
    })();
    match applied {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// 迁移前一致性备份：`<db>.bak-v<version>`。
///
/// `VACUUM INTO` 生成的是单文件快照（WAL 下直接复制主库会漏掉尚未 checkpoint 的页）。
/// 生成后以只读连接做 `integrity_check` 并核对 `user_version`，验证通过才原子落位；
/// 任一步失败拒绝启动（宁可打不开，也不要带着不可回滚的库升级）。
fn backup_before_migration(conn: &Connection, path: &Path, version: i64) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let final_path = path.with_file_name(format!(
        "{}.bak-v{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("state.sqlite"),
        version
    ));
    let stamp: u64 = rand::random();
    let tmp_path = dir.join(format!(
        "{}.{stamp:016x}.tmp",
        final_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("state.sqlite.bak")
    ));
    // 先把 WAL 回写主库，VACUUM INTO 才看得到全部已提交数据。
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    let escaped = tmp_path.to_string_lossy().replace('\'', "''");
    if let Err(error) = conn.execute_batch(&format!("VACUUM INTO '{escaped}';")) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(crate::StoreError::Other(format!(
            "迁移前备份失败（VACUUM INTO {}）：{error}",
            tmp_path.display()
        )));
    }
    let verified = (|| -> Result<()> {
        let backup = Connection::open_with_flags(&tmp_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let integrity: String = backup.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if !integrity.eq_ignore_ascii_case("ok") {
            return Err(crate::StoreError::Other(format!(
                "迁移前备份完整性校验失败：{integrity}"
            )));
        }
        let backup_version: i64 = backup.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if backup_version != version {
            return Err(crate::StoreError::Other(format!(
                "迁移前备份 schema 版本不符：期望 v{version}，实际 v{backup_version}"
            )));
        }
        Ok(())
    })();
    if let Err(error) = verified {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    // Windows 的 rename 不覆盖已存在文件：先移除旧备份。
    if final_path.exists() {
        std::fs::remove_file(&final_path)?;
    }
    std::fs::rename(&tmp_path, &final_path)?;
    tracing::info!(
        backup = %final_path.display(),
        version,
        "state.sqlite 迁移前备份完成"
    );
    Ok(())
}

/// 当前 Unix 毫秒时间戳（`created_at` / `updated_at` / journal `ts`）。
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_is_idempotent_and_sets_schema_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("state.sqlite");
        let db = Db::open(&path).unwrap();
        let version: i64 = db
            .with(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let mode: String = db
            .with(|c| Ok(c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        let fk: i64 = db
            .with(|c| Ok(c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(fk, 1);

        // 第二次打开同一文件：不重建、不报错。
        let again = Db::open(&path).unwrap();
        let tables: i64 = again
            .with(|c| {
                Ok(c.query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN \
                     ('session','message','file_checkpoint','usage_anchor','journal_event','kv')",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(tables, 6);
    }

    #[test]
    fn flush_syncs_the_wal_without_taking_the_connection_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.sqlite")).unwrap();
        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES ('a', '1', 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        // 找的就是 SQLite 在用的那个 WAL 文件，刚才的提交在里面。
        let wal = db.wal.clone().expect("库在 WAL 模式下");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        // 在持锁的回调里调：它要是也去拿连接锁，这里就死锁了。
        db.with(|_| db.flush()).unwrap();
        db.flush().unwrap();
        let n: i64 = db
            .with(|c| Ok(c.query_row("SELECT count(*) FROM kv", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn transaction_rolls_back_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.sqlite")).unwrap();
        let res: Result<()> = db.transaction(|tx| {
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES ('a', '1', 0)",
                [],
            )?;
            Err(crate::StoreError::Other("boom".into()))
        });
        assert!(res.is_err());
        let n: i64 = db
            .with(|c| Ok(c.query_row("SELECT count(*) FROM kv", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(n, 0);
    }

    /// 读快照结束后（闭包 Ok / Err 两条路径）连接都回到自动提交：没有残留的打开事务，
    /// 随后的写事务照常开得起来；快照里的多条 SELECT 读到同一份数据。
    #[test]
    fn read_snapshot_leaves_no_open_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.sqlite")).unwrap();
        let (a, b): (i64, i64) = db
            .read_snapshot(|c| {
                assert!(!c.is_autocommit(), "快照内处于事务中");
                let a = c.query_row("SELECT count(*) FROM kv", [], |r| r.get(0))?;
                let b = c.query_row("SELECT count(*) FROM kv", [], |r| r.get(0))?;
                Ok((a, b))
            })
            .unwrap();
        assert_eq!((a, b), (0, 0));
        assert!(db.with(|c| Ok(c.is_autocommit())).unwrap());

        let res: Result<()> = db.read_snapshot(|_| Err(crate::StoreError::Other("boom".into())));
        assert!(res.is_err());
        assert!(
            db.with(|c| Ok(c.is_autocommit())).unwrap(),
            "Err 路径也不留事务"
        );

        db.transaction(|tx| {
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES ('a', '1', 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let n: i64 = db
            .read_snapshot(|c| Ok(c.query_row("SELECT count(*) FROM kv", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn newer_schema_version_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        {
            let db = Db::open(&path).unwrap();
            db.with(|c| {
                c.pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
                Ok(())
            })
            .unwrap();
        }
        let err = Db::open(&path).unwrap_err();
        assert!(err.to_string().contains("高于本程序支持"), "{err}");
    }

    #[test]
    fn rclaw_lower_folds_unicode_and_passes_null_through() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.sqlite")).unwrap();
        let lowered: String = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT rclaw_lower('Ärger ПРИВЕТ Ｎｇｉｎｘ')",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(lowered, "ärger привет ｎｇｉｎｘ");
        let builtin: String = db
            .with(|c| Ok(c.query_row("SELECT lower('ПРИВЕТ')", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(
            builtin, "ПРИВЕТ",
            "内建 lower() 只折 ASCII，正是需要自定义函数的原因"
        );
        let null: Option<String> = db
            .with(|c| Ok(c.query_row("SELECT rclaw_lower(NULL)", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(null, None);
    }
}

#[cfg(test)]
mod v2_migration_tests {
    use super::*;

    /// 用真实历史迁移链把空库建到指定旧版本（不使用最新 schema 回删，避免重复列）。
    fn migrate_through(conn: &Connection, target: i64) {
        let steps: &[(i64, &str)] = &[
            (1, SCHEMA_V1),
            (2, SCHEMA_V2_MIGRATION),
            (3, SCHEMA_V3),
            (4, SCHEMA_V4),
            (5, SCHEMA_V5_MIGRATION),
            (6, SCHEMA_V6),
            (7, SCHEMA_V7),
            (8, SCHEMA_V8),
            (9, SCHEMA_V9),
            (10, SCHEMA_V10),
            (11, SCHEMA_V11),
            (12, SCHEMA_V12),
            (13, SCHEMA_V13_MIGRATION),
            (14, SCHEMA_V14_MIGRATION),
            (15, SCHEMA_V15_MIGRATION),
            (16, SCHEMA_V16_MIGRATION),
            (17, SCHEMA_V17_MIGRATION),
            (18, SCHEMA_V18_MIGRATION),
            (19, SCHEMA_V19_MIGRATION),
            (20, SCHEMA_V20_MIGRATION),
            (21, SCHEMA_V21_MIGRATION),
            (22, SCHEMA_V22_MIGRATION),
            (23, SCHEMA_V23_MIGRATION),
            (24, SCHEMA_V24_MIGRATION),
        ];
        for (version, sql) in steps {
            if *version <= target {
                conn.execute_batch(sql).unwrap();
            }
        }
    }

    #[test]
    fn v24_to_v25_does_not_mark_old_replies_unread() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            migrate_through(&conn, 24);
            conn.execute_batch(
                "INSERT INTO session(channel, chat_id, created_at, updated_at)
                 VALUES ('desktop', 'old', 1, 1);
                 INSERT INTO message(session_id, role, ts, data) VALUES (1, 'assistant', 1, '{}');
                 INSERT INTO message_model_meta(message_id, session_id, model) VALUES (1, 1, 'old');
                 PRAGMA user_version = 24;",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        db.with(|conn| {
            let counts: (i64, i64) = conn.query_row(
                "SELECT (SELECT count(*) FROM message_model_meta), (SELECT count(*) FROM local_unread)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(counts, (1, 0));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn v16_to_v17_creates_message_model_meta_and_preserves_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        // 手造真实 v16 库：用各版本迁移原样建到 v16，再插消息行；重开时迁移链
        // 从 v16→v22 全部真实执行（不依赖最新 schema 回删列）。
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            migrate_through(&conn, 16);
            conn.execute(
                "INSERT INTO session(channel, chat_id, created_at, updated_at)
                 VALUES ('desktop','c1',1,1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message(session_id, role, ts, data)
                 VALUES (1, 'assistant', 1, '{}')",
                [],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 16_i64).unwrap();
            conn.execute_batch("COMMIT").unwrap();
        }
        // 重新打开：迁移回 v17，message_model_meta 可写可读，旧消息行保留。
        let db = Db::open(&path).unwrap();
        db.with(|conn| {
            let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            assert_eq!(version, SCHEMA_VERSION);
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM message", [], |r| r.get(0))?;
            assert_eq!(count, 1, "迁移不丢数据");
            conn.execute(
                "INSERT INTO message_model_meta(message_id, session_id, provider, model, effort, web_search)
                 VALUES (1, 1, 'deepseek', 'deepseek-flash', 'high', 1)",
                [],
            )?;
            let (provider, model, web_search): (String, String, i64) = conn.query_row(
                "SELECT provider, model, web_search FROM message_model_meta WHERE message_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(provider, "deepseek");
            assert_eq!(model, "deepseek-flash");
            assert_eq!(web_search, 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn v15_to_v16_adds_project_dir_and_preserves_rows() {
        // codex r2 P3-03：v15→v16 迁移（project.dir 列）保数据。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            migrate_through(&conn, 15);
            conn.execute(
                "INSERT INTO project(name, position, pinned, created_at, updated_at)                  VALUES ('P', 0, 0, 1, 1)",
                [],
            )
            .unwrap();
            let pid: i64 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO session(channel, chat_id, created_at, updated_at)                  VALUES ('desktop','c1',1,1)",
                [],
            )
            .unwrap();
            let sid: i64 = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO project_member(project_id, channel, chat_id, record_id, added_at)                  VALUES (?1,'desktop','c1',?2,1)",
                [pid, sid],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 15_i64).unwrap();
            conn.execute_batch("COMMIT").unwrap();
        }
        // 重新打开：迁移回 v16，project/member 保留，dir 归 NULL（不降格语义由
        // 读取侧处理）。
        let db = Db::open(&path).unwrap();
        db.with(|conn| {
            let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            assert_eq!(version, SCHEMA_VERSION);
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM project", [], |r| r.get(0))?;
            assert_eq!(count, 1);
            let members: i64 =
                conn.query_row("SELECT COUNT(*) FROM project_member", [], |r| r.get(0))?;
            assert_eq!(members, 1);
            let dir_none: Option<String> =
                conn.query_row("SELECT dir FROM project", [], |r| r.get(0))?;
            assert_eq!(dir_none, None, "迁移后 dir 为 NULL");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn v1_database_migrates_to_v2_with_checkpoint_anchor_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        // 手造 v1 库：建 v1 schema、插一行 checkpoint、盖 user_version=1。
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute(
                "INSERT INTO session(channel, chat_id, created_at, updated_at) VALUES ('cli','c',1,1)",
                [],
            )
            .unwrap();
            let sid: i64 = conn
                .query_row("SELECT id FROM session", [], |r| r.get(0))
                .unwrap();
            conn.execute(
                "INSERT INTO file_checkpoint(session_id, group_id, path, before, before_hash, \
                 after_hash, is_rewind) VALUES (?1, 100, 'a.txt', 'v1', 'h1', 'h2', 0)",
                [sid],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 1_i64).unwrap();
        }
        // 正常打开：迁移到 v2，旧行在、anchor 列为 NULL。
        let db = Db::open(&path).unwrap();
        db.with(|conn| {
            let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            assert_eq!(version, SCHEMA_VERSION);
            let (count, anchor): (i64, Option<i64>) = conn.query_row(
                "SELECT count(*), min(anchor_message_id) FROM file_checkpoint",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(count, 1, "迁移不丢数据");
            assert_eq!(
                anchor, None,
                "旧行 anchor 为 NULL（归属未知，不参与按消息回滚）"
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn fresh_database_creates_v2_directly() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.sqlite")).unwrap();
        db.with(|conn| {
            let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            assert_eq!(version, SCHEMA_VERSION);
            // v2 列可直接写入（先建会话行满足外键）。
            conn.execute(
                "INSERT INTO session(channel, chat_id, created_at, updated_at) VALUES ('c','k',1,1)",
                [],
            )?;
            conn.execute(
                "INSERT INTO file_checkpoint(session_id, group_id, path, is_rewind, \
                 anchor_message_id) VALUES ((SELECT id FROM session), 1, 'p', 0, 42)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    }

    /// 用真实迁移链把一个空库建到指定旧版本，并插入一条 legacy 会话行。
    fn build_legacy_db(path: &std::path::Path, version: i64) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        if version >= 1 {
            conn.execute_batch(SCHEMA_V1).unwrap();
        }
        if version >= 2 {
            conn.execute_batch(SCHEMA_V2_MIGRATION).unwrap();
        }
        if version >= 3 {
            conn.execute_batch(SCHEMA_V3).unwrap();
        }
        if version >= 4 {
            conn.execute_batch(SCHEMA_V4).unwrap();
        }
        if version >= 5 {
            conn.execute_batch(SCHEMA_V5_MIGRATION).unwrap();
        }
        if version >= 6 {
            conn.execute_batch(SCHEMA_V6).unwrap();
        }
        if version >= 7 {
            conn.execute_batch(SCHEMA_V7).unwrap();
        }
        if version >= 8 {
            conn.execute_batch(SCHEMA_V8).unwrap();
        }
        if version >= 9 {
            conn.execute_batch(SCHEMA_V9).unwrap();
        }
        if version >= 10 {
            conn.execute_batch(SCHEMA_V10).unwrap();
        }
        if version >= 11 {
            conn.execute_batch(SCHEMA_V11).unwrap();
        }
        if version >= 12 {
            conn.execute_batch(SCHEMA_V12).unwrap();
        }
        if version >= 13 {
            conn.execute_batch(SCHEMA_V13_MIGRATION).unwrap();
        }
        if version >= 14 {
            conn.execute_batch(SCHEMA_V14_MIGRATION).unwrap();
        }
        conn.execute(
            "INSERT INTO session(channel, chat_id, created_at, updated_at) \
             VALUES ('desktop', 'legacy', 1, 2)",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        conn.execute_batch("COMMIT").unwrap();
    }

    /// v13 / v14 旧库迁到 v15：legacy 会话保留、按起点生成对应 `.bak-v<N>` 备份、
    /// project/project_member 建表、外键检查干净、二次打开 no-op。
    #[test]
    fn migration_to_v15_preserves_legacy_sessions_and_backs_up() {
        for from in [13i64, 14] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.sqlite");
            build_legacy_db(&path, from);

            let db = Db::open(&path).unwrap();
            let (version, sessions, legacy, tables, fk_violations): (
                i64,
                i64,
                Option<String>,
                i64,
                i64,
            ) = db
                .with(|conn| {
                    Ok((
                        conn.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                        conn.query_row("SELECT count(*) FROM session", [], |r| r.get(0))?,
                        conn.query_row(
                            "SELECT chat_id FROM session WHERE channel='desktop'",
                            [],
                            |r| r.get(0),
                        )
                        .ok(),
                        conn.query_row(
                            "SELECT count(*) FROM sqlite_master WHERE type='table' \
                             AND name IN ('project','project_member')",
                            [],
                            |r| r.get(0),
                        )?,
                        // PRAGMA foreign_key_check 无违规时返回空集（query_row 会报
                        // NoRows），改走 pragma 表函数拿恒一行。
                        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                            r.get(0)
                        })?,
                    ))
                })
                .unwrap();
            assert_eq!(version, SCHEMA_VERSION, "from v{from}");
            assert_eq!(sessions, 1, "from v{from}: legacy 会话保留");
            assert_eq!(legacy.as_deref(), Some("legacy"), "from v{from}");
            assert_eq!(tables, 2, "from v{from}: 项目两张表已建");
            assert_eq!(fk_violations, 0, "from v{from}: 外键检查干净");
            // 备份文件按迁移起点命名（VACUUM INTO 快照）。
            let backup = dir.path().join(format!("state.sqlite.bak-v{from}"));
            assert!(
                backup.exists(),
                "from v{from}: 缺少备份 {}",
                backup.display()
            );

            // 二次打开：no-op（备份不重复生成、时间戳不变）。
            let before = std::fs::metadata(&backup).unwrap().modified().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
            let _again = Db::open(&path).unwrap();
            let after = std::fs::metadata(&backup).unwrap().modified().unwrap();
            assert_eq!(before, after, "from v{from}: 二次打开不应重写备份");

            // v15 表可用：建项目 + 成员（UNIQUE 单项目归属）。
            db.with(|conn| {
                conn.execute(
                    "INSERT INTO project(name, position, pinned, created_at, updated_at) \
                     VALUES ('p', -1, 0, 1, 1)",
                    [],
                )?;
                let pid: i64 = conn.last_insert_rowid();
                let sid: i64 =
                    conn.query_row("SELECT id FROM session WHERE chat_id='legacy'", [], |r| {
                        r.get(0)
                    })?;
                conn.execute(
                    "INSERT INTO project_member(project_id, channel, chat_id, record_id, added_at) \
                     VALUES (?1, 'desktop', 'legacy', ?2, 1)",
                    rusqlite::params![pid, sid],
                )?;
                // 同一会话第二个项目 → UNIQUE 索引拒绝（单项目归属不变式）。
                conn.execute(
                    "INSERT INTO project(name, position, pinned, created_at, updated_at) \
                     VALUES ('p2', -2, 0, 1, 1)",
                    [],
                )?;
                let dup = conn.execute(
                    "INSERT INTO project_member(project_id, channel, chat_id, record_id, added_at) \
                     VALUES (?1, 'desktop', 'legacy', ?2, 2)",
                    rusqlite::params![conn.last_insert_rowid(), sid],
                );
                assert!(dup.is_err(), "from v{from}: UNIQUE 索引应拒绝双重归属");
                Ok(())
            })
            .unwrap();
        }
    }
}
