use super::*;
use crate::artifact::upload::compute_sha256;
use crate::kb::embedding_index as index;
use base64::{engine::general_purpose::STANDARD, Engine};

pub(super) fn signature(store: &Store) -> String {
    compute_sha256(format!("{}:{}", store.model, store.dimensions).as_bytes())
}

fn input_hash(row: &Value) -> String {
    compute_sha256(
        &serde_json::to_vec(&(&row["chunk_text"], &row["content"], &row["embedding_text"]))
            .unwrap(),
    )
}

pub(super) fn export(
    conn: &Connection,
    store: &Store,
    items: &mut BTreeMap<String, Item>,
) -> Result<()> {
    let mut extra = BTreeMap::new();
    let signature = signature(store);
    for (key, item) in items.iter() {
        let (kind, table, sql, root) = if let Some(root) = key.strip_prefix("pages/") {
            ("page_vectors", "chunks", "SELECT embedding FROM chunk_embeddings WHERE chunk_id=?1 AND model=?2 AND dimensions=?3", root)
        } else if let Some(root) = key.strip_prefix("parsed/") {
            (
                "vectors",
                "kb_document_nodes",
                "SELECT e.embedding FROM kb_node_embeddings e JOIN kb_embedding_indexes i
             ON i.id=e.embedding_index_id WHERE e.node_id=?1 AND e.model=?2 AND e.dimensions=?3 AND i.is_active=1",
                root,
            )
        } else {
            continue;
        };
        let Some(rows) = item.tables.get(table) else {
            continue;
        };
        let mut stmt = conn.prepare_cached(sql)?;
        let mut entries = vec![];
        for row in rows {
            let uid = field(row, "uid");
            let id = local(conn, table, uid)?;
            if let Some(bytes) = stmt
                .query_row(params![id, store.model, store.dimensions], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
                .optional()?
            {
                if bytes.len() == store.dimensions * 4 {
                    entries.push(json!([uid, input_hash(row), STANDARD.encode(bytes)]));
                }
            }
        }
        if !entries.is_empty() {
            extra.insert(
                format!("{kind}/{root}/{signature}"),
                Item {
                    library: item.library.clone(),
                    details: Value::Array(entries),
                    revision: signature.clone(),
                    ..Item::default()
                },
            );
        }
    }
    items.append(&mut extra);
    Ok(())
}

fn exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |r| r.get(0),
    )
}

pub(super) fn remove(conn: &Connection, table: &str, id: i64) -> Result<()> {
    if table == "chunks" {
        if exists(conn, "vec_chunks")? {
            conn.execute("DELETE FROM vec_chunks WHERE chunk_id=?1", [id])?;
        }
        conn.execute("DELETE FROM chunk_embeddings WHERE chunk_id=?1", [id])?;
        conn.execute("UPDATE chunks SET embedded_at=NULL WHERE id=?1", [id])?;
    } else if table == "kb_document_nodes" {
        let mut stmt =
            conn.prepare("SELECT embedding_index_id FROM kb_node_embeddings WHERE node_id=?1")?;
        for idx in stmt.query_map([id], |r| r.get::<_, i64>(0))? {
            let name = index::vec_table_name_for_index(idx?);
            if exists(conn, &name)? {
                conn.execute(&format!("DELETE FROM {name} WHERE node_id=?1"), [id])?;
            }
        }
        conn.execute("DELETE FROM kb_node_embeddings WHERE node_id=?1", [id])?;
    }
    Ok(())
}

/// 远端清理的是这组同模型的缓存，不影响本机同一节点的其他索引。
pub(super) fn clear(conn: &Connection, kind: &str, item: &Item) -> Result<()> {
    for entry in item.details.as_array().into_iter().flatten() {
        let key = entry[0].as_str().unwrap_or_default();
        if kind == "page_vectors" {
            if let Some(id) = local(conn, "chunks", key)? {
                remove(conn, "chunks", id)?;
            }
        } else if let Some(id) = local(conn, "kb_document_nodes", key)? {
            let lib = local(conn, "kb_libraries", &item.library)?
                .ok_or_else(|| invalid("向量库不存在"))?;
            if let Some(active) = index::get_active_index_for_library(conn, lib)? {
                let name = index::vec_table_name_for_index(active.id);
                if exists(conn, &name)? {
                    conn.execute(&format!("DELETE FROM {name} WHERE node_id=?1"), [id])?;
                }
                conn.execute(
                    "DELETE FROM kb_node_embeddings WHERE node_id=?1 AND embedding_index_id=?2",
                    params![id, active.id],
                )?;
            }
        }
    }
    Ok(())
}

