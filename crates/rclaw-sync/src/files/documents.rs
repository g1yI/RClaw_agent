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
        if db::state_get(tx, "document-index", "revision")?.and_then(|r| r.json::<i64>())
            == Some(revision)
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
                    .or(previous)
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
        db::state_put_json(tx, "document-index", "revision", db::HLC_ZERO, &revision)
    })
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
    }
}
