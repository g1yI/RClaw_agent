use super::*;
use crate::artifact::upload::compute_sha256;
use std::collections::HashSet;

// 各端的 AUTOINCREMENT 行号只在本地使用，先清理失效映射。
pub(super) fn map_ids(conn: &Connection, table: &str) -> Result<()> {
    conn.execute(&format!("DELETE FROM replica_key WHERE kind=?1 AND NOT EXISTS (SELECT 1 FROM {table} WHERE id=local_id)"), [table])?;
    if table == "page_versions" {
        // 同一秒多次审核时，回滚依据版本先后顺序。按生成顺序分配可排序标识。
        let mut stmt = conn.prepare(
            "SELECT id FROM page_versions WHERE NOT EXISTS
            (SELECT 1 FROM replica_key WHERE kind='page_versions' AND local_id=id) ORDER BY id",
        )?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        for (i, row) in stmt.query_map([], |r| r.get::<_, i64>(0))?.enumerate() {
            let key = format!("{:016x}{:016x}", stamp + i as u64, rand::random::<u64>());
            conn.execute(
                "INSERT INTO replica_key(kind,local_id,uid) VALUES('page_versions',?1,?2)",
                params![row?, key],
            )?;
        }
    } else if matches!(
        table,
        "pages" | "source_artifacts" | "kb_folders" | "kb_documents"
    ) {
        // 已共享的库里两端离线导入同一文件、创建同名目录时，也要落到同一个对象。
        // 仅初次分配时使用自然键，之后的改名、移动与改版沿用已分配的 uid。
        let (field, order) = match table {
            "pages" => ("t.slug", "t.id DESC"),
            "source_artifacts" => ("t.sha256", "t.id DESC"),
            "kb_documents" => ("'doc/'||l.uid||'/'||t.content_hash", "t.deleted_at IS NULL DESC,t.id DESC"),
            _ => ("'folder/'||l.uid||'/'||COALESCE((SELECT uid FROM replica_key WHERE kind='kb_folders' AND local_id=t.parent_id),'')||'/'||t.name", "t.id"),
        };
        let join = if table.starts_with("kb_") {
            "JOIN replica_key l ON l.kind='kb_libraries' AND l.local_id=t.library_id"
        } else {
            ""
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT t.id,{field} FROM {table} t {join} WHERE NOT EXISTS
          (SELECT 1 FROM replica_key WHERE kind=?1 AND local_id=t.id) ORDER BY {order}"
        ))?;
        let mut insert =
            conn.prepare("INSERT INTO replica_key(kind,local_id,uid) VALUES(?1,?2,?3)")?;
        for r in stmt.query_map([table], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })? {
            let (id, value) = r?;
            let mut key = compute_sha256(value.as_bytes());
            if local(conn, table, &key)?.is_some() {
                key = hex::encode(rand::random::<[u8; 16]>());
            }
            insert.execute(params![table, id, key])?;
        }
    } else {
        conn.execute(
            &format!(
                "INSERT OR IGNORE INTO replica_key(kind,local_id,uid)
            SELECT ?1,id,lower(hex(randomblob(16))) FROM {table} WHERE NOT EXISTS
            (SELECT 1 FROM replica_key WHERE kind=?1 AND local_id=id)"
            ),
            [table],
        )?;
    }
    Ok(())
}

