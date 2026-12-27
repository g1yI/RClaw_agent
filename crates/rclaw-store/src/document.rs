//! 内置文档浏览器索引（`docs/document-browser-design.md`）。
//!
//! `document` 保存本机文件事实、收藏和最近查看。可跨设备同步收藏、隐藏和删除状态。
//! `document_origin` 保存来源会话/任务，`document_open_event` 给打开事件去重。
//! 文件内容仍在原位置，本模块只读写元数据与文件版本（SHA-256）。

use std::io::Read;
use std::path::Path;

use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::db::{now_ms, Db};
use crate::{Result, StoreError};

/// 文档索引记录（`document` 表的一行）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentRecord {
    pub doc_id: String,
    pub root_key: String,
    pub rel_path: String,
    pub name: String,
    pub ext: String,
    /// `file`（工作区/项目目录文件）或 `sync_ref`（只读同步引用）。
    pub kind: String,
    pub size: i64,
    /// 文件版本（SHA-256 hex；大文件/不可读时为 `meta:<size>:<mtime>`）。
    pub version: String,
    pub created_at: i64,
    pub modified_at: i64,
    pub last_viewed_at: Option<i64>,
    pub favorite: bool,
    /// `available` / `missing` / `unverified`。
    pub status: String,
    pub hidden: bool,
    /// 只读同步引用：对象 blob、来源通道/会话与可核对的工作区路径。
    pub sync_blob: Option<String>,
    pub sync_channel: Option<String>,
    pub sync_chat: Option<String>,
    pub sync_path: Option<String>,
    /// 文件系统对象身份：内容编辑不变、对象被替换时变化。不可取得时返回空串。
    pub file_identity: String,
}

impl DocumentRecord {
    /// 列表和来源分次读取，按完整代次匹配，防止并发改写时串用新版本的来源。
    pub fn display_source_key(&self) -> String {
        format!(
            "document-source/{}/{}/{}/{}",
            self.doc_id, self.file_identity, self.version, self.modified_at
        )
    }
}

/// 新增来源（生成会话 / 任务 / 导出）。
#[derive(Debug, Clone)]
pub struct NewDocumentOrigin {
    pub origin_type: String,
    pub channel: String,
    pub chat_id: String,
    pub record_id: Option<i64>,
    pub message_id: Option<i64>,
    pub task_id: Option<String>,
}

impl NewDocumentOrigin {
    pub fn conversation(
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
        message_id: Option<i64>,
    ) -> Self {
        Self {
            origin_type: "conversation".to_string(),
            channel: channel.to_string(),
            chat_id: chat_id.to_string(),
            record_id,
            message_id,
            task_id: None,
        }
    }
}

/// 来源视图（附带会话标题/归档/存在性，供列表展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentOriginView {
    pub origin_type: String,
    pub channel: String,
    pub chat_id: String,
    pub record_id: Option<i64>,
    pub message_id: Option<i64>,
    pub task_id: Option<String>,
    pub primary: bool,
    pub session_exists: bool,
    pub session_archived: bool,
    pub session_title: Option<String>,
}

/// 可信保存对既有索引行的更新结果（codex R7 #45）：区分「该路径没有索引行」
/// （桌面端不得为它登记无法解析的对账条目——对账回放要求存在匹配的既有前驱
/// 记录，普通未索引文件的保存条目会在每次列表请求时被空转处理）与「有记录但
/// 身份/状态失配被拒」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustedExistingUpdate {
    /// 既有可用记录已按新身份刷新。
    Updated,
    /// 该路径没有任何索引行（从未登记 / 删除后重建）：不是「更新失败」。
    NoIndexRow,
    /// 有既有记录但写前身份失配或记录处于 missing 状态：可信更新被拒。
    Rejected,
}

/// 编辑信任的 kv 键（codex R7 #44 / R8 #17/#43）：文档编辑权限此前只从
/// document_origin 行推导，清空会话解除来源关联后会永久禁用先前可信交付物的
/// 编辑。编辑信任单独持久化（kv，不随会话删除 / 全清清理），并且按文档代次
/// `doc_id` 建键（R8 #17：按 root_key + rel_path 建键会让退役可信文档后被
/// 启发式发现的无关替换文件继承编辑权限）。文档被外部替换时分配新 doc_id，
/// 旧信任不会迁移；只有可信原地更新（同一 doc_id）或已核验来源才授予信任。
const EDIT_TRUST_KEY_PREFIX: &str = "document-edit-trust/";

fn edit_trust_key(doc_id: &str) -> String {
    format!("{EDIT_TRUST_KEY_PREFIX}{doc_id}")
}

/// 在事务内写入持久编辑信任（可信写入/可信保存/已核验来源路径调用）。
fn set_edit_trust_tx(tx: &rusqlite::Transaction<'_>, doc_id: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![edit_trust_key(doc_id), now_ms().to_string(), now_ms()],
    )?;
    Ok(())
}

