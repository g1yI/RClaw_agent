//! 同一空间里同名、同内容的文档和附件引用共用列表状态。只传摘要和标志，
//! 删除映射为隐藏并取消收藏，绝不按远端路径操作文件或转移编辑信任。
use super::{records, FilesReport};
use crate::{
    crypto::{sha256_hex, Keys},
    db,
    error::Result,
    ids,
    publish::Settings,
    Ctx, Reload,
};
use rclaw_store::document::bump_list_revision;
use serde_json::Value;
use std::collections::BTreeMap;

fn flags(bits: u8) -> Value {
    if bits == 0 {
        Value::Null
    } else {
        bits.into()
    }
}

pub(super) fn reconcile(
    ctx: &Ctx,
    s: &Settings,
    keys: &Keys,
    report: &mut FilesReport,
) -> Result<()> {
    db::write(ctx.db(), |tx| {
        // 本地列表的任何更改都会推进修订号。新到的远端状态也会使这个缓存失效。
        let revision = db::kv_json::<i64>(tx, rclaw_store::document::DOCUMENT_LIST_REVISION_KV)?
            .unwrap_or_default();
        let sessions = if s.scopes.sessions {
            tx.query_row(
                "SELECT count(*),coalesce(max(session_id),0) FROM sync_session",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?
        } else {
            (-1, -1)
        };
        if db::state_get(tx, "document-index", "revision")?
            .and_then(|r| r.json::<(i64, (i64, i64))>())
            == Some((revision, sessions))
        {
            return Ok(());
        }
        let mut stmt = tx.prepare(
            "SELECT doc_id, name, version, root_key='sync', favorite + 2*hidden FROM document
             UNION ALL SELECT NULL, name, version, root_key='sync', 2 FROM document_tombstone",
        )?;
        let mut rows = stmt.query([])?;
        let mut docs = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let version: String = row.get(2)?;
            if !ids::is_digest(&version) {
                continue;
            }
            let blob = if row.get::<_, bool>(3)? {
                version
            } else {
                keys.blob_id(&ids::unhex(&version).expect("digest"))
            };
            let key = sha256_hex(format!("{blob}/{}", row.get::<_, String>(1)?).as_bytes());
            let copies = docs.entry(key).or_insert_with(Vec::new);
            if let Some(id) = row.get::<_, Option<String>>(0)? {
                copies.push((id, row.get::<_, u8>(4)?));
            }
        }
        let mut table = records::Table {
            conn: tx,
            settings: s,
            domain: "document",
            reload: Reload::Documents,
            report,
        };
        let mut updated = false;
        for (key, copies) in docs {
            // 第一次下载的文件/引用在索引中是未收藏、可见的，不能据此取消原副本的状态。
            let path = format!("document/{key}");
            let base = db::state_get(tx, records::BASE, &path)?;
            let (previous, known) = base
                .as_ref()
                .and_then(|r| r.json::<(Option<u8>, Vec<String>)>())
                .unwrap_or_default();
            let local = if copies.is_empty() {
                2
            } else {
                copies
                    .iter()
                    .filter(|(id, bits)| known.contains(id) && previous != Some(*bits))
                    .map(|(_, bits)| *bits)
                    .max()
                    .or(previous.filter(|_| !known.is_empty()))
                    .unwrap_or_else(|| copies.iter().fold(0, |flags, (_, bits)| flags | bits))
            };
            let mut selected = local;
            table.sync(&key, flags(local), |value| {
                if copies.is_empty() {
                    return Ok(false);
                }
                selected = value.as_u64().unwrap_or(0) as u8;
                Ok(true)
            })?;
            let ids: Vec<_> = copies.iter().map(|(id, _)| id.clone()).collect();
            if (base.is_some() || selected != 0 || previous.is_some())
                && (known != ids || previous != Some(selected))
            {
                tx.execute(
                    "UPDATE sync_state SET value=?1 WHERE scope=?2 AND key=?3",
                    rusqlite::params![
                        serde_json::to_string(&(selected, ids))?,
                        records::BASE,
                        path
                    ],
                )?;
            }
            if !copies.is_empty() {
                updated |= metadata(tx, s, &key, &copies, table.report)?;
            }
            for (id, bits) in copies {
                if selected != bits {
                    tx.execute(
                        "UPDATE document SET favorite=?1,hidden=?2 WHERE doc_id=?3",
                        rusqlite::params![selected & 1, selected >> 1, id],
                    )?;
                    updated = true;
                }
            }
        }
        if updated {
            bump_list_revision(tx)?;
            report.reload.insert(Reload::Documents);
        }
        let revision = db::kv_json::<i64>(tx, rclaw_store::document::DOCUMENT_LIST_REVISION_KV)?
            .unwrap_or_default();
        db::state_put_json(
            tx,
            "document-index",
            "revision",
            db::HLC_ZERO,
            &(revision, sessions),
        )
    })
}

