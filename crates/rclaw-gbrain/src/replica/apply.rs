use super::*;
use rusqlite::types::Value as SqlValue;
use std::collections::BTreeSet;

#[derive(Default)]
pub struct Applied {
    pub keys: Vec<String>,
    pub deferred: Vec<String>,
    pub conflicts: Vec<String>,
}

impl Snapshot {
    /// 跨网络取件期间不持有数据库锁。只要工具或后台 worker 写过库，本轮就重读。
    pub fn apply(self, changes: Vec<Change>) -> Result<Applied> {
        self.apply_with_checkpoint(changes, None)
    }

    pub fn apply_with_checkpoint(
        mut self,
        mut changes: Vec<Change>,
        checkpoint: Option<&str>,
    ) -> Result<Applied> {
        let mut done = Applied::default();
        if changes.is_empty() && checkpoint.is_none() {
            return Ok(done);
        }
        let mut tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if tx.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))? != self.version {
            return Err(invalid("知识库发生本机写入，下一轮重新对比"));
        }
        changes.sort_by_key(|change| {
            if change.item.is_none() {
                usize::MAX - order(&change.key)
            } else {
                order(&change.key)
            }
        });
        for change in changes {
            let previous = self.items.get(&change.key);
            let sp = tx.savepoint()?;
            let (kind, key) = change
                .key
                .split_once('/')
                .ok_or_else(|| invalid("记录标识无效"))?;
            let root = key.split('/').next().unwrap_or_default();
            let result = (|| {
                if change.conflict && kind == "pages" {
                    if let Some(page) = previous.and_then(|p| p.first(kind)) {
                        preserve_page(&sp, page)?;
                    }
                }
                if matches!(kind, "media" | "synonyms") {
                    return auxiliary::apply(
                        &sp,
                        &self.store,
                        kind,
                        root,
                        change.item.as_ref(),
                        previous,
                    );
                }
                match &change.item {
                    Some(item) if matches!(kind, "vectors" | "page_vectors") => {
                        vectors::apply(&sp, &self.store, kind, root, item)
                    }
                    Some(item) => apply_group(&sp, kind, root, item, previous),
                    None => remove_group(&sp, kind, root, previous),
                }
            })();
            match result {
                Ok(()) => {
                    sp.commit()?;
                    if change.conflict {
                        done.conflicts.push(change.key.clone());
                    }
                    done.keys.push(change.key);
                }
                Err(error) => {
                    #[cfg(test)]
                    eprintln!("deferred {}: {}", change.key, error);
                    tracing::debug!("暂缓同步知识对象 {}: {}", change.key, error);
                    done.deferred.push(change.key);
                }
            }
        }
        if !done.keys.is_empty() {
            crate::kb::embedding_index::increment_index_version(&tx, "kb")?;
        }
        if let Some(token) = checkpoint {
            tx.execute(
                "INSERT INTO replica_key(kind,local_id,uid) VALUES('_sync_checkpoint',0,?1)
                ON CONFLICT(kind,local_id) DO UPDATE SET uid=excluded.uid",
                [token],
            )?;
        }
        tx.commit()?;
        if !done.keys.is_empty() {
            if let Err(error) = self.store.sweep_downloads(&mut self.conn) {
                tracing::warn!("知识库受管原件清理延期: {error}");
            }
        }
        Ok(done)
    }
}

fn preserve_page(conn: &Connection, page: &Value) -> Result<()> {
    let hash = crate::artifact::upload::compute_sha256(&serde_json::to_vec(page)?);
    let slug = format!("sync-conflicts/{}", &hash[..24]);
    conn.execute(
        "INSERT OR IGNORE INTO pages(slug,title,compiled_truth,timeline,frontmatter,page_type,compiled_truth_tokens)
        SELECT ?1,'[同步冲突] '||title,compiled_truth,timeline,frontmatter,page_type,compiled_truth_tokens FROM pages WHERE slug=?2",
        params![slug, field(page, "slug")],
    )?;
    Ok(())
}

fn remove_row(conn: &Connection, table: &str, uid: &str) -> Result<()> {
    if let Some(id) = local(conn, table, uid)? {
        if table == "kb_folders"
            && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM kb_folders WHERE parent_id=?1)",
                [id],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(invalid("子目录尚未迁移"));
        }
        vectors::remove(conn, table, id)?;
        conn.execute(&format!("DELETE FROM {table} WHERE id=?1"), [id])?;
        conn.execute(
            "DELETE FROM replica_key WHERE kind=?1 AND uid=?2",
            params![table, uid],
        )?;
    }
    Ok(())
}