/// 既有文档是否已有可信来源或持久编辑信任（codex R9 #23/#24）。
fn document_is_trusted_tx(tx: &rusqlite::Transaction<'_>, doc_id: &str) -> Result<bool> {
    let origins: i64 = tx.query_row(
        "SELECT count(*) FROM document_origin WHERE doc_id = ?1",
        params![doc_id],
        |row| row.get(0),
    )?;
    if origins > 0 {
        return Ok(true);
    }
    let trusted: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM kv WHERE key = ?1",
            params![edit_trust_key(doc_id)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(trusted.is_some())
}

/// 文档列表快照的变更修订号（codex R8 #44）：同一连接内的写入不会推进
/// `PRAGMA data_version`，且按行数/时间戳相加的指纹会互相抵消；任何改动
/// 列表成员/排序/展示字段的 DocumentStore 事务都递增这个 kv 修订号。
pub const DOCUMENT_LIST_REVISION_KV: &str = "document-list-revision";

pub fn bump_list_revision(conn: &rusqlite::Connection) -> Result<()> {
    let updated = conn.execute(
        "UPDATE kv SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT), updated_at = ?2 \
         WHERE key = ?1",
        params![DOCUMENT_LIST_REVISION_KV, now_ms()],
    )?;
    if updated == 0 {
        conn.execute(
            "INSERT INTO kv(key, value, updated_at) VALUES (?1, '1', ?2)",
            params![DOCUMENT_LIST_REVISION_KV, now_ms()],
        )?;
    }
    Ok(())
}

/// 文档索引存储。
#[derive(Debug, Clone)]
pub struct DocumentStore {
    db: Db,
}

/// 文件系统对象身份：内容编辑不变、对象被替换时变化。不可取得时返回空串
/// （Windows 打开被共享冲突暂时拒绝时也返回空串——调用方必须按「无法核对、
/// 稍后重试」处理，不能换用另一套身份表示把同一文件误判成被替换）。
pub fn file_object_identity(full: &Path) -> String {
    let Ok(meta) = std::fs::symlink_metadata(full) else {
        return String::new();
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return String::new();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", meta.dev(), meta.ino())
    }
    #[cfg(windows)]
    {
        if let Ok(file) = std::fs::File::open(full) {
            return file_object_identity_from_handle(&file);
        }
        String::new()
    }
    #[cfg(not(any(unix, windows)))]
    {
        String::new()
    }
}

/// 已打开句柄的对象身份（Unix dev:ino；Windows volume:file_index）。
pub fn file_object_identity_from_handle(file: &std::fs::File) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = file.metadata() else {
            return String::new();
        };
        if !meta.is_file() {
            return String::new();
        }
        format!("{}:{}", meta.dev(), meta.ino())
    }
    #[cfg(windows)]
    {
        // 复用 bots::nt 的句柄身份查询（同 volume_serial:file_index 口径），
        // 避免同 crate 内重复声明同一 Win32 符号。
        use std::os::windows::io::AsRawHandle;
        crate::bots::nt::handle_object_identity(file.as_raw_handle() as isize)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        String::new()
    }
}

/// 目录对象身份（用于把 staging/rename 绑定到可信目录；不可取得返回空串）。
pub fn directory_object_identity(path: &Path) -> String {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return String::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return String::new();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", meta.dev(), meta.ino())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        use std::os::windows::io::FromRawHandle as _;
        extern "system" {
            fn CreateFileW(
                name: *const u16,
                access: u32,
                share: u32,
                security: *mut core::ffi::c_void,
                disposition: u32,
                flags: u32,
                template: *mut core::ffi::c_void,
            ) -> *mut core::ffi::c_void;
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0x8000_0000,
                0x0000_0007,
                std::ptr::null_mut(),
                3,
                0x0200_0000 | 0x0020_0000,
                std::ptr::null_mut(),
            )
        };
        if handle == (-1isize) as *mut core::ffi::c_void {
            return String::new();
        }
        let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
        file_object_identity_from_handle(&file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        String::new()
    }
}

/// 通用 SHA-256 hex（未保存重试载荷摘要等复用）。
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 稳定文档 ID：root_key + 相对路径的 SHA-256 前 12 字节 hex。
pub fn document_id(root_key: &str, rel_path: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(root_key.as_bytes());
    hasher.update([0u8]);
    hasher.update(rel_path.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 文件版本与事实：流式 SHA-256（`version`）+ 字节数 + 修改时间（UTC 毫秒）。
/// 非普通文件/读失败返回错误；调用方负责先做路径与链接守卫。
pub fn file_version_and_facts(full: &Path) -> Result<(String, i64, i64)> {
    let meta = std::fs::symlink_metadata(full)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(StoreError::Other("文档路径不是普通文件".into()));
    }
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let mut file = std::fs::File::open(full)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total: i64 = 0;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as i64);
        hasher.update(&buffer[..read]);
    }
    let version = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((version, total, modified_ms))
}

impl DocumentStore {
    pub fn new(db: Db) -> Self {
        DocumentStore { db }
    }

    pub fn db(&self) -> Db {
        self.db.clone()
    }