pub(super) fn scan(
    conn: &Connection,
    store: &Store,
    parts: &[String],
    libraries: &[String],
    hidden: &mut HashSet<String>,
) -> Result<BTreeMap<String, Item>> {
    let mut items = BTreeMap::new();
    let mut owners: HashMap<String, String> = HashMap::new();
    let mut tables = HashMap::new();
    let mut paths: HashMap<String, PathBuf> = HashMap::new();
    let mut visible = HashSet::new();
    let mut pages = HashMap::new();
    // 上传时没有指定库，实际归属在投影里。按投影确定范围，避免未勾选的库借默认脑页发布。
    let mut artifact_libs: HashMap<String, Vec<String>> = HashMap::new();
    let mut occurrences = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT a.uid,o.uid,l.uid FROM artifact_occurrences x
        JOIN replica_key a ON a.kind='source_artifacts' AND a.local_id=x.artifact_id
        JOIN replica_key o ON o.kind='artifact_occurrences' AND o.local_id=x.id
        LEFT JOIN artifact_projections p ON p.occurrence_id=x.id AND p.projection_type='kb_document'
        LEFT JOIN kb_documents d ON p.projection_ref='kb_document:'||d.id
        LEFT JOIN replica_key l ON l.kind='kb_libraries' AND l.local_id=coalesce(x.library_id,d.library_id)",
    )?;
    for r in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })? {
        let (artifact, occ, lib) = r?;
        let lib = lib.unwrap_or_else(|| "pages".into());
        occurrences.insert(occ, lib.clone());
        artifact_libs.entry(artifact).or_default().push(lib);
    }
    for libs in artifact_libs.values_mut() {
        libs.sort();
        libs.dedup();
    }
    for spec in TABLES {
        let table = spec.table;
        let section = section(table);
        let file = matches!(table, "source_artifacts" | "kb_documents" | "files");
        let extra = if file { ",storage_path" } else { "" };
        let sql = format!(
            "SELECT t.id,{},k.uid{extra} FROM {table} t JOIN replica_key k ON k.kind=?1 AND k.local_id=t.id ORDER BY t.id",
            spec.columns.split_whitespace().map(|c| format!("t.{c}")).collect::<Vec<_>>().join(",")
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([table])?;
        let n = spec.columns.split_whitespace().count() + 1;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let key: String = r.get(n)?;
            let mut row = sql_row(r, spec.columns)?;
            encode(conn, table, spec.columns, &mut row)?;
            row["uid"] = Value::String(key.clone());
            if table == "pages" {
                pages.insert(field(&row, "slug").to_string(), key.clone());
            }
            let root = match table {
                "tags" | "raw_data" | "timeline" | "chunks" => field(&row, "page_id").to_owned(),
                "links" => pages
                    .get(field(&row, "from_slug"))
                    .cloned()
                    .unwrap_or_default(),
                "kb_table_rows" => tables
                    .get(field(&row, "table_id"))
                    .cloned()
                    .unwrap_or_default(),
                _ if section == "parsed" || section == "ocr" => {
                    field(&row, "document_id").to_owned()
                }
                _ => key.clone(),
            };
            if table == "kb_tables" {
                tables.insert(key.clone(), root.clone());
            }
            if section == table {
                hidden.insert(format!("{table}/{key}"));
            }
            let artifact = if table == "source_artifacts" {
                &key
            } else {
                field(&row, "artifact_id")
            };
            let occ = if table == "artifact_occurrences" {
                &key
            } else {
                field(&row, "occurrence_id")
            };
            let lib = if table == "kb_libraries" {
                key.clone()
            } else if let Some(lib) = row["library_id"].as_str() {
                lib.to_owned()
            } else if table == "kb_search_feedback" {
                let Some(library) = owners.get(field(&row, "document_id")) else {
                    continue;
                };
                library.clone()
            } else if let Some(lib) = owners
                .get(&root)
                .or_else(|| owners.get(field(&row, "source_id")))
                .or_else(|| owners.get(field(&row, "kb_document_id")))
            {
                lib.clone()
            } else if let Some(lib) = occurrences.get(occ) {
                lib.clone()
            } else if let Some(libs) = artifact_libs.get(artifact) {
                let Some(lib) = libs.iter().find(|l| enabled(section, l, parts, libraries)) else {
                    continue;
                };
                lib.clone()
            } else {
                "pages".into()
            };
            owners.insert(key.clone(), lib.clone());
            if !enabled(section, &lib, parts, libraries) {
                continue;
            }
            if !artifact.is_empty() && table != "source_artifacts" && !visible.contains(artifact) {
                continue;
            }
            if matches!(table, "artifact_projections")
                && field(&row, "projection_type") != "kb_document"
                && !parts.iter().any(|p| p == "pages")
            {
                continue;
            }
            if table == "source_artifacts" {
                visible.insert(key.clone());
            }
            if table == "kb_documents" {
                for (kind, cols) in [("parsed", DETAILS), ("ocr", OCR)] {
                    if !enabled(kind, &lib, parts, libraries) {
                        continue;
                    }
                    let mut details = conn.query_row(
                        &format!(
                            "SELECT id,{} FROM kb_documents WHERE id=?1",
                            cols.replace(' ', ",")
                        ),
                        [id],
                        |r| sql_row(r, cols),
                    )?;
                    encode(conn, kind, cols, &mut details)?;
                    if kind == "parsed"
                        && details["current_version_id"].is_null()
                        && field(&details, "summary").is_empty()
                        && !conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM kb_document_versions WHERE document_id=?1 UNION ALL SELECT 1 FROM kb_document_nodes WHERE document_id=?1 UNION ALL SELECT 1 FROM kb_document_summaries WHERE document_id=?1)",
                            [id],
                            |r| r.get::<_, bool>(0),
                        )?
                    {
                        continue;
                    }
                    if kind == "ocr"
                        && matches!(field(&details, "ocr_status"), "" | "none" | "not_evaluated" | "pending" | "disabled" | "not_required")
                        && !conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM kb_document_ocr_pages WHERE document_id=?1 UNION ALL SELECT 1 FROM kb_document_ocr_blocks WHERE document_id=?1)",
                            [id],
                            |r| r.get::<_, bool>(0),
                        )?
                    {
                        continue;
                    }
                    items.insert(
                        format!("{kind}/{key}"),
                        Item {
                            library: lib.clone(),
                            revision: field(&row, "content_hash").into(),
                            details,
                            ..Item::default()
                        },
                    );
                }
            }
            let item_key = format!("{section}/{root}");
            if section != table && !items.contains_key(&item_key) {
                continue;
            }
            hidden.remove(&item_key);
            let item = items.entry(item_key).or_insert_with(|| Item {
                library: lib,
                ..Item::default()
            });
            if table == "source_artifacts" {
                if let Some(libs) = artifact_libs.get(&key) {
                    item.shared_with = libs
                        .iter()
                        .filter(|l| enabled(section, l, parts, libraries))
                        .cloned()
                        .collect();
                }
            }
            if file && row["purged_at"].is_null() {
                let path: PathBuf = PathBuf::from(r.get::<_, String>(n + 1)?);
                if let Ok(path) = path.canonicalize() {
                    if path.is_file()
                        && [&store.artifacts, &store.kb].iter().any(|base| {
                            base.canonicalize().is_ok_and(|base| path.starts_with(base))
                        })
                    {
                        item.file = Some(path.clone());
                        if table == "source_artifacts" {
                            paths.insert(field(&row, "sha256").into(), path);
                        }
                    }
                }
            }
            item.tables.entry(table.into()).or_default().push(row);
        }
    }
    for (key, item) in &mut items {
        if key.starts_with("kb_documents/") && item.file.is_none() {
            item.file = item
                .digest("kb_documents")
                .and_then(|hash| paths.get(hash))
                .cloned();
        }
        for rows in item.tables.values_mut() {
            rows.sort_by(|a, b| field(a, "uid").cmp(field(b, "uid")));
        }
    }
    auxiliary::scan(conn, store, parts, libraries, &mut items)?;
    if parts.iter().any(|p| p == "vectors") {
        vectors::export(conn, store, &mut items)?;
    }
    Ok(items)
}