// 时间取最大值。来源仅作为展示信息，不能赋予 document_origin 的编辑信任。
fn metadata(
    tx: &rusqlite::Connection,
    s: &Settings,
    key: &str,
    copies: &[(String, u8)],
    report: &mut FilesReport,
) -> Result<bool> {
    let mut viewed = 0i64;
    let mut sources = std::collections::BTreeSet::new();
    let mut display = Vec::new();
    let mut lookup=tx.prepare_cached("SELECT COALESCE(last_viewed_at,0),
        'document-source/'||doc_id||'/'||file_identity||'/'||version||'/'||modified_at FROM document WHERE doc_id=?1")?;
    for (id, _) in copies {
        let (at, k): (i64, String) = lookup.query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        viewed = viewed.max(at);
        if !s.scopes.sessions {
            continue;
        }
        let mut stmt = tx.prepare_cached(
            "SELECT s.id FROM document_origin o JOIN session s
          ON o.channel=s.channel AND o.chat_id=s.chat_id AND o.record_id=s.id WHERE o.doc_id=?1
          UNION SELECT s.id FROM kv JOIN session s ON s.id=kv.value WHERE kv.key=?2",
        )?;
        for row in stmt.query_map([id, &k], |r| r.get::<_, i64>(0))? {
            if let Some(m) = crate::map::session_map(tx, row?)? {
                if crate::publish::eligible(tx, s, &m.channel, &m.chat_id)? {
                    sources.insert(m.sid);
                }
            }
        }
        display.push(k);
    }
    let mut changed = false;
    let mut table = records::Table {
        conn: tx,
        settings: s,
        domain: "document-view",
        reload: Reload::Documents,
        report,
    };
    let path = format!("document-view/{key}");
    if let Some(crate::op::Op::RecordSet { value, .. }) =
        super::row(tx, records::REGISTER, &path)?.map(|v| v.op)
    {
        viewed = viewed.max(value.as_i64().unwrap_or_default());
    }
    if viewed > 0 {
        table.sync(key, viewed.into(), |_| Ok(false))?;
        for (id, _) in copies {
            changed|=tx.execute("UPDATE document SET last_viewed_at=?2 WHERE doc_id=?1 AND COALESCE(last_viewed_at,0)<?2",rusqlite::params![id,viewed])?!=0;
        }
    }
    if s.scopes.sessions {
        table.domain = "document-origin";
        let local = if sources.len() == 1 {
            serde_json::to_value(sources.first())?
        } else {
            Value::Null
        };
        let mut selected = local.clone();
        let mut pending = false;
        table.sync(key, local, |v| {
            selected = v.clone();
            if let Some(sid) = v.as_str() {
                if crate::map::thread_sessions(tx, sid)?.len() != 1 {
                    pending = true;
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        if pending {
            return Ok(changed);
        }
        let mut remote = None;
        if let Some(sid) = selected.as_str() {
            let threads = crate::map::thread_sessions(tx, sid)?;
            if threads.len() == 1
                && crate::publish::eligible(tx, s, &threads[0].channel, &threads[0].chat_id)?
            {
                remote = Some(threads[0].session_id.to_string());
            }
        }
        for k in display {
            let owned = format!("synced-{k}");
            let current = rclaw_store::sync_db::kv_get(tx, &k)?;
            let previous = rclaw_store::sync_db::kv_get(tx, &owned)?;
            if previous == current && current != remote {
                if let Some(value) = &remote {
                    rclaw_store::sync_db::kv_put(tx, &k, value)?;
                    rclaw_store::sync_db::kv_put(tx, &owned, value)?;
                } else {
                    rclaw_store::sync_db::kv_del(tx, &k)?;
                    rclaw_store::sync_db::kv_del(tx, &owned)?;
                }
                changed = true;
            }
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Device;
    use rclaw_store::document::DocumentStore;
    #[test]
    fn matches_files_and_refs_late_index_and_delete_without_touching_other_versions() {
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.documents = true;
        b.settings.scopes.documents = true;
        let x = DocumentStore::new(a.ctx.db().clone());
        let y = DocumentStore::new(b.ctx.db().clone());
        let version = sha256_hex(b"report");
        let doc = x
            .upsert_file("root", "one.md", "one.md", "md", 6, &version, 1, None, true)
            .unwrap();
        x.set_favorite(&doc.doc_id, true).unwrap();
        x.record_view(&doc.doc_id, "open", 1904).unwrap();
        records::exchange(&a, &b);
        let blob = a.keys.blob_id(&ids::unhex(&version).unwrap());
        let remote = y
            .upsert_sync_ref(&blob, "one.md", "md", 6, 1, "desktop", "a", "file", None)
            .unwrap()
            .doc_id;
        let other = y
            .upsert_file(
                "root2",
                "one.md",
                "one.md",
                "md",
                2,
                &sha256_hex(b"v2"),
                1,
                None,
                true,
            )
            .unwrap()
            .doc_id;
        records::exchange(&a, &b);
        assert!(y.get(&remote).unwrap().unwrap().favorite);
        assert_eq!(y.get(&remote).unwrap().unwrap().last_viewed_at, Some(1904));
        let copy = y
            .upsert_file(
                "cache", "one.md", "one.md", "md", 6, &version, 1, None, true,
            )
            .unwrap()
            .doc_id;
        records::exchange(&b, &a);
        assert!(y.get(&copy).unwrap().unwrap().favorite);
        assert!(x.get(&doc.doc_id).unwrap().unwrap().favorite);
        y.set_favorite(&copy, false).unwrap();
        records::exchange(&b, &a);
        assert!(!x.get(&doc.doc_id).unwrap().unwrap().favorite);
        y.set_favorite(&remote, true).unwrap();
        y.set_hidden(&remote, true).unwrap();
        records::exchange(&b, &a);
        assert!(x.get(&doc.doc_id).unwrap().unwrap().hidden);
        x.tombstone_if_identity(&doc).unwrap();
        records::exchange(&a, &b);
        let deleted = y.get(&remote).unwrap().unwrap();
        assert!(deleted.hidden && !deleted.favorite);
        assert!(!y.get(&other).unwrap().unwrap().hidden);
        let restored = x
            .upsert_file("root", "one.md", "one.md", "md", 6, &version, 1, None, true)
            .unwrap();
        records::exchange(&a, &b);
        assert!(!x.get(&restored.doc_id).unwrap().unwrap().hidden);
        assert!(!y.get(&remote).unwrap().unwrap().hidden);
    }
}