    pub fn find_by_path(&self, root_key: &str, rel_path: &str) -> Result<Option<DocumentRecord>> {
        self.db.with(|conn| {
            conn.query_row(
                &format!(
                    "{DOCUMENT_SELECT} WHERE root_key = ?1 AND rel_path = ?2 \
                     ORDER BY CASE status WHEN 'available' THEN 0 WHEN 'unverified' THEN 1 ELSE 2 END, \
                     created_at DESC LIMIT 1"
                ),
                params![root_key, rel_path],
                row_to_document,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    /// 记录一份被删除文件的墓碑（旧链接不再指向同路径后来出现的新文件）。
    pub fn add_tombstone(&self, record: &DocumentRecord) -> Result<()> {
        self.db.with(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO document_tombstone(doc_id, root_key, rel_path, name, ext, \
                 version, deleted_at, favorite) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    record.doc_id,
                    record.root_key,
                    record.rel_path,
                    record.name,
                    record.ext,
                    record.version,
                    now_ms(),
                    record.favorite as i64
                ],
            )?;
            bump_list_revision(conn)?;
            Ok(())
        })
    }

    pub fn tombstone_for_doc_id(&self, doc_id: &str) -> Result<Option<String>> {
        self.db.with(|conn| {
            let row: Option<String> = conn
                .query_row(
                    "SELECT name FROM document_tombstone WHERE doc_id = ?1",
                    params![doc_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(row)
        })
    }

    /// 某路径历史上是否有删除墓碑（即使同路径后来重建了新文档，旧路径链接也
    /// 必须拒绝，不能静默指向替代文件）。
    pub fn tombstone_any_for_path(&self, root_key: &str, rel_path: &str) -> Result<bool> {
        self.db.with(|conn| {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM document_tombstone WHERE root_key = ?1 AND rel_path = ?2 LIMIT 1",
                    params![root_key, rel_path],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(exists.is_some())
        })
    }

    /// 某路径是否有墓碑（且当前没有活跃记录）。扫描据此不自动复活旧登记。
    pub fn tombstone_exists_for_path(&self, root_key: &str, rel_path: &str) -> Result<bool> {
        self.db.with(|conn| {
            let active: i64 = conn.query_row(
                "SELECT count(*) FROM document WHERE root_key = ?1 AND rel_path = ?2 \
                 AND status = 'available'",
                params![root_key, rel_path],
                |row| row.get(0),
            )?;
            if active > 0 {
                return Ok(false);
            }
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM document_tombstone WHERE root_key = ?1 AND rel_path = ?2 LIMIT 1",
                    params![root_key, rel_path],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(exists.is_some())
        })
    }

    /// 只读同步引用：按「来源身份（channel/chat/path）+ blob 对象」建键；不同会话
    /// 中字节相同但来源不同的附件互不覆盖，隐藏一端不影响另一端。
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_sync_ref(
        &self,
        blob: &str,
        name: &str,
        ext: &str,
        size: i64,
        modified_at: i64,
        sync_channel: &str,
        sync_chat: &str,
        sync_path: &str,
        origin: Option<&NewDocumentOrigin>,
    ) -> Result<DocumentRecord> {
        let source_key = format!(
            "sync:{}\u{1f}{}\u{1f}{}\u{1f}{}",
            sync_channel, sync_chat, sync_path, blob
        );
        let doc_id = document_id("sync", &source_key);
        self.db.transaction(|tx| {
            tx.execute(
                "INSERT INTO document(doc_id, root_key, rel_path, name, ext, kind, size, version, \
                 created_at, modified_at, status, hidden, sync_blob, sync_channel, sync_chat, sync_path) \
                 VALUES (?1, 'sync', ?2, ?4, ?5, 'sync_ref', ?6, ?3, ?7, ?7, 'available', 0, ?3, ?8, ?9, ?10) \
                 ON CONFLICT(doc_id) DO UPDATE SET name = excluded.name, ext = excluded.ext, \
                 size = excluded.size, version = excluded.version, modified_at = excluded.modified_at, \
                 status = 'available', sync_blob = excluded.sync_blob, \
                 sync_channel = excluded.sync_channel, sync_chat = excluded.sync_chat, \
                 sync_path = excluded.sync_path",
                params![
                    doc_id,
                    source_key,
                    blob,
                    name,
                    ext,
                    size,
                    modified_at,
                    sync_channel,
                    sync_chat,
                    sync_path
                ],
            )?;
            if let Some(origin) = origin {
                insert_origin_tx(tx, &doc_id, origin)?;
            }
            bump_list_revision(tx)?;
            tx.query_row(
                &format!("{DOCUMENT_SELECT} WHERE doc_id = ?1"),
                params![doc_id],
                row_to_document,
            )
            .map_err(Into::into)
        })
    }

    pub fn get(&self, doc_id: &str) -> Result<Option<DocumentRecord>> {
        self.db.with(|conn| {
            conn.query_row(
                &format!("{DOCUMENT_SELECT} WHERE doc_id = ?1"),
                params![doc_id],
                row_to_document,
            )
            .optional()
            .map_err(Into::into)
        })
    }

    /// 记录/更新一份文件产物（按 `root_key + rel_path` 唯一，幂等）。
    /// 保留既有收藏与最近查看时间；`allow_missing_revive=false` 时，已标记
    /// `missing` 的旧登记不会因同路径后来出现的另一版本而被自动复活/指向。
    #[expect(
        clippy::too_many_arguments,
        reason = "保留既有的公开登记接口及与带身份版本一致的参数顺序"
    )]
    pub fn upsert_file(
        &self,
        root_key: &str,
        rel_path: &str,
        name: &str,
        ext: &str,
        size: i64,
        version: &str,
        modified_at: i64,
        origin: Option<&NewDocumentOrigin>,
        allow_missing_revive: bool,
    ) -> Result<DocumentRecord> {
        self.upsert_file_inner(
            root_key,
            rel_path,
            name,
            ext,
            size,
            version,
            modified_at,
            origin,
            allow_missing_revive,
            None,
            None,
            false,
        )
    }

    /// 带已验证对象身份的登记（文件工具在持锁期间捕获的写后身份）：不再重新
    /// 打开路径取值，避免并发写出后把别人的字节身份记到本 turn 名下。
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_file_with_identity(
        &self,
        root_key: &str,
        rel_path: &str,
        name: &str,
        ext: &str,
        size: i64,
        version: &str,
        modified_at: i64,
        file_identity: &str,
        origin: Option<&NewDocumentOrigin>,
        allow_missing_revive: bool,
    ) -> Result<DocumentRecord> {
        self.upsert_file_inner(
            root_key,
            rel_path,
            name,
            ext,
            size,
            version,
            modified_at,
            origin,
            allow_missing_revive,
            Some(file_identity),
            None,
            false,
        )
    }

    /// 历史来源补录专用登记（codex R10 #30/#31）：在 upsert 事务内强制既有活跃
    /// 记录的对象身份必须与本次观察身份一致（或该记录没有可用身份时拒绝绑定），
    /// 绝不在同一事务里退役旧记录并把历史来源授予同路径替换件；路径已有历史
    /// 墓碑时同样拒绝把历史来源绑定到新对象。
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_historical_file_with_identity(
        &self,
        root_key: &str,
        rel_path: &str,
        name: &str,
        ext: &str,
        size: i64,
        version: &str,
        modified_at: i64,
        file_identity: &str,
        origin: &NewDocumentOrigin,
    ) -> Result<DocumentRecord> {
        self.upsert_file_inner(
            root_key,
            rel_path,
            name,
            ext,
            size,
            version,
            modified_at,
            Some(origin),
            true,
            Some(file_identity),
            None,
            true,
        )
    }

    /// 带已验证对象身份且在同一事务内复制原文档来源的副本登记（复制失败不留下
    /// 无来源副本记录）。
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_copy_with_identity(
        &self,
        source_doc_id: &str,
        root_key: &str,
        rel_path: &str,
        name: &str,
        ext: &str,
        size: i64,
        version: &str,
        modified_at: i64,
        file_identity: &str,
        allow_missing_revive: bool,
    ) -> Result<DocumentRecord> {
        self.upsert_file_inner(
            root_key,
            rel_path,
            name,
            ext,
            size,
            version,
            modified_at,
            None,
            allow_missing_revive,
            Some(file_identity),
            Some(source_doc_id),
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_file_inner(
        &self,
        root_key: &str,
        rel_path: &str,
        name: &str,
        ext: &str,
        size: i64,
        version: &str,
        modified_at: i64,
        origin: Option<&NewDocumentOrigin>,
        allow_missing_revive: bool,
        explicit_identity: Option<&str>,
        copy_origins_from: Option<&str>,
        reject_historical_identity_conflict: bool,
    ) -> Result<DocumentRecord> {
        let base_doc_id = document_id(root_key, rel_path);
        let file_identity = if root_key == "sync" {
            String::new()
        } else if let Some(identity) = explicit_identity {
            identity.to_string()
        } else {
            file_object_identity(&Path::new(root_key).join(rel_path))
        };
        self.db.transaction(|tx| {
            // 先按 (root_key, rel_path) 取该路径现有记录（含 missing/unverified；
            // 删除重建后文档 ID 是带 nonce 的新 ID，不能只查确定性 base id 或
            // 只查 available，否则下一次 upsert 插入新 nonce ID 会撞 UNIQUE 约束）。
            let existing: Option<DocumentRecord> = tx
                .query_row(
                    &format!(
                        "{DOCUMENT_SELECT} WHERE root_key = ?1 AND rel_path = ?2                          ORDER BY CASE status WHEN 'available' THEN 0 WHEN 'unverified' THEN 1 ELSE 2 END,                          created_at DESC LIMIT 1"
                    ),
                    params![root_key, rel_path],
                    row_to_document,
                )
                .optional()?;
            let mut doc_id = existing
                .as_ref()
                .map(|record| record.doc_id.clone())
                .unwrap_or_else(|| base_doc_id.clone());
            let tombstone_path: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM document_tombstone WHERE root_key = ?1 AND rel_path = ?2 LIMIT 1",
                    params![root_key, rel_path],
                    |row| row.get(0),
                )
                .optional()?;
            let mut needs_fresh_identity = false;
            if let Some(current) = &existing {
                if current.status == "missing" {
                    if !allow_missing_revive {
                        // 已删除文件的旧登记不得自动指向原路径后来出现的另一份文件。
                        return Ok(current.clone());
                    }
                    needs_fresh_identity = true;
                } else if current.kind == "file" && !file_identity.is_empty() {
                    if current.file_identity.is_empty() {
                        // 既有可信记录缺少对象身份（codex R10 #31）：同路径 + 同内容
                        // 摘要的历史 checkpoint 证据无法区分原件与同内容替换件，
                        // 因此不再沿用原 doc_id 采纳身份；可信记录一律退役并分配
                        // 全新代次，绝不继承旧来源/编辑信任。历史来源补录更不得把
                        // 来源绑定到无法核对代次的既有记录。
                        let trusted = document_is_trusted_tx(tx, &current.doc_id)?;
                        if reject_historical_identity_conflict && origin.is_some() {
                            return Err(StoreError::Other(
                                "既有文档缺少对象身份，历史来源不能绑定到该记录".into(),
                            ));
                        }
                        if trusted {
                            needs_fresh_identity = true;
                        }
                    } else if current.file_identity != file_identity {
                        // 同路径对象被外部替换：旧身份移入墓碑，新对象分配全新 ID，
                        // 不继承收藏/来源/旧链接。历史来源补录在事务内再次拒绝把
                        // 历史来源授予活跃替换件（codex R10 #30：防 find_by_path
                        // 与 upsert 之间记录变化的历史身份约束）。
                        if reject_historical_identity_conflict
                            && origin.is_some()
                            && current.status != "missing"
                        {
                            return Err(StoreError::Other(
                                "文件对象已被替换，历史来源不能绑定到替换件".into(),
                            ));
                        }
                        needs_fresh_identity = true;
                    }
                }
            } else if tombstone_path.is_some() {
                if !allow_missing_revive {
                    return Err(StoreError::Other(
                        "文件已被删除，旧登记不自动指向同路径新文件".into(),
                    ));
                }
                if reject_historical_identity_conflict && origin.is_some() {
                    return Err(StoreError::Other(
                        "路径存在历史删除记录，历史来源不能绑定到新对象".into(),
                    ));
                }
                needs_fresh_identity = true;
            }
            if needs_fresh_identity {
                if let Some(current) = &existing {
                    tx.execute(
                        "INSERT OR REPLACE INTO document_tombstone(doc_id, root_key, rel_path, name, ext, \
                         version, deleted_at, favorite) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            current.doc_id,
                            current.root_key,
                            current.rel_path,
                            current.name,
                            current.ext,
                            current.version,
                            now_ms(),
                            current.favorite as i64
                        ],
                    )?;
                    tx.execute("DELETE FROM document WHERE doc_id = ?1", params![current.doc_id])?;
                }
                let nonce = format!(
                    "{}-{}",
                    chrono::Utc::now().timestamp_millis(),
                    rand::random::<u64>()
                );
                doc_id = document_id(root_key, &format!("{rel_path}\u{0}{nonce}"));
            }
            tx.execute(
                "INSERT INTO document(doc_id, root_key, rel_path, name, ext, kind, size, version, \
                 created_at, modified_at, status, hidden, file_identity) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'file', ?6, ?7, ?8, ?8, 'available', 0, ?9) \
                 ON CONFLICT(doc_id) DO UPDATE SET \
                 name = excluded.name, ext = excluded.ext, size = excluded.size, \
                 version = excluded.version, modified_at = excluded.modified_at, \
                 status = 'available', file_identity = excluded.file_identity",
                params![
                    doc_id,
                    root_key,
                    rel_path,
                    name,
                    ext,
                    size,
                    version,
                    modified_at,
                    file_identity
                ],
            )?;
            if let Some(origin) = origin {
                insert_origin_tx(tx, &doc_id, origin)?;
            }
            if origin.is_some() || copy_origins_from.is_some() {
                // codex R7 #44 / R8 #17/#43：有已核验来源（可信写入 / 可信保存 /
                // 历史 checkpoint 已核验来源 / 用户另存副本）的登记按本次分配的
                // doc_id 写入持久编辑信任——它不随会话删除/来源解除消失，清空
                // 会话后先前可信交付物仍可编辑。无来源的启发式发现（输出目录
                // 扫描 / 未核验历史提及）不授予信任，保持只读直到确认；同路径
                // 被外部替换时这里已分配新 doc_id，旧信任不会传承给替换件。
                set_edit_trust_tx(tx, &doc_id)?;
            }
            if let Some(source_doc_id) = copy_origins_from {
                tx.execute(
                    "INSERT INTO document_origin(doc_id, origin_type, channel, chat_id, record_id, \
                     message_id, task_id, primary_origin, created_at) \
                     SELECT ?2, origin_type, channel, chat_id, record_id, message_id, task_id, \
                     primary_origin, created_at FROM document_origin WHERE doc_id = ?1",
                    params![source_doc_id, doc_id],
                )?;
            }
            bump_list_revision(tx)?;
            tx.query_row(
                &format!("{DOCUMENT_SELECT} WHERE doc_id = ?1"),
                params![doc_id],
                row_to_document,
            )
            .map_err(Into::into)
        })
    }

    /// 追加来源（已存在重复来源则忽略；首个来源自动成为主来源）。
    pub fn add_origin(&self, doc_id: &str, origin: &NewDocumentOrigin) -> Result<()> {
        self.db.transaction(|tx| {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM document WHERE doc_id = ?1",
                    params![doc_id],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::Other(format!("文档不存在: {doc_id}")));
            }
            insert_origin_tx(tx, doc_id, origin)?;
            // codex R8 #43：已核验来源（例如历史 checkpoint 扫描确认的旧产物）
            // 通过 add_origin 确认来源时同样持久化该文档代次的编辑信任，
            // 清空会话后不会退回只读。
            set_edit_trust_tx(tx, doc_id)?;
            bump_list_revision(tx)?;
            Ok(())
        })
    }

    /// 工具回执只能补列表归属，不能写 document_origin（该表同时授予编辑、删除信任）。
    /// 同一代同一版本若有不同会话认领，记为 0；重扫顺序或删除其中一个会话都不能消除歧义。
    pub fn note_display_source(&self, record: &DocumentRecord, session_id: i64) -> Result<()> {
        self.db.transaction(|tx| {
            let changed = tx.execute(
                "INSERT INTO kv(key, value, updated_at) \
                 SELECT ?7, ?5, ?6 \
                 FROM document d WHERE doc_id = ?1 AND file_identity = ?2 AND version = ?3 AND modified_at = ?4 \
                   AND kind = 'file' AND status = 'available' AND file_identity <> '' \
                   AND EXISTS (SELECT 1 FROM session WHERE id = ?5) \
                   AND NOT EXISTS (SELECT 1 FROM document_tombstone t WHERE t.root_key = d.root_key AND t.rel_path = d.rel_path) \
                 ON CONFLICT(key) DO UPDATE SET value = '0', updated_at = excluded.updated_at \
                 WHERE kv.value <> excluded.value AND kv.value <> '0'",
                params![
                    record.doc_id, record.file_identity, record.version, record.modified_at,
                    session_id.to_string(), now_ms(), record.display_source_key()
                ],
            )?;
            if changed != 0 {
                bump_list_revision(tx)?;
            }
            Ok(())
        })
    }

    /// 只返回当前代次的展示标题和排序身份。会话行删除后自动失效，同名新会话不会接管。
    pub fn list_display_sources(
        &self,
    ) -> Result<std::collections::HashMap<String, (String, String)>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT k.key, s.id, s.channel, s.chat_id, title.value FROM document d \
                 JOIN kv k ON k.key = 'document-source/' || d.doc_id || '/' || d.file_identity || '/' || d.version || '/' || d.modified_at \
                 JOIN session s ON s.id = k.value \
                 LEFT JOIN kv title ON title.key = 'session-title/' || s.channel || '/' || s.chat_id \
                 WHERE d.kind = 'file' AND d.status = 'available' AND d.hidden = 0 \
                   AND NOT EXISTS (SELECT 1 FROM document_origin o WHERE o.doc_id = d.doc_id) \
                   AND NOT EXISTS (SELECT 1 FROM document_tombstone t WHERE t.root_key = d.root_key AND t.rel_path = d.rel_path)",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = std::collections::HashMap::new();
            let mut titles = std::collections::HashMap::new();
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(1)?;
                let channel: String = row.get(2)?;
                let chat_id: String = row.get(3)?;
                let title = match titles.entry(id) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let custom = row.get::<_, Option<String>>(4)?
                            .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
                            .filter(|value| !value.trim().is_empty());
                        let name = match custom {
                            Some(name) => name,
                            None => crate::session::first_user_title_from_conn(conn, &channel, &chat_id)?,
                        };
                        entry.insert(if name.is_empty() { "未命名会话".to_string() } else { name })
                    }
                };
                out.insert(row.get(0)?, (title.clone(), format!("{channel}:{chat_id}:{id}")));
            }
            Ok(out)
        })
    }

    /// 一次性取全部文档的来源视图（列表页批量装配，避免逐文档 N+1 查询）。
    pub fn list_all_origins(
        &self,
    ) -> Result<std::collections::HashMap<String, Vec<DocumentOriginView>>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT o.doc_id, o.origin_type, o.channel, o.chat_id, o.record_id, o.message_id, \
                 o.task_id, o.primary_origin, s.id, s.archived_at, \
                 (SELECT value FROM kv WHERE key = 'session-title/' || o.channel || '/' || o.chat_id) \
                 FROM document_origin o \
                 LEFT JOIN session s ON s.channel = o.channel AND s.chat_id = o.chat_id \
                   AND ((o.origin_type = 'export' AND o.record_id IS NOT NULL AND o.record_id = s.id) \
                     OR (o.origin_type <> 'export' AND (o.record_id IS NULL OR o.record_id = s.id))) \
                 ORDER BY o.doc_id, o.primary_origin DESC, o.created_at ASC, o.id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                let doc_id: String = row.get(0)?;
                let session_id: Option<i64> = row.get(8)?;
                let archived_at: Option<i64> = row.get(9)?;
                let title_raw: Option<String> = row.get(10)?;
                let session_title = if session_id.is_some() {
                    title_raw.and_then(|raw| serde_json::from_str::<String>(&raw).ok())
                } else {
                    None
                };
                Ok((
                    doc_id,
                    DocumentOriginView {
                        origin_type: row.get(1)?,
                        channel: row.get(2)?,
                        chat_id: row.get(3)?,
                        record_id: row.get(4)?,
                        message_id: row.get(5)?,
                        task_id: row.get(6)?,
                        primary: row.get::<_, i64>(7)? != 0,
                        session_exists: session_id.is_some(),
                        session_archived: archived_at.is_some(),
                        session_title,
                    },
                ))
            })?;
            let mut out: std::collections::HashMap<String, Vec<DocumentOriginView>> =
                std::collections::HashMap::new();
            for row in rows {
                let (doc_id, view) = row?;
                out.entry(doc_id).or_default().push(view);
            }
            Ok(out)
        })
    }

    /// 复制原件来源到副本（保留主来源标记）。
    pub fn copy_origins(&self, from_doc_id: &str, to_doc_id: &str) -> Result<()> {
        self.db.with(|conn| {
            conn.execute(
                "INSERT INTO document_origin(doc_id, origin_type, channel, chat_id, record_id, \
                 message_id, task_id, primary_origin, created_at) \
                 SELECT ?2, origin_type, channel, chat_id, record_id, message_id, task_id, \
                 primary_origin, created_at FROM document_origin WHERE doc_id = ?1",
                params![from_doc_id, to_doc_id],
            )?;
            bump_list_revision(conn)?;
            Ok(())
        })
    }

    pub fn list_origins(&self, doc_id: &str) -> Result<Vec<DocumentOriginView>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT o.origin_type, o.channel, o.chat_id, o.record_id, o.message_id, \
                 o.task_id, o.primary_origin, s.id, s.archived_at, \
                 (SELECT value FROM kv WHERE key = 'session-title/' || o.channel || '/' || o.chat_id) \
                 FROM document_origin o \
                 LEFT JOIN session s ON s.channel = o.channel AND s.chat_id = o.chat_id \
                   AND ((o.origin_type = 'export' AND o.record_id IS NOT NULL AND o.record_id = s.id) \
                     OR (o.origin_type <> 'export' AND (o.record_id IS NULL OR o.record_id = s.id))) \
                 WHERE o.doc_id = ?1 \
                 ORDER BY o.primary_origin DESC, o.created_at ASC, o.id ASC",
            )?;
            let rows = stmt.query_map(params![doc_id], |row| {
                let session_id: Option<i64> = row.get(7)?;
                let archived_at: Option<i64> = row.get(8)?;
                let title_raw: Option<String> = row.get(9)?;
                let session_title = if session_id.is_some() {
                    title_raw.and_then(|raw| serde_json::from_str::<String>(&raw).ok())
                } else {
                    None
                };
                Ok(DocumentOriginView {
                    origin_type: row.get(0)?,
                    channel: row.get(1)?,
                    chat_id: row.get(2)?,
                    record_id: row.get(3)?,
                    message_id: row.get(4)?,
                    task_id: row.get(5)?,
                    primary: row.get::<_, i64>(6)? != 0,
                    session_exists: session_id.is_some(),
                    session_archived: archived_at.is_some(),
                    session_title,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 设置明确收藏状态（幂等）。返回文档是否存在。
    pub fn set_favorite(&self, doc_id: &str, enabled: bool) -> Result<bool> {
        self.db.with(|conn| {
            let changed = conn.execute(
                "UPDATE document SET favorite = ?2 WHERE doc_id = ?1",
                params![doc_id, enabled as i64],
            )?;
            if changed > 0 {
                bump_list_revision(conn)?;
            }
            Ok(changed > 0)
        })
    }

    /// 显式授予/撤销一条文档代次（doc_id）的持久编辑信任（codex R7 #44 / R8 #17）。
    /// 信任存在 kv 里，不随会话删除 / 清空会话消失。
    pub fn set_edit_trusted(&self, doc_id: &str, trusted: bool) -> Result<()> {
        self.db.with(|conn| {
            if trusted {
                conn.execute(
                    "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    params![edit_trust_key(doc_id), now_ms().to_string(), now_ms()],
                )?;
            } else {
                conn.execute(
                    "DELETE FROM kv WHERE key = ?1",
                    params![edit_trust_key(doc_id)],
                )?;
            }
            bump_list_revision(conn)?;
            Ok(())
        })
    }

    /// 文档代次（doc_id）是否持有一条独立的持久编辑信任（不随会话删除消失）。
    /// 桌面端编辑权限判定应为「有来源关联 或 本信任为真」。旧的
    /// `document-edit-trust/<root>\x1f<rel>` 路径键不再被信任（R8 #17：
    /// 按路径的信任会被同路径替换文件继承），自然失效。
    pub fn edit_trusted(&self, doc_id: &str) -> Result<bool> {
        self.db.with(|conn| {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM kv WHERE key = ?1",
                    params![edit_trust_key(doc_id)],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(exists.is_some())
        })
    }

    /// 全部持久编辑信任清单（列表页批量装配用）：返回 doc_id 列表。
    pub fn list_edit_trusted(&self) -> Result<Vec<String>> {
        self.db.with(|conn| {
            let prefix_len = EDIT_TRUST_KEY_PREFIX.len();
            let mut stmt =
                conn.prepare_cached("SELECT key FROM kv WHERE key >= ?1 AND key < ?2")?;
            let mut upper = EDIT_TRUST_KEY_PREFIX.to_string();
            // 前缀上界：把最后一个字节进一位，等价于「同前缀且更大」的上界。
            let mut bytes = upper.clone().into_bytes();
            let last = bytes.last_mut().expect("前缀非空");
            *last = last
                .checked_add(1)
                .ok_or_else(|| StoreError::Other("document-edit-trust 前缀上界溢出".into()))?;
            upper = String::from_utf8(bytes).map_err(|_| {
                StoreError::Other("document-edit-trust 前缀上界不是合法 UTF-8".into())
            })?;
            let rows = stmt.query_map(params![EDIT_TRUST_KEY_PREFIX, upper], |row| {
                let key: String = row.get(0)?;
                Ok(key[prefix_len..].to_string())
            })?;
            let mut out = Vec::new();
            for row in rows {
                let doc_id = row?;
                // 旧版路径键含 0x1f 分隔符，已被 R8 #17 废弃，不参与授权。
                if !doc_id.is_empty() && !doc_id.contains('\u{1f}') {
                    out.push(doc_id);
                }
            }
            Ok(out)
        })
    }

    /// 记录一次打开（按 `open_id` 去重；`last_viewed_at` 只增不减，迟到回调不倒退）。
    /// 返回是否首次记录该打开事件。
    pub fn record_view(&self, doc_id: &str, open_id: &str, at_ms: i64) -> Result<bool> {
        let at_ms = if at_ms > 0 { at_ms } else { now_ms() };
        self.db.transaction(|tx| {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM document WHERE doc_id = ?1",
                    params![doc_id],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::Other(format!("文档不存在: {doc_id}")));
            }
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO document_open_event(open_id, doc_id, viewed_at) \
                 VALUES (?1, ?2, ?3)",
                params![open_id, doc_id, at_ms],
            )?;
            if inserted > 0 {
                tx.execute(
                    "UPDATE document SET last_viewed_at = \
                     CASE WHEN last_viewed_at IS NULL OR last_viewed_at < ?2 THEN ?2 \
                     ELSE last_viewed_at END WHERE doc_id = ?1",
                    params![doc_id, at_ms],
                )?;
                bump_list_revision(tx)?;
            }
            Ok(inserted > 0)
        })
    }

    pub fn update_facts(
        &self,
        doc_id: &str,
        size: i64,
        version: &str,
        modified_at: i64,
        observed_identity: &str,
    ) -> Result<bool> {
        self.db.with(|conn| {
            let changed = conn.execute(
                "UPDATE document SET size = ?2, version = ?3, modified_at = ?4,                  file_identity = CASE WHEN ?5 = '' THEN file_identity ELSE ?5 END,                  status = 'available' WHERE doc_id = ?1",
                params![doc_id, size, version, modified_at, observed_identity],
            )?;
            if changed > 0 {
                bump_list_revision(conn)?;
            }
            Ok(changed > 0)
        })
    }

    /// 可信保存路径（内置阅读器/任务窗/文件工具）刷新既有文档记录：同路径既有
    /// 可用记录且写前对象身份确为该记录身份时，保留文档 ID/收藏/查看历史/来源并
    /// 刷新文件事实与对象身份。缺失记录（删除后重建）或写前身份不匹配一律返回
    /// false，由调用方分配全新身份，绝不复活已删除文档的 ID/收藏/来源。
    #[allow(clippy::too_many_arguments)]
    pub fn update_trusted_existing(
        &self,
        root_key: &str,
        rel_path: &str,
        size: i64,
        version: &str,
        modified_at: i64,
        previous_identity: &str,
        new_identity: &str,
        origin: Option<&NewDocumentOrigin>,
    ) -> Result<bool> {
        Ok(self.update_trusted_existing_outcome(
            root_key,
            rel_path,
            size,
            version,
            modified_at,
            previous_identity,
            new_identity,
            origin,
        )? == TrustedExistingUpdate::Updated)
    }

    /// [`Self::update_trusted_existing`] 的细分结果版（codex R7 #45）：区分
    /// 「该路径没有索引行」（桌面端不得为它登记永远无法解析的对账条目——
    /// 对账回放要求存在匹配的既有前驱记录）与「有既有记录但被拒」。
    #[allow(clippy::too_many_arguments)]
    pub fn update_trusted_existing_outcome(
        &self,
        root_key: &str,
        rel_path: &str,
        size: i64,
        version: &str,
        modified_at: i64,
        previous_identity: &str,
        new_identity: &str,
        origin: Option<&NewDocumentOrigin>,
    ) -> Result<TrustedExistingUpdate> {
        if previous_identity.trim().is_empty() {
            return Ok(TrustedExistingUpdate::Rejected);
        }
        let full = Path::new(root_key).join(rel_path);
        let identity = if new_identity.trim().is_empty() {
            file_object_identity(&full)
        } else {
            new_identity.to_string()
        };
        if identity.trim().is_empty() {
            return Ok(TrustedExistingUpdate::Rejected);
        }
        self.db.transaction(|tx| {
            let existing: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT doc_id, status, file_identity FROM document \
                     WHERE root_key = ?1 AND rel_path = ?2 AND kind = 'file' \
                     ORDER BY CASE status WHEN 'available' THEN 0 WHEN 'unverified' THEN 1 ELSE 2 END, \
                     created_at DESC LIMIT 1",
                    params![root_key, rel_path],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((doc_id, status, current_identity)) = existing else {
                // 索引行不存在（未登记 / 删除后重建）：不是「既有记录更新失败」。
                return Ok(TrustedExistingUpdate::NoIndexRow);
            };
            if status == "missing" || current_identity != previous_identity {
                return Ok(TrustedExistingUpdate::Rejected);
            }
            // codex R9 #24：保存/身份转换不得凭保存动作新增编辑信任——只保留
            // 该文档代次保存前已有的信任态（来源或持久信任）；未知来源文档即使
            // 经聊天卡保存成功也不会获得可写信任并据此物理删除源文件。
            let was_trusted = document_is_trusted_tx(tx, &doc_id)?;
            tx.execute(
                "UPDATE document SET name = ?6, size = ?2, version = ?3, modified_at = ?4, \
                 status = 'available', file_identity = ?5 WHERE doc_id = ?1",
                params![
                    doc_id,
                    size,
                    version,
                    modified_at,
                    identity,
                    Path::new(rel_path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| rel_path.to_string())
                ],
            )?;
            if let Some(origin) = origin {
                insert_origin_tx(tx, &doc_id, origin)?;
            }
            if was_trusted {
                set_edit_trust_tx(tx, &doc_id)?;
            }
            bump_list_revision(tx)?;
            Ok(TrustedExistingUpdate::Updated)
        })
    }

    /// 条件更新文件事实：只有数据库里的对象身份仍等于扫描时观察到的身份才更新
    /// （可信保存已刷新身份时让路，不覆盖新记录）。
    pub fn update_facts_if_identity(
        &self,
        doc_id: &str,
        expected_identity: &str,
        observed_identity: &str,
        size: i64,
        version: &str,
        modified_at: i64,
    ) -> Result<bool> {
        if expected_identity.is_empty()
            || observed_identity.is_empty()
            || observed_identity != expected_identity
        {
            // 观测更新绝不允许替换记录中的对象身份；身份变化交给墓碑/新 ID 流程。
            return Ok(false);
        }
        self.db.with(|conn| {
            let changed = conn.execute(
                "UPDATE document SET size = ?2, version = ?3, modified_at = ?4,                  status = 'available' WHERE doc_id = ?1 AND file_identity = ?5",
                params![doc_id, size, version, modified_at, expected_identity],
            )?;
            if changed > 0 {
                bump_list_revision(conn)?;
            }
            Ok(changed > 0)
        })
    }

    /// 条件墓碑化：只有数据库仍保存着本次观察到的同一文档 ID 与对象身份时才
    /// 删除记录并写墓碑；可信保存已刷新身份/换 ID 时返回 false（绝不误删新记录）。
    pub fn tombstone_if_identity(&self, record: &DocumentRecord) -> Result<bool> {
        self.db.transaction(|tx| {
            let deleted = tx.execute(
                "DELETE FROM document WHERE doc_id = ?1 AND root_key = ?2 AND rel_path = ?3 \
                 AND file_identity = ?4",
                params![
                    record.doc_id,
                    record.root_key,
                    record.rel_path,
                    record.file_identity
                ],
            )?;
            if deleted == 0 {
                return Ok(false);
            }
            tx.execute(
                "INSERT OR REPLACE INTO document_tombstone(doc_id, root_key, rel_path, name, ext, \
                 version, deleted_at, favorite) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    record.doc_id,
                    record.root_key,
                    record.rel_path,
                    record.name,
                    record.ext,
                    record.version,
                    now_ms(),
                    record.favorite as i64
                ],
            )?;
            bump_list_revision(tx)?;
            Ok(true)
        })
    }

    /// 条件状态更新：只有数据库里的对象身份仍等于扫描观察值时改状态（避免覆盖
    /// 可信保存刚刷新的记录）。
    pub fn set_status_if_identity(
        &self,
        doc_id: &str,
        expected_identity: &str,
        status: &str,
    ) -> Result<bool> {
        self.db.with(|conn| {
            let changed = conn.execute(
                "UPDATE document SET status = ?3 WHERE doc_id = ?1 AND file_identity = ?2",
                params![doc_id, expected_identity, status],
            )?;
            if changed > 0 {
                bump_list_revision(conn)?;
            }
            Ok(changed > 0)
        })
    }

    pub fn set_status(&self, doc_id: &str, status: &str) -> Result<bool> {
        self.db.with(|conn| {
            let changed = conn.execute(
                "UPDATE document SET status = ?2 WHERE doc_id = ?1",
                params![doc_id, status],
            )?;
            if changed > 0 {
                bump_list_revision(conn)?;
            }
            Ok(changed > 0)
        })
    }

    pub fn set_hidden(&self, doc_id: &str, hidden: bool) -> Result<bool> {
        self.db.with(|conn| {
            let changed = conn.execute(
                "UPDATE document SET hidden = ?2 WHERE doc_id = ?1",
                params![doc_id, hidden as i64],
            )?;
            if changed > 0 {
                bump_list_revision(conn)?;
            }
            Ok(changed > 0)
        })
    }

    /// 删除索引行（origin 级联；不改源文件）。
    pub fn remove(&self, doc_id: &str) -> Result<bool> {
        self.db.with(|conn| {
            let changed =
                conn.execute("DELETE FROM document WHERE doc_id = ?1", params![doc_id])?;
            if changed > 0 {
                bump_list_revision(conn)?;
            }
            Ok(changed > 0)
        })
    }

    /// 全部记录（扫描维护/重扫用）：可按需包含 hidden/missing。
    /// 按主键游标分页读取登记（扫描维护逐批核对文件事实用，避免每批重扫全库）。
    pub fn list_records_page_after(
        &self,
        after_doc_id: &str,
        limit: usize,
    ) -> Result<Vec<DocumentRecord>> {
        self.db.with(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{DOCUMENT_SELECT} WHERE doc_id > ?1 ORDER BY doc_id ASC LIMIT ?2"
            ))?;
            let rows =
                stmt.query_map(params![after_doc_id, limit.max(1) as i64], row_to_document)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn list_records(
        &self,
        include_hidden: bool,
        include_missing: bool,
    ) -> Result<Vec<DocumentRecord>> {
        self.db.with(|conn| {
            let mut sql = format!("{DOCUMENT_SELECT} WHERE 1 = 1");
            if !include_hidden {
                sql.push_str(" AND hidden = 0");
            }
            if !include_missing {
                sql.push_str(" AND status = 'available'");
            }
            sql.push_str(" ORDER BY modified_at DESC, doc_id ASC");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], row_to_document)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }
}

