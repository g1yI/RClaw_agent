//! 内嵌知识库的可移植数据视图。读写都通过 SQLite 事务，不复制运行中的数据库，
//! 不调用上传、审核、重新解析或模型接口。存储层和传输层分开。
mod apply;
mod auxiliary;
mod export;
mod model;
mod vectors;

use crate::config::Config;
use crate::error::{GBrainError, Result};
use model::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

fn field<'a>(row: &'a Value, name: &str) -> &'a str {
    row[name].as_str().unwrap_or_default()
}
fn invalid(reason: &str) -> GBrainError {
    GBrainError::InvalidInput(reason.into())
}

#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    artifacts: PathBuf,
    kb: PathBuf,
    model: String,
    dimensions: usize,
    idle: Mutex<Option<Idle>>,
}

#[derive(Debug)]
struct Idle {
    stamp: String,
    conn: Connection,
    version: i64,
    since: std::time::Instant,
}
static ACTIVE: LazyLock<Mutex<HashMap<PathBuf, Weak<Store>>>> = LazyLock::new(Default::default);

impl Store {
    pub fn new(db: &Path, dir: &Path, config: &Config) -> Self {
        Self {
            path: db.into(),
            idle: Mutex::default(),
            artifacts: config
                .artifact_storage_dir
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| dir.join("artifacts")),
            kb: config
                .kb_storage_dir
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| dir.join("kb_files")),
            model: config.embedding_model.clone(),
            dimensions: config.embedding_dimensions,
        }
    }
    pub fn register(self: &Arc<Self>, home: &Path) {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        active.retain(|_, s| s.strong_count() > 0);
        active.insert(
            home.canonicalize().unwrap_or_else(|_| home.into()),
            Arc::downgrade(self),
        );
    }
    pub fn lookup(home: &Path) -> Option<Arc<Self>> {
        ACTIVE
            .lock()
            .ok()?
            .get(&home.canonicalize().ok()?)?
            .upgrade()
    }
    fn open(&self) -> Result<Connection> {
        let conn =
            Connection::open_with_flags(&self.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.execute_batch(
            "PRAGMA busy_timeout=2500; PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS replica_key(kind TEXT NOT NULL, local_id INTEGER NOT NULL, uid TEXT NOT NULL,
            PRIMARY KEY(kind,local_id), UNIQUE(kind,uid));
             CREATE TABLE IF NOT EXISTS replica_download(path TEXT PRIMARY KEY,digest TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS replica_media(asset_id INTEGER PRIMARY KEY REFERENCES kb_media_assets(id) ON DELETE CASCADE,digest TEXT NOT NULL);",
        )?;
        Ok(conn)
    }
    pub fn libraries(&self) -> Result<Vec<(String, String)>> {
        let mut conn = self.open()?;
        let tx = conn.transaction()?;
        export::map_ids(&tx, "kb_libraries")?;
        let result = tx
            .prepare("SELECT k.uid,l.name FROM kb_libraries l JOIN replica_key k ON k.local_id=l.id AND k.kind='kb_libraries' WHERE l.deleted_at IS NULL")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        tx.commit()?;
        Ok(result)
    }
    /// 用户手动同步时同时检查原件，磁盘上的改动不会推进 SQLite 的 data_version。
    pub fn invalidate_scan(&self) {
        *self.idle.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// PRAGMA data_version 只能在同一连接上比较。保留无事务的读连接，文件系统变动定期复查。
    pub fn unchanged(&self, stamp: &str) -> bool {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.as_ref().is_some_and(|cache| {
            cache.stamp == stamp
                && cache.since.elapsed().as_secs() < 300
                && cache
                    .conn
                    .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
                    .ok()
                    == Some(cache.version)
        }) {
            return true;
        }
        *idle = None;
        false
    }
    pub fn snapshot(self: &Arc<Self>, parts: &[String], libraries: &[String]) -> Result<Snapshot> {
        let mut conn = self.open()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for spec in TABLES {
            export::map_ids(&tx, spec.table)?;
        }
        tx.commit()?;
        let version = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        let tx = conn.transaction()?;
        let mut hidden = std::collections::HashSet::new();
        let mut items = export::scan(&tx, self, parts, libraries, &mut hidden)?;
        tx.commit()?;
        // 读事务结束后核验磁盘字节，避免文件被等长覆盖却仍被视为已下载。
        let mut checked = std::collections::HashMap::new();
        for (key, item) in &mut items {
            let kind = key.split('/').next().unwrap_or_default();
            if let (Some(file), Some(digest)) = (&item.file, item.digest(kind)) {
                if !*checked
                    .entry((file.clone(), digest.to_string()))
                    .or_insert_with(|| verify(file, digest).is_ok())
                {
                    item.file = None;
                }
            }
        }
        Ok(Snapshot {
            store: self.clone(),
            conn,
            version,
            items,
            hidden,
        })
    }
}

pub struct Snapshot {
    store: Arc<Store>,
    conn: Connection,
    version: i64,
    pub items: BTreeMap<String, Item>,
    hidden: std::collections::HashSet<String>,
}

impl Snapshot {
    /// 与主库中保存的对比基线成对更新。还原旧备份或换库后不能沿用旧基线推断删除。
    pub fn checkpoint(&self) -> Result<Option<String>> {
        uid(&self.conn, "_sync_checkpoint", 0)
    }

    pub fn remember(self, stamp: String) {
        *self.store.idle.lock().unwrap_or_else(|e| e.into_inner()) = Some(Idle {
            conn: self.conn,
            version: self.version,
            stamp,
            since: std::time::Instant::now(),
        });
    }
    pub fn hidden(&self, key: &str) -> bool {
        if self.hidden.contains(key) {
            return true;
        }
        let Some((kind, rest)) = key.split_once('/') else {
            return false;
        };
        if matches!(kind, "parsed" | "ocr" | "vectors") {
            return self.hidden.contains(&format!(
                "kb_documents/{}",
                rest.split('/').next().unwrap_or_default()
            ));
        }
        false
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub library: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub revision: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
    pub tables: BTreeMap<String, Vec<Value>>,
    #[serde(skip)]
    pub file: Option<PathBuf>,
    #[serde(skip)]
    pub shared_with: Vec<String>,
}

impl Item {
    pub fn first(&self, kind: &str) -> Option<&Value> {
        self.tables.get(kind)?.first()
    }
    pub fn digest(&self, kind: &str) -> Option<&str> {
        let key = match kind {
            "source_artifacts" => "sha256",
            "kb_documents" => "content_hash",
            "files" => "checksum",
            "media" => {
                return self.details["digest"]
                    .as_str()
                    .filter(|d| d.len() == 64 && valid_id(d))
            }
            _ => return None,
        };
        let row = self.first(kind)?;
        if !row["purged_at"].is_null() {
            return None;
        }
        row[key].as_str().filter(|v| v.len() == 64 && valid_id(v))
    }
    /// 按 prune 使用的逻辑标识判断子项移除，不能仅查看整组的软删标记。
    pub fn removes_rows_from(&self, old: &Self) -> bool {
        old.tables.iter().any(|(name, rows)| {
            let remaining: std::collections::HashSet<_> = self
                .tables
                .get(name)
                .into_iter()
                .flatten()
                .map(|row| field(row, "uid"))
                .collect();
            rows.iter().any(|r| !remaining.contains(field(r, "uid")))
        })
    }

    pub fn deleted(&self) -> bool {
        self.tables
            .values()
            .flatten()
            .any(|r| !r["deleted_at"].is_null() || !r["purged_at"].is_null())
    }
}

pub struct Change {
    pub key: String,
    pub item: Option<Item>,
    pub conflict: bool,
}
pub fn enabled(kind: &str, lib: &str, parts: &[String], libraries: &[String]) -> bool {
    let has = |s: &str| parts.iter().any(|p| p == s);
    let domain_matches = match kind {
        "pages" | "page_versions" | "code_edges" | "code_edges_symbol" | "files"
        | "page_vectors" => lib == "pages",
        "kb_libraries"
        | "kb_folders"
        | "kb_documents"
        | "kb_sources"
        | "kb_source_items"
        | "parsed"
        | "ocr"
        | "vectors"
        | "media"
        | "synonyms"
        | "kb_search_eval_queries"
        | "kb_search_feedback" => lib != "pages",
        "source_artifacts"
        | "artifact_occurrences"
        | "artifact_projections"
        | "promotion_candidates"
        | "provenance_ledger"
        | "artifact_events" => true,
        _ => false,
    };
    if !domain_matches {
        return false;
    }
    let allowed = if lib == "pages" {
        has("pages")
    } else {
        has("documents") && libraries.iter().any(|l| l == "*" || l == lib)
    };
    allowed
        && match kind {
            "parsed" => has("parsed"),
            "media" => has("media") && has("parsed"),
            "synonyms" | "kb_search_eval_queries" | "kb_search_feedback" => has("research"),
            "ocr" => has("ocr"),
            "vectors" => has("parsed") && has("vectors"),
            "page_vectors" => has("vectors"),
            "promotion_candidates" | "provenance_ledger" => has("pages"),
            _ => true,
        }
}
pub fn order(key: &str) -> usize {
    let kind = key.split('/').next().unwrap_or_default();
    match kind {
        "parsed" => TABLES
            .iter()
            .position(|s| s.table == "kb_document_versions")
            .unwrap(),
        "ocr" | "vectors" | "page_vectors" | "media" | "synonyms" => TABLES.len(),
        _ => TABLES
            .iter()
            .position(|s| s.table == kind)
            .unwrap_or(usize::MAX),
    }
}

impl Store {
    pub fn compatible(&self, key: &str) -> bool {
        !key.starts_with("vectors/")
            && !key.starts_with("page_vectors/")
            && !key.starts_with("synonyms/")
            || key.ends_with(&vectors::signature(self))
    }
    /// 只回收同步器创建且仍与下载摘要一致的文件。写锁内复核所有引用，保护共享原件。
    fn sweep_downloads(&self, conn: &mut Connection) -> Result<()> {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let unused = tx
            .prepare(
                "SELECT path,digest FROM replica_download r
            WHERE NOT EXISTS(SELECT 1 FROM kb_documents WHERE storage_path=r.path)
              AND NOT EXISTS(SELECT 1 FROM source_artifacts WHERE storage_path=r.path)
              AND NOT EXISTS(SELECT 1 FROM files WHERE storage_path=r.path)
              AND NOT EXISTS(SELECT 1 FROM kb_media_assets WHERE storage_path=r.path)",
            )?
            .query_map([], |r| {
                Ok((
                    PathBuf::from(r.get::<_, String>(0)?),
                    r.get::<_, String>(1)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (path, hash) in unused {
            if path.try_exists()? {
                if hash.len() != 64
                    || !valid_id(&hash)
                    || path.file_stem() != Some(std::ffi::OsStr::new(&hash))
                    || path.canonicalize()?.parent()
                        != Some(self.artifacts.canonicalize()?.join(&hash[..2]).as_path())
                    || verify(&path, &hash).is_err()
                {
                    continue;
                }
                std::fs::remove_file(&path)?;
            }
            tx.execute(
                "DELETE FROM replica_download WHERE path=?1",
                [path.to_string_lossy()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 只把校验过的明文装到本机管理的内容仓。远端不能指定路径或改写原目录。
    pub fn install(&self, key: &str, source: &Path, hash: &str) -> Result<()> {
        if !valid_id(hash) || hash.len() != 64 {
            return Err(invalid("文件摘要无效"));
        }
        let (kind, uid) = key.split_once('/').ok_or_else(|| invalid("原件标识无效"))?;
        let col = match kind {
            "kb_documents" => "content_hash",
            "source_artifacts" => "sha256",
            "files" => "checksum",
            "media" => "(SELECT digest FROM replica_media WHERE asset_id=kb_media_assets.id)",
            _ => return Err(invalid("原件类型无效")),
        };
        let conn = self.open()?;
        let kind = if kind == "media" {
            "kb_media_assets"
        } else {
            kind
        };
        let id = local(&conn, kind, uid)?.ok_or_else(|| invalid("原件未关联"))?;
        let bucket = self.artifacts.join(&hash[..2]);
        std::fs::create_dir_all(&bucket)?;
        let base = self.artifacts.canonicalize()?;
        if bucket.canonicalize()? != base.join(&hash[..2]) {
            return Err(invalid("原件目录包含链接"));
        }
        let ext = if matches!(kind, "files" | "kb_media_assets") {
            String::new()
        } else {
            conn.query_row(
                &format!("SELECT extension FROM {kind} WHERE id=?1 AND {col}=?2"),
                params![id, hash],
                |r| r.get::<_, String>(0),
            )?
        };
        let dest =
            if !ext.is_empty() && ext.len() <= 16 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                bucket.join(format!("{hash}.{ext}"))
            } else {
                bucket.join(hash)
            };
        if dest.try_exists()? && verify(&dest, hash).is_err() {
            // 等长改写也要保留。只移动由同步器自己安装的普通文件。
            if !dest.symlink_metadata()?.is_file()
                || !conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM replica_download WHERE path=?1 AND digest=?2)",
                    params![dest.to_string_lossy(), hash],
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Err(invalid("目标原件已改变，保留本机文件"));
            }
            let backup = bucket.join(format!(
                "{}.conflict-{}",
                hash,
                hex::encode(rand::random::<[u8; 8]>())
            ));
            std::fs::rename(&dest, backup)?;
        }
        if !dest.try_exists()? {
            let tmp = bucket.join(format!(".sync-{}", hex::encode(rand::random::<[u8; 16]>())));
            let mut out = std::fs::File::create_new(&tmp)?;
            let copied = (|| -> Result<()> {
                std::io::copy(&mut std::fs::File::open(source)?, &mut out)?;
                out.sync_all()?;
                drop(out);
                verify(&tmp, hash)?;
                match std::fs::hard_link(&tmp, &dest) {
                    Ok(()) => {
                        conn.execute(
                            "INSERT OR REPLACE INTO replica_download(path,digest) VALUES(?1,?2)",
                            params![dest.to_string_lossy(), hash],
                        )?;
                        Ok(())
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
                    Err(e) => Err(e.into()),
                }
            })();
            let _ = std::fs::remove_file(tmp);
            copied?;
        }
        verify(&dest, hash)?;
        let set = if kind == "kb_documents" {
            "storage_path=?1,source_type='artifact'"
        } else {
            "storage_path=?1"
        };
        let n = conn.execute(
            &format!("UPDATE {kind} SET {set} WHERE id=?2 AND {col}=?3"),
            params![dest.to_string_lossy(), id, hash],
        )?;
        if n == 0 {
            return Err(invalid("取件期间文档已变化"));
        }
        Ok(())
    }
}

fn verify(path: &Path, hash: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    if !path.symlink_metadata()?.is_file() {
        return Err(invalid("原件不是普通文件"));
    }
    let mut h = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut h)?;
    if hex::encode(h.finalize()) != hash {
        return Err(invalid("原件摘要不符"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