fn remove_group(conn: &Connection, kind: &str, root: &str, previous: Option<&Item>) -> Result<()> {
    let Some(old) = previous else { return Ok(()) };
    if kind == "kb_libraries"
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM kb_documents WHERE library_id=?1)",
            [local(conn, kind, root)?],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(invalid("库中还有文档，暂缓清理"));
    }
    if matches!(kind, "vectors" | "page_vectors") {
        return vectors::clear(conn, kind, old);
    }
    prune(conn, old, &Item::default())?;
    if kind == "parsed" {
        conn.execute(
            "UPDATE kb_documents SET current_version_id=NULL,index_status='pending',summary='',keywords='',entity_names='',parsing_status=0,parsing_progress=0,embedding_status=0,embedding_progress=0 WHERE id=?1",
            [local(conn, "kb_documents", root)?],
        )?;
    } else if kind == "ocr" {
        conn.execute(
            "UPDATE kb_documents SET ocr_status='not_evaluated',ocr_text_coverage=0 WHERE id=?1",
            [local(conn, "kb_documents", root)?],
        )?;
    }
    Ok(())
}

fn prune(conn: &Connection, old: &Item, new: &Item) -> Result<()> {
    for spec in TABLES.iter().rev() {
        let table = spec.table;
        if let Some(rows) = old.tables.get(table) {
            let keep: BTreeSet<_> = new
                .tables
                .get(table)
                .into_iter()
                .flatten()
                .map(|row| field(row, "uid"))
                .collect();
            for row in rows {
                let uid = field(row, "uid");
                if !keep.contains(uid) {
                    remove_row(conn, table, uid)?;
                }
            }
        }
    }
    Ok(())
}

fn values(conn: &Connection, table: &str, fields: &str, row: &Value) -> Result<Vec<SqlValue>> {
    let mut args = Vec::new();
    for col in fields.split_whitespace() {
        let v = row.get(col).ok_or_else(|| invalid("知识记录缺失字段"))?;
        args.push(match v {
            Value::Null => SqlValue::Null,
            Value::String(id) if reference(table, col).is_some() => {
                let target = reference(table, col).unwrap();
                match local(conn, target, id)? {
                    Some(key) => SqlValue::Integer(key),
                    None => return Err(invalid("知识关联目标尚未到达")),
                }
            }
            Value::String(text) => SqlValue::Text(text.clone()),
            Value::Number(n) if reference(table, col).is_none() => match n.as_i64() {
                Some(i) => SqlValue::Integer(i),
                None => SqlValue::Real(n.as_f64().ok_or_else(|| invalid("非法数值"))?),
            },
            _ => return Err(invalid("知识字段类型错误")),
        });
    }
    Ok(args)
}

fn check_owner(table: &str, row: &Value, root: &str, lib: &str, group: &Item) -> Result<()> {
    let parent = match table {
        "tags" | "raw_data" | "timeline" | "chunks" => field(row, "page_id"),
        "links" => {
            return if group
                .first("pages")
                .is_some_and(|page| page["slug"] == row["from_slug"])
            {
                Ok(())
            } else {
                Err(invalid("链接归属错误"))
            }
        }
        "kb_table_rows" => {
            return if group
                .tables
                .get("kb_tables")
                .is_some_and(|rows| rows.iter().any(|t| t["uid"] == row["table_id"]))
            {
                Ok(())
            } else {
                Err(invalid("表格行归属错误"))
            }
        }
        _ if matches!(section(table), "parsed" | "ocr") => field(row, "document_id"),
        _ => field(row, "uid"),
    };
    if (table == "kb_libraries" && lib != root)
        || parent != root
        || row["library_id"].as_str().is_some_and(|id| id != lib)
    {
        return Err(invalid("知识记录归属错误"));
    }
    if table == "pages" && field(row, "slug").is_empty() {
        return Err(invalid("脑页标识不匹配"));
    }
    Ok(())
}

