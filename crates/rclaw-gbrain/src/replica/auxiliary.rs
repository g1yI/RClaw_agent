//! 不同步搜索日志和索引库的本机编号。媒体与向量一样晚于解析结果安装。
use super::*;
use crate::kb::embedding_index as index;

pub(super) fn scan(
    conn: &Connection,
    store: &Store,
    parts: &[String],
    libraries: &[String],
    out: &mut BTreeMap<String, Item>,
) -> Result<()> {
    if parts.iter().any(|p| p == "media") {
        let mut stmt = conn.prepare(
            "SELECT a.uid,l.uid,m.storage_path,d.digest FROM kb_media_assets m
            JOIN replica_key a ON a.kind='kb_media_assets' AND a.local_id=m.id
            JOIN replica_key l ON l.kind='kb_libraries' AND l.local_id=m.library_id
            LEFT JOIN replica_media d ON d.asset_id=m.id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let (id, lib): (String, String) = (r.get(0)?, r.get(1)?);
            if !enabled("media", &lib, parts, libraries) {
                continue;
            }
            let file = PathBuf::from(r.get::<_, String>(2)?)
                .canonicalize()
                .ok()
                .filter(|p| {
                    p.is_file()
                        && [&store.kb, &store.artifacts]
                            .iter()
                            .any(|base| base.canonicalize().is_ok_and(|root| p.starts_with(root)))
                });
            let digest = if let Some(hash) = r.get::<_, Option<String>>(3)? {
                hash
            } else if let Some(path) = file.as_ref() {
                use sha2::{Digest, Sha256};
                let mut h = Sha256::new();
                std::io::copy(&mut std::fs::File::open(path)?, &mut h)?;
                hex::encode(h.finalize())
            } else {
                continue;
            };
            out.insert(
                format!("media/{id}"),
                Item {
                    library: lib,
                    file,
                    details: json!({"digest":digest}),
                    ..Item::default()
                },
            );
        }
    }
    if parts.iter().any(|p| p == "research") {
        let mut stmt=conn.prepare("SELECT l.uid,t.token,t.synonym,t.score FROM kb_token_synonyms t
            JOIN kb_embedding_indexes i ON i.id=t.embedding_index_id
            JOIN replica_key l ON l.kind='kb_libraries' AND l.local_id=i.library_id
            WHERE i.model=?1 AND i.dimensions=?2 AND i.is_active=1 ORDER BY l.uid,t.token,t.synonym")?;
        let mut rows = stmt.query(params![store.model, store.dimensions])?;
        let sig = vectors::signature(store);
        while let Some(r) = rows.next()? {
            let lib: String = r.get(0)?;
            if !enabled("synonyms", &lib, parts, libraries) {
                continue;
            }
            let (a, b, score): (String, String, f64) = (r.get(1)?, r.get(2)?, r.get(3)?);
            let item = out
                .entry(format!("synonyms/{lib}/{sig}"))
                .or_insert_with(|| Item {
                    library: lib,
                    ..Item::default()
                });
            item.tables.entry("synonyms".into()).or_default().push(json!({"uid":serde_json::to_string(&(&a,&b)).unwrap(),"token":a,"synonym":b,"score":score}));
        }
    }
    Ok(())
}

pub(super) fn apply(
    conn: &Connection,
    store: &Store,
    kind: &str,
    root: &str,
    new: Option<&Item>,
    old: Option<&Item>,
) -> Result<()> {
    let Some(item) = new.or(old) else {
        return Ok(());
    };
    let lib = local(conn, "kb_libraries", &item.library)?.ok_or_else(|| invalid("知识库未到达"))?;
    if kind == "media" {
        let id = local(conn, "kb_media_assets", root)?.ok_or_else(|| invalid("媒体还未到达"))?;
        if !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM kb_media_assets WHERE id=?1 AND library_id=?2)",
            params![id, lib],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(invalid("媒体不属于当前库"));
        }
        conn.execute(
            "UPDATE kb_media_assets SET storage_path='' WHERE id=?1",
            [id],
        )?;
        if let Some(current) = new {
            let digest = current
                .digest("media")
                .ok_or_else(|| invalid("媒体缺少摘要"))?;
            conn.execute(
                "INSERT OR REPLACE INTO replica_media(asset_id,digest) VALUES(?1,?2)",
                params![id, digest],
            )?;
        } else {
            conn.execute("DELETE FROM replica_media WHERE asset_id=?1", [id])?;
        }
        return Ok(());
    }
    if root != item.library {
        return Err(invalid("同义词库归属不符"));
    }
    let dims = store.dimensions as i32;
    let idx = match index::get_active_index_for_library(conn, lib)? {
        Some(i) if i.model == store.model && i.dimensions == dims => i.id,
        Some(_) => return Err(invalid("同义词对应的索引不兼容")),
        None if new.is_none() => return Ok(()),
        None => {
            let id =
                index::create_embedding_index(conn, lib, "openai", &store.model, dims, "vec0")?;
            index::activate_index(conn, id)?;
            id
        }
    };
    conn.execute(
        "DELETE FROM kb_token_synonyms WHERE embedding_index_id=?1",
        [idx],
    )?;
    if let Some(current) = new {
        let rows = current
            .tables
            .get("synonyms")
            .filter(|r| !r.is_empty())
            .ok_or_else(|| invalid("同义词表为空"))?;
        let mut insert=conn.prepare("INSERT INTO kb_token_synonyms(embedding_index_id,token,synonym,score) VALUES(?1,?2,?3,?4)")?;
        for row in rows {
            let (a, b) = (field(row, "token"), field(row, "synonym"));
            if a.is_empty()
                || b.is_empty()
                || field(row, "uid") != serde_json::to_string(&(a, b)).unwrap()
            {
                return Err(invalid("同义词标识无效"));
            }
            insert.execute(params![
                idx,
                a,
                b,
                row["score"]
                    .as_f64()
                    .ok_or_else(|| invalid("同义词分数无效"))?
            ])?;
        }
    }
    Ok(())
}