pub(super) fn apply(
    conn: &Connection,
    store: &Store,
    kind: &str,
    root: &str,
    item: &Item,
) -> Result<()> {
    if item.revision != signature(store) {
        return Err(invalid("向量模型或维度不匹配"));
    }
    let page = kind == "page_vectors";
    let (table, parent, sql) = if page {
        (
            "chunks",
            "pages",
            "SELECT chunk_text,NULL,NULL FROM chunks WHERE id=?1 AND page_id=?2",
        )
    } else {
        ("kb_document_nodes", "kb_documents", "SELECT NULL,content,embedding_text FROM kb_document_nodes WHERE id=?1 AND document_id=?2")
    };
    let owner = local(conn, parent, root)?.ok_or_else(|| invalid("向量所属文档尚未到达"))?;
    let mut index_id = 0;
    let dims = store.dimensions as i32;
    if !page {
        let lib: i64 = conn.query_row(
            "SELECT library_id FROM kb_documents WHERE id=?1",
            [owner],
            |r| r.get(0),
        )?;
        if uid(conn, "kb_libraries", lib)?.as_ref() != Some(&item.library) {
            return Err(invalid("向量库不匹配"));
        }
        index_id = match index::get_active_index_for_library(conn, lib)? {
            Some(i) if i.model == store.model && i.dimensions == dims => i.id,
            Some(_) => return Err(invalid("本机向量索引不兼容")),
            None => {
                let idx =
                    index::create_embedding_index(conn, lib, "openai", &store.model, dims, "vec0")?;
                index::activate_index(conn, idx)?;
                idx
            }
        };
    }
    let mut stmt = conn.prepare(sql)?;
    for entry in item
        .details
        .as_array()
        .ok_or_else(|| invalid("向量格式错误"))?
    {
        let id = local(conn, table, entry[0].as_str().unwrap_or_default())?
            .ok_or_else(|| invalid("节点未就绪"))?;
        let row = stmt.query_row(params![id, owner], |r| {
            Ok(json!({"chunk_text":r.get::<_,Option<String>>(0)?,
            "content":r.get::<_,Option<String>>(1)?,"embedding_text":r.get::<_,Option<String>>(2)?}))
        })?;
        if input_hash(&row) != entry[1] {
            return Err(invalid("向量所属分块已变化"));
        }
        let bytes = STANDARD
            .decode(entry[2].as_str().unwrap_or_default())
            .map_err(|_| invalid("向量编码错误"))?;
        if bytes.len() != store.dimensions * 4 || bytes.is_empty() {
            return Err(invalid("向量长度错误"));
        }
        let values = bytes
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
            .collect::<Vec<_>>();
        if !values.iter().all(|v| v.is_finite()) {
            return Err(invalid("向量包含非法数值"));
        }
        if page {
            conn.execute("INSERT OR REPLACE INTO chunk_embeddings(chunk_id,embedding,dimensions,model) VALUES(?1,?2,?3,?4)", params![id, bytes, dims, store.model])?;
            conn.execute(
                "UPDATE chunks SET embedded_at=max(datetime('now'),(SELECT updated_at FROM pages WHERE id=chunks.page_id)), model=?2 WHERE id=?1",
                params![id, store.model],
            )?;
            if exists(conn, "vec_chunks")? {
                conn.execute("DELETE FROM vec_chunks WHERE chunk_id=?1", [id])?;
                conn.execute(
                    "INSERT INTO vec_chunks(chunk_id,embedding) VALUES(?1,?2)",
                    params![id, bytes],
                )?;
            }
        } else {
            index::upsert_node_embedding_for_index(
                conn,
                id,
                index_id,
                &values,
                dims,
                &store.model,
            )?;
        }
    }
    if !page {
        conn.execute(
            "UPDATE kb_documents SET embedding_status=2,embedding_progress=100
            WHERE id=?1 AND current_version_id IS NOT NULL AND NOT EXISTS(
                SELECT 1 FROM kb_document_nodes n WHERE n.document_id=?1 AND n.version_id=kb_documents.current_version_id AND n.retired_at IS NULL
                AND NOT EXISTS(SELECT 1 FROM kb_node_embeddings e WHERE e.node_id=n.id AND e.embedding_index_id=?2))",
            params![owner, index_id],
        )?;
    }
    Ok(())
}