fn apply_group(
    conn: &Connection,
    kind: &str,
    root: &str,
    item: &Item,
    old: Option<&Item>,
) -> Result<()> {
    if !valid_id(root)
        || item
            .tables
            .keys()
            .any(|t| !TABLES.iter().any(|s| s.table == t && section(t) == kind))
    {
        return Err(invalid("未知知识记录类型"));
    }
    if kind == "kb_search_feedback" {
        let row = item.first(kind).ok_or_else(|| invalid("反馈缺失"))?;
        let lib = local(conn, "kb_libraries", &item.library)?;
        let doc = local(conn, "kb_documents", field(row, "document_id"))?;
        let node = local(conn, "kb_document_nodes", field(row, "node_id"))?;
        if !conn.query_row("SELECT EXISTS(SELECT 1 FROM kb_documents WHERE library_id=?1 AND id=?2
            AND (?3 IS NULL OR EXISTS(SELECT 1 FROM kb_document_nodes WHERE document_id=?2 AND id=?3)))",
            params![lib,doc,node],|r| r.get::<_,bool>(0))? { return Err(invalid("反馈文档不属于本库")); }
    }
    if matches!(kind, "kb_folders" | "kb_documents") {
        let row = item.first(kind).ok_or_else(|| invalid("缺少知识库对象"))?;
        let field = if kind == "kb_folders" {
            "parent_id"
        } else {
            "folder_id"
        };
        if let Some(parent) = row[field].as_str() {
            let folder =
                local(conn, "kb_folders", parent)?.ok_or_else(|| invalid("上级目录未到达"))?;
            let lib = local(conn, "kb_libraries", &item.library)?;
            if !conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM kb_folders WHERE id=?1 AND library_id=?2)",
                params![folder, lib],
                |r| r.get::<_, bool>(0),
            )? {
                return Err(invalid("目录不属于当前知识库"));
            }
            if kind == "kb_folders"
                && conn.query_row(
                    "WITH RECURSIVE ancestors(id) AS (
                SELECT ?1 UNION SELECT f.parent_id FROM kb_folders f JOIN ancestors a ON f.id=a.id WHERE f.parent_id IS NOT NULL)
                SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=?2)",
                    params![folder, local(conn, kind, root)?],
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Err(invalid("目录不能移入自身"));
            }
        }
    }
    if matches!(kind, "parsed" | "ocr") {
        let id = local(conn, "kb_documents", root)?.ok_or_else(|| invalid("文档未到达"))?;
        let hash: String = conn.query_row(
            "SELECT content_hash FROM kb_documents WHERE id=?1 AND library_id=?2",
            params![id, local(conn, "kb_libraries", &item.library)?],
            |r| r.get(0),
        )?;
        if kind == "parsed"
            && item.details["current_version_id"]
                .as_str()
                .is_some_and(|id| {
                    item.tables
                        .get("kb_document_versions")
                        .is_none_or(|rows| !rows.iter().any(|v| field(v, "uid") == id))
                })
        {
            return Err(invalid("文档当前版本不属于该解析结果"));
        }
        if hash != item.revision {
            return Err(invalid("解析结果不属于当前版本"));
        }
    } else if item.tables.get(kind).is_none_or(|rows| rows.len() != 1) {
        return Err(invalid("知识对象缺失主记录"));
    }
    if let Some(old) = old {
        if old.library != item.library && !matches!(kind, "source_artifacts" | "kb_documents") {
            return Err(invalid("不同知识库的标识冲突"));
        }
        prune(conn, old, item)?;
    }
    for spec in TABLES {
        let table = spec.table;
        let Some(rows) = item.tables.get(table) else {
            continue;
        };
        // 同一包内的自引用（章节层级、RAPTOR 父节点）先分配行号，再按层写入。
        let mut todo: Vec<_> = rows.iter().collect();
        let old_ids: BTreeSet<_> = old
            .and_then(|old| old.tables.get(table))
            .into_iter()
            .flatten()
            .map(|row| field(row, "uid"))
            .collect();
        while !todo.is_empty() {
            let count = todo.len();
            let mut later = vec![];
            for row in todo {
                check_owner(table, row, root, &item.library, item)?;
                let key = field(row, "uid");
                if !valid_id(key) {
                    return Err(invalid("知识记录标识错误"));
                }
                let mapped = local(conn, table, key)?;
                if mapped.is_some() && !old_ids.contains(key) {
                    return Err(invalid("知识记录归属冲突"));
                }
                if matches!(table, "kb_document_sections" | "kb_document_nodes") {
                    let parent = if table == "kb_document_sections" {
                        "parent_section_id"
                    } else {
                        "parent_id"
                    };
                    if let Some(id) = row[parent].as_str() {
                        if local(conn, table, id)?.is_none() {
                            later.push(row);
                            continue;
                        }
                    }
                }
                let mut data = row.clone();
                translate(conn, table, &mut data, false)?;
                // 老版本没有库级设置。缺失的列沿用本机值，新建库则用数据库默认值。
                let cols = spec
                    .columns
                    .split_whitespace()
                    .filter(|&col| table != "kb_libraries" || data.get(col).is_some())
                    .collect::<Vec<_>>();
                if table == "kb_libraries" {
                    for (key, min, max) in [
                        ("raptor_enabled", 0, 1),
                        ("rerank_enabled", 0, 1),
                        ("augmentation_enabled", 0, 1),
                        ("chunk_size", 1, 1048576),
                        ("chunk_overlap", 0, 1048576),
                        ("batch_max_documents", 1, 10000),
                        ("batch_max_chunks", 1, 100000),
                    ] {
                        if data
                            .get(key)
                            .is_some_and(|v| v.as_i64().is_none_or(|n| n < min || n > max))
                        {
                            return Err(invalid("库级设置超出范围"));
                        }
                    }
                    if data
                        .get("title_weight")
                        .is_some_and(|v| v.as_f64().is_none_or(|w| !w.is_finite()))
                        || data
                            .get("search_profile")
                            .is_some_and(|v| v.as_str().is_none_or(|s| s.len() > 256))
                    {
                        return Err(invalid("库级检索设置无效"));
                    }
                }
                let args = values(conn, table, &cols.join(" "), &data)?;
                let id = if let Some(id) = mapped {
                    if matches!(table, "chunks" | "kb_document_nodes") {
                        let prev = old
                            .and_then(|o| o.tables.get(table))
                            .and_then(|rs| rs.iter().find(|r| field(r, "uid") == key));
                        if prev.is_some_and(|p| {
                            ["chunk_text", "content", "embedding_text"]
                                .iter()
                                .any(|c| p[*c] != data[*c])
                        }) {
                            vectors::remove(conn, table, id)?;
                        }
                    }
                    if table == "kb_documents"
                        && old.and_then(|o| o.first(table)).is_some_and(|p| {
                            ["content_hash", "deleted_at", "purged_at"]
                                .iter()
                                .any(|col| p[*col] != data[*col])
                        })
                    {
                        // 撤销旧处理任务的写入资格，接收端不重新排队。
                        conn.execute(
                            "UPDATE kb_documents SET processing_run_id=?1,job_id='' WHERE id=?2",
                            params![crate::kb::jobs::new_run_id(), id],
                        )?;
                    }
                    if matches!(table, "kb_documents" | "source_artifacts")
                        && !data["purged_at"].is_null()
                    {
                        conn.execute(
                            &format!("UPDATE {table} SET storage_path='' WHERE id=?1"),
                            [id],
                        )?;
                    }
                    if table == "kb_documents"
                        && old
                            .and_then(|o| o.first(table))
                            .is_some_and(|p| p["content_hash"] != data["content_hash"])
                    {
                        conn.execute(
                            "UPDATE kb_documents SET storage_path='',original_path='',source_uri='',current_version_id=NULL,index_status='pending',parsing_status=0,embedding_status=0,embedding_progress=0,summary='',keywords='',entity_names='',ocr_status='not_evaluated',ocr_text_coverage=0 WHERE id=?1",
                            [id],
                        )?;
                    }
                    let set = cols
                        .iter()
                        .map(|c| format!("{c}=?"))
                        .collect::<Vec<_>>()
                        .join(",");
                    conn.prepare_cached(&format!("UPDATE {table} SET {set} WHERE id={id}"))?
                        .execute(rusqlite::params_from_iter(args))?;
                    id
                } else {
                    let mut names = cols.join(",");
                    let mut vars = vec!["?"; cols.len()].join(",");
                    if table == "kb_media_assets" {
                        // 媒体引用常是源机的临时路径，只保留解析出的图片说明、版面和文字。
                        names.push_str(",storage_path");
                        vars.push_str(",''");
                    }
                    conn.prepare_cached(&format!("INSERT INTO {table}({names}) VALUES({vars})"))?
                        .execute(rusqlite::params_from_iter(args))?;
                    let id = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO replica_key(kind,local_id,uid) VALUES(?1,?2,?3)",
                        params![table, id, key],
                    )?;
                    if table == "kb_source_items" {
                        conn.execute(
                            "UPDATE kb_source_items SET item_path=?1 WHERE id=?2",
                            params![format!("sync/{key}"), id],
                        )?;
                    }
                    id
                };
                if table == "kb_documents" {
                    conn.execute(
                        "UPDATE kb_documents SET document_status=CASE WHEN deleted_at IS NOT NULL THEN 'deleted' WHEN current_version_id IS NULL THEN 'synced' ELSE 'ready' END WHERE id=?1",
                        [id],
                    )?;
                }
            }
            if later.len() == count {
                return Err(invalid("文档层级关联未就绪"));
            }
            todo = later;
        }
    }
    if matches!(kind, "parsed" | "ocr") {
        let fields = if kind == "parsed" { DETAILS } else { OCR };
        let args = values(conn, kind, fields, &item.details)?;
        let set = fields
            .split_whitespace()
            .map(|c| format!("{c}=?"))
            .collect::<Vec<_>>()
            .join(",");
        let id = local(conn, "kb_documents", root)?.unwrap();
        conn.execute(
            &format!("UPDATE kb_documents SET {set} WHERE id={id}"),
            rusqlite::params_from_iter(args),
        )?;
        if kind == "parsed" {
            conn.execute(
                "UPDATE kb_documents SET index_status=CASE WHEN current_version_id IS NULL THEN 'pending' ELSE 'ready' END,parsing_status=2,parsing_progress=100,document_status=CASE WHEN deleted_at IS NULL THEN 'ready' ELSE 'deleted' END WHERE id=?1",
                [id],
            )?;
        }
    }
    Ok(())
}
