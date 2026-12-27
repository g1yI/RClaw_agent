//! gbrain 的日志只放可移植对象或加密对象引用。未选中的库只保留选库所需的目录。
use crate::{db, files, ids, op::Op, Ctx, Result, SyncError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[cfg(feature = "gbrain")]
mod exchange;
#[cfg(feature = "gbrain")]
pub(crate) use exchange::reconcile;

pub(crate) const OWNED: &str = "gbrain-owned";
const FETCH: &str = "gbrain-fetch";
const LOCAL: &str = "gbrain-local";
const INFO: &str = "gbrain-status";
const PREFIX: &str = "gbrain/";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Blob {
    id: String,
    size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    library: String,
    label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    shared_with: Vec<String>,
    #[serde(default)]
    needs_page: bool,
    #[serde(default)]
    needs_node: bool,
    hash: String,
    parent: String,
    // 记录每个作者在这条版本链上最后一次写入的时钟，离线设备可以跨过多个中间版本。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    seen: BTreeMap<String, String>,
    deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inline: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    payload: Option<Blob>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<Blob>,
}

fn allowed(range: &db::Range, key: &str, m: &Manifest) -> bool {
    #[cfg(feature = "gbrain")]
    {
        let kind = key.split('/').next().unwrap_or_default();
        range.gbrain
            && (!m.deleted || range.gbrain_parts.iter().any(|p| p == "deletions"))
            && (!m.needs_page || range.gbrain_parts.iter().any(|p| p == "pages"))
            && (!m.needs_node || range.gbrain_parts.iter().any(|p| p == "parsed"))
            && std::iter::once(&m.library)
                .chain(&m.shared_with)
                .any(|lib| {
                    rclaw_gbrain::replica::enabled(
                        kind,
                        lib,
                        &range.gbrain_parts,
                        &range.gbrain_libraries,
                    )
                })
    }
    #[cfg(not(feature = "gbrain"))]
    {
        let _ = (range, key, m);
        false
    }
}

pub(crate) fn validate(key: &str, value: &Value) -> Result<()> {
    let invalid = || SyncError::invalid("知识库同步记录不合规");
    let m: Manifest = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    let (kind, rest) = key.split_once('/').ok_or_else(invalid)?;
    let (id, model) = rest.split_once('/').unwrap_or((rest, ""));
    if kind.is_empty()
        || !kind.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
        || !(ids::is_lower_hex(id, 32) || ids::is_digest(id))
        || (!model.is_empty() && !ids::is_digest(model))
        || (m.library != "pages" && !ids::is_lower_hex(&m.library, 32))
        || (!m.shared_with.is_empty() && kind != "source_artifacts")
        || m.shared_with
            .iter()
            .any(|lib| lib != "pages" && !ids::is_lower_hex(lib, 32))
        || (m.inline.is_none()
            && m.payload.is_none()
            && (m.file.is_some() || m.hash != crate::crypto::sha256_hex(b"null")))
        || m.label.len() > 2048
        || !ids::is_digest(&m.hash)
        || (!m.parent.is_empty() && !ids::is_digest(&m.parent))
        || m.seen.iter().any(|(author, hlc)| {
            !ids::is_device_id(author)
                || hlc.rsplit('-').next() != Some(author.as_str())
                || rclaw_store::sync_db::hlc_parts(hlc).is_none()
        })
        || (m.inline.is_some() && m.payload.is_some())
        || (!m.deleted && m.inline.is_none() && m.payload.is_none())
        || m.file
            .iter()
            .chain(m.payload.iter())
            .any(|b| !ids::is_digest(&b.id) || b.size > i64::MAX as u64)
    {
        return Err(invalid());
    }
    Ok(())
}
pub(crate) fn sendable(range: &db::Range, value: &Value) -> bool {
    value["key"].as_str().is_some_and(|key| {
        serde_json::from_value::<Manifest>(value["value"].clone())
            .is_ok_and(|m| allowed(range, key, &m))
    })
}
pub(crate) fn refs(op: &Op) -> Vec<String> {
    if let Op::RecordSet { domain, value, .. } = op {
        if domain == "gbrain" {
            return ["file", "payload"]
                .iter()
                .filter_map(|k| value[*k]["id"].as_str().map(str::to_owned))
                .collect();
        }
    }
    Vec::new()
}

#[derive(Serialize, Default)]
pub struct Overview {
    pub connected: bool,
    pub libraries: BTreeMap<String, String>,
    pub originals: Vec<Original>,
    pub problem: Option<String>,
}
#[derive(Serialize)]
pub struct Original {
    pub key: String,
    pub name: String,
    pub size: u64,
    pub waiting: bool,
}

#[cfg(feature = "gbrain")]
pub(crate) fn store(ctx: &Ctx) -> Option<std::sync::Arc<rclaw_gbrain::replica::Store>> {
    rclaw_gbrain::replica::Store::lookup(ctx.paths.root.parent()?)
}

pub(crate) fn overview(ctx: &Ctx, range: &db::Range) -> Result<Overview> {
    let mut view = Overview::default();
    #[cfg(feature = "gbrain")]
    if let Some(store) = store(ctx) {
        view.connected = true;
        view.libraries.extend(
            store
                .libraries()
                .map_err(|e| SyncError::other(e.to_string()))?,
        );
    }
    db::read(ctx.db(), |conn| {
        if !rclaw_store::sync_db::sync_tables_exist(conn)? {
            return Ok(());
        }
        view.problem = db::state_get(conn, INFO, "error")?.and_then(|r| r.value);
        for (lib, row) in db::state_scan(conn, "gbrain-catalog", "")? {
            if let Some(name) = row.value {
                view.libraries.entry(lib).or_insert(name);
            }
        }
        let mut originals = BTreeMap::new();
        for row in files::rows(conn, files::records::REGISTER, PREFIX)? {
            if let Op::RecordSet { key, value, .. } = row.op {
                let m: Manifest = serde_json::from_value(value)?;
                if m.deleted {
                    continue;
                }
                if key.starts_with("kb_libraries/") {
                    view.libraries.insert(m.library, m.label);
                } else if allowed(range, &key, &m) {
                    if let Some(blob) = m.file {
                        if db::state_get(conn, LOCAL, &key)?
                            .and_then(|r| r.value)
                            .as_deref()
                            != Some(&blob.id)
                        {
                            let waiting = db::state_get(conn, FETCH, &key)?.is_some();
                            originals
                                .entry(blob.id)
                                .and_modify(|item: &mut Original| item.waiting |= waiting)
                                .or_insert(Original {
                                    key,
                                    name: m.label,
                                    size: blob.size,
                                    waiting,
                                });
                        }
                    }
                }
            }
        }
        view.originals = originals.into_values().collect();
        view.originals.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(())
    })?;
    Ok(view)
}

pub(crate) fn request(ctx: &Ctx, range: &db::Range, key: &str) -> Result<()> {
    db::write(ctx.db(), |tx| {
        if let Some(files::Row {
            op: Op::RecordSet { value, .. },
            ..
        }) = files::row(tx, files::records::REGISTER, &format!("{PREFIX}{key}"))?
        {
            let m: Manifest = serde_json::from_value(value)?;
            if !m.deleted && allowed(range, key, &m) {
                if let Some(blob) = m.file {
                    return db::state_put(tx, FETCH, key, db::HLC_ZERO, None, Some(&blob.id));
                }
            }
        }
        Err(SyncError::invalid("原件不在当前知识库同步范围内"))
    })
}