fn insert_origin_tx(
    tx: &rusqlite::Transaction<'_>,
    doc_id: &str,
    origin: &NewDocumentOrigin,
) -> Result<()> {
    let duplicate: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM document_origin WHERE doc_id = ?1 AND origin_type = ?2 \
             AND channel = ?3 AND chat_id = ?4 \
             AND COALESCE(record_id, 0) = COALESCE(?5, 0) \
             AND COALESCE(message_id, 0) = COALESCE(?6, 0) \
             AND COALESCE(task_id, '') = COALESCE(?7, '') LIMIT 1",
            params![
                doc_id,
                origin.origin_type,
                origin.channel,
                origin.chat_id,
                origin.record_id,
                origin.message_id,
                origin.task_id
            ],
            |row| row.get(0),
        )
        .optional()?;
    if duplicate.is_some() {
        return Ok(());
    }
    let has_primary: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM document_origin WHERE doc_id = ?1 AND primary_origin = 1 LIMIT 1",
            params![doc_id],
            |row| row.get(0),
        )
        .optional()?;
    tx.execute(
        "INSERT INTO document_origin(doc_id, origin_type, channel, chat_id, record_id, \
         message_id, task_id, primary_origin, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            doc_id,
            origin.origin_type,
            origin.channel,
            origin.chat_id,
            origin.record_id,
            origin.message_id,
            origin.task_id,
            if has_primary.is_none() { 1 } else { 0 },
            now_ms()
        ],
    )?;
    Ok(())
}

const DOCUMENT_SELECT: &str = "SELECT doc_id, root_key, rel_path, name, ext, kind, size, \
    version, created_at, modified_at, last_viewed_at, favorite, status, hidden, \
     sync_blob, sync_channel, sync_chat, sync_path, file_identity FROM document";

fn row_to_document(row: &rusqlite::Row<'_>) -> rusqlite::Result<DocumentRecord> {
    Ok(DocumentRecord {
        doc_id: row.get(0)?,
        root_key: row.get(1)?,
        rel_path: row.get(2)?,
        name: row.get(3)?,
        ext: row.get(4)?,
        kind: row.get(5)?,
        size: row.get(6)?,
        version: row.get(7)?,
        created_at: row.get(8)?,
        modified_at: row.get(9)?,
        last_viewed_at: row.get(10)?,
        favorite: row.get::<_, i64>(11)? != 0,
        status: row.get(12)?,
        hidden: row.get::<_, i64>(13)? != 0,
        sync_blob: row.get(14)?,
        sync_channel: row.get(15)?,
        sync_chat: row.get(16)?,
        sync_path: row.get(17)?,
        file_identity: row.get(18)?,
    })
}
