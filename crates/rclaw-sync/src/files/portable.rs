//! 仅扫描明确选择的内容目录。工作流文件按来源隔离，不能直接写入接收端的执行目录。
use super::{
    records::{self, Table},
    skills, FilesReport,
};
use crate::{
    crypto::{self, Keys},
    db, ids,
    op::Op,
    publish::Settings,
    wire, Ctx, Reload, Result, SyncError,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, path::Path};
pub(crate) const DOMAINS: &[&str] = &[
    "workspace",
    "workflow-file",
    "persona-backup",
    "skill-archive",
    "trash-chat",
    "trash-bot",
    "trash-memory",
    "trash-bot-memory",
];
const INLINE: usize = 48 * 1024;
const WORK: &[&str] = &[
    "workspace",
    "documents",
    "files",
    "uploads",
    "media",
    "output",
];
const FLOW: &[&str] = &["workflows", "workflow-drafts", "workflow-artifacts"];

pub(crate) fn blob(op: &Op) -> Option<String> {
    if let Op::RecordSet { domain, value, .. } = op {
        if DOMAINS.contains(&domain.as_str()) {
            return value["blob"]
                .as_str()
                .filter(|v| ids::is_digest(v))
                .map(String::from);
        }
    }
    None
}

fn safe(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 960
        && key.split('/').count() <= 24
        && key.split('/').all(|v| {
            rclaw_store::is_portable_file_name(v)
                && !v.starts_with('.')
                && !v.contains('\\')
                && v.len() <= 240
        })
        && !skills::is_local_only(key)
}

fn ordinary(key: &str) -> bool {
    let lower = key.to_lowercase();
    let name = lower.rsplit('/').next().unwrap_or_default();
    !rclaw_store::path_util::is_sensitive_document_rel(&lower)
        && !lower.starts_with("media/wxbot/")
        && !lower.starts_with("output/exports/")
        && (key.contains('/') || !(name.ends_with(".json") || name.ends_with(".jsonl")))
        && !matches!(
            name,
            "heartbeat.md"
                | "agents.md"
                | "soul.md"
                | "user.md"
                | "memory.md"
                | "desktop_prefs.json"
                | "package.json"
        )
        && !name.contains("password")
        && !name.contains("secret")
        && matches!(
            name.rsplit_once('.').map(|v| v.1),
            Some(
                "txt"
                    | "md"
                    | "csv"
                    | "tsv"
                    | "pdf"
                    | "doc"
                    | "docx"
                    | "xls"
                    | "xlsx"
                    | "ppt"
                    | "pptx"
                    | "rtf"
                    | "odt"
                    | "ods"
                    | "json"
                    | "jsonl"
                    | "xml"
                    | "html"
                    | "jpg"
                    | "jpeg"
                    | "png"
                    | "gif"
                    | "bmp"
                    | "webp"
                    | "svg"
                    | "heic"
                    | "tiff"
                    | "wav"
                    | "m4a"
                    | "mp3"
                    | "flac"
                    | "ogg"
                    | "mp4"
                    | "mov"
                    | "webm"
                    | "zip"
                    | "epub"
            )
        )
}

fn accepts(domain: &str, key: &str) -> bool {
    if !safe(key) {
        return false;
    }
    let parts = key.split_once('/');
    match domain {
        "workspace" => parts.is_none_or(|(folder, _)| WORK.contains(&folder)) && ordinary(key),
        "persona-backup" => {
            parts.is_none()
                && ["SOUL.md.bak.", "USER.md.bak."]
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
        }
        "skill-archive" => parts.is_some() && !skills::is_local_only(parts.unwrap().1),
        "workflow-file" => parts.is_some_and(|(device, rel)| {
            ids::is_device_id(device)
                && rel.split_once('/').is_some_and(|(dir, _)| {
                    FLOW.contains(&dir) && (dir != "workflows" || rel.ends_with(".dwf.js"))
                })
        }),
        "trash-chat" | "trash-bot" => crate::trash::valid_chat_key(key),
        "trash-memory" | "trash-bot-memory" => ids::is_digest(key),
        _ => false,
    }
}

pub(super) fn validate(domain: &str, key: &str, v: &Value) -> Result<()> {
    if !accepts(domain, key) {
        return Err(SyncError::invalid("同步文件路径不合规"));
    }
    if v.is_null() {
        return Ok(());
    }
    if let Some(size) = v["size"].as_u64() {
        if v.as_object().is_some_and(|o| o.len() == 2)
            && (v["blob"].as_str().is_some_and(ids::is_digest)
                || (size <= INLINE as u64
                    && v["data"].as_str().is_some_and(|v| {
                        v.len() <= INLINE * 2
                            && STANDARD.decode(v).is_ok_and(|b| b.len() as u64 == size)
                    })))
        {
            return Ok(());
        }
    }
    Err(SyncError::invalid("同步文件清单不合规"))
}

fn walk(
    ctx: &Ctx,
    dir: &str,
    depth: usize,
    visit: &mut impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let root = if dir.is_empty() {
        ctx.env.base().to_path_buf()
    } else {
        ctx.env.checked_path(dir)?
    };
    if !root.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !safe(&name) {
            continue;
        }
        let rel = if dir.is_empty() {
            name
        } else {
            format!("{dir}/{name}")
        };
        let ty = entry.file_type()?;
        if ty.is_dir() && depth > 0 && name_allowed_dir(&rel) {
            walk(ctx, &rel, depth - 1, visit)?;
        } else if ty.is_file() {
            ctx.env.check_path(&rel, &entry.path())?;
            visit(&rel)?;
        }
    }
    Ok(())
}

fn name_allowed_dir(rel: &str) -> bool {
    !rel.eq_ignore_ascii_case("media/wxbot")
        && !rel.eq_ignore_ascii_case("output/exports")
        && !matches!(
            rel.rsplit('/').next(),
            Some("node_modules" | "__pycache__" | "target")
        )
}

fn location(domain: &str, key: &str, s: &Settings) -> String {
    match domain {
        "workspace" => key.into(),
        "workflow-file" => match key.split_once('/') {
            Some((from, rel)) if from == s.device => rel.to_owned(),
            _ => format!("sync/received/{key}"),
        },
        "persona-backup" => format!("config/{key}"),
        "skill-archive" => format!("skills/.archive/{key}"),
        _ => format!("sync/trash/{key}"),
    }
}

fn manifest(keys: &Keys, bytes: &[u8]) -> Result<Value> {
    if bytes.len() <= INLINE {
        Ok(json!({"size":bytes.len(),"data":STANDARD.encode(bytes)}))
    } else {
        let (hash, size) = crypto::sha256_reader(&mut std::io::Cursor::new(bytes))?;
        Ok(json!({"size":size,"blob":keys.blob_id(&hash)}))
    }
}

fn read_file(path: &Path, max: u64) -> Result<Option<Vec<u8>>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() > max {
        return Err(SyncError::other("文件不是普通文件或超过大小上限"));
    }
    Ok(Some(fs::read(path)?))
}

fn queue(
    ctx: &Ctx,
    tx: &Connection,
    domain: &str,
    key: &str,
    local: &Value,
    data: &[u8],
) -> Result<()> {
    if let Some(id) = local["blob"].as_str() {
        let rel = wire::cache_path(key, id);
        let cache = ctx.env.checked_path(&rel)?;
        rclaw_store::atomic_write_private(cache, data)?;
        skills::register_upload(
            tx,
            &wire::LocalBlob {
                blob_id: id.into(),
                rel_path: rel,
                size: data.len() as u64,
            },
            domain,
        )?;
    }
    Ok(())
}

fn fetch(
    ctx: &Ctx,
    tx: &Connection,
    keys: &Keys,
    key: &str,
    remote: &Value,
    limit: u64,
    wants: &mut Vec<String>,
) -> Result<Option<Vec<u8>>> {
    if remote.is_null() {
        return Ok(None);
    }
    let size = remote["size"]
        .as_u64()
        .ok_or_else(|| SyncError::invalid("文件大小缺失"))?;
    if size > limit {
        return Err(SyncError::other("接收文件超过本机上限"));
    }
    if let Some(data) = remote["data"].as_str() {
        return STANDARD
            .decode(data)
            .map(Some)
            .map_err(|_| SyncError::invalid("文件编码无效"));
    }
    let id = remote["blob"]
        .as_str()
        .ok_or_else(|| SyncError::invalid("缺少文件对象"))?;
    let rel = wire::cache_path(key, id);
    wire::expect_blob(tx, &ctx.env, id, &rel, size)?;
    if let Some(row) = db::blob_get(tx, id)?.filter(|r| r.state != db::BLOB_REMOTE) {
        if let Some(bytes) = read_file(&ctx.env.checked_path(&row.rel_path)?, limit)? {
            if manifest(keys, &bytes)? == *remote {
                return Ok(Some(bytes));
            }
        }
        db::blob_set(tx, id, &rel, db::BLOB_REMOTE)?;
    }
    wants.push(id.into());
    Ok(None)
}

// 只覆盖有效的保留期，不把同步存储等整份设备配置写回磁盘。0 表示此设备明确不留副本。
pub(crate) fn retention(ctx: &Ctx, days: u64) -> u64 {
    db::read(ctx.db(), |conn| {
        Ok(db::state_get(conn, "local-retention", "days")?
            .and_then(|r| r.json::<(u64, u64)>())
            .filter(|(configured, _)| *configured == days)
            .map(|(_, value)| value))
    })
    .ok()
    .flatten()
    .unwrap_or(days)
}

fn sync_retention(ctx: &Ctx, s: &Settings, report: &mut FilesReport) -> Result<()> {
    let days = s.trash_days;
    if !(1..=36500).contains(&days) {
        return Ok(());
    }
    let mut effective = retention(ctx, days);
    db::write(ctx.db(), |tx| {
        let mut table = Table {
            conn: tx,
            settings: s,
            domain: "retention",
            reload: Reload::Documents,
            report,
        };
        table.sync("days", effective.into(), |value| {
            effective = value
                .as_u64()
                .ok_or_else(|| SyncError::invalid("回收站天数无效"))?;
            Ok(true)
        })?;
        if db::state_get(tx, "local-retention", "days")?.and_then(|r| r.json::<(u64, u64)>())
            != Some((days, effective))
        {
            db::state_put_json(
                tx,
                "local-retention",
                "days",
                db::HLC_ZERO,
                &(days, effective),
            )?;
            report.status_changed = true;
        }
        Ok(())
    })
}

// 仅本机会话尚未封段时没有 sync_msg.refs，必须同时检查原消息和已登记来源。
pub(super) fn private_paths(tx: &Connection, s: &Settings) -> Result<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    let mut stmt = tx.prepare(
        "SELECT DISTINCT d.rel_path,o.channel,o.chat_id FROM document d
        JOIN document_origin o ON d.doc_id=o.doc_id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if super::history::private(tx, s, &row.get::<_, String>(1)?, &row.get::<_, String>(2)?)? {
            paths.insert(row.get::<_, String>(0)?.to_lowercase());
        }
    }
    let mut sessions = tx.prepare("SELECT id,channel,chat_id FROM session")?;
    let mut msgs=tx.prepare("SELECT m.data,y.refs FROM message m LEFT JOIN sync_msg y ON y.message_id=m.id WHERE m.session_id=?1")?;
    let mut rows = sessions.query([])?;
    while let Some(row) = rows.next()? {
        if !super::history::private(tx, s, &row.get::<_, String>(1)?, &row.get::<_, String>(2)?)? {
            continue;
        }
        let mut messages = msgs.query([row.get::<_, i64>(0)?])?;
        while let Some(msg) = messages.next()? {
            if let Some(refs) = wire::StoredRefs::parse(msg.get::<_, Option<String>>(1)?.as_deref())
            {
                paths.extend(refs.files.into_iter().map(|r| r.path.to_lowercase()));
            }
            for text in crate::attach::reference_texts(&msg.get::<_, String>(0)?) {
                paths.extend(
                    crate::attach::path_candidates(&text)
                        .into_iter()
                        .flatten()
                        .map(|k| k.to_lowercase()),
                );
                for dir in ["documents/", "files/", "workspace/"] {
                    if text.contains(dir) {
                        for name in text
                            .split_whitespace()
                            .filter_map(|part| part.find(dir).map(|i| &part[i..]))
                        {
                            paths.insert(
                                name.trim_end_matches(|c: char| !c.is_alphanumeric())
                                    .to_lowercase(),
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(paths)
}

pub(super) fn retract_workspace(
    tx: &Connection,
    s: &Settings,
    report: &mut FilesReport,
) -> Result<()> {
    let keys = records::keys(tx, "workspace")?;
    if keys.is_empty() {
        return Ok(());
    }
    let private = private_paths(tx, s)?;
    for key in keys {
        if private.contains(&key.to_lowercase()) {
            withdraw(tx, s, "workspace", &key, report)?
        }
    }
    Ok(())
}

pub(super) fn reconcile(
    ctx: &Ctx,
    s: &Settings,
    keys: &Keys,
    report: &mut FilesReport,
) -> Result<()> {
    if s.scopes.recycle_bin {
        sync_retention(ctx, s, report)?;
    }
    let range = db::Range::of(s);
    for &domain in DOMAINS {
        if !records::enabled(&range, domain) || (domain.starts_with("trash-") && s.trash_days == 0)
        {
            continue;
        }
        let mut names = db::read(ctx.db(), |tx| records::keys(tx, domain))?;
        let mut trash_names = std::collections::BTreeMap::new();
        let mut add = |name: &str| {
            let key = match domain {
                // 只跳过磁盘扫描新增的采集文件。旧版已登记的键仍在 names 中，继续传播删除。
                "workspace" if rclaw_core::model::ChatCapture::from_path(name).is_some() => {
                    return Ok(())
                }
                "persona-backup" => name.trim_start_matches("config/").to_owned(),
                "skill-archive" => name.trim_start_matches("skills/.archive/").to_owned(),
                "workflow-file" => format!("{}/{name}", s.device),
                _ => name.to_owned(),
            };
            if accepts(domain, &key) {
                names.insert(key);
            }
            Ok(())
        };
        match domain {
            "workspace" => {
                walk(ctx, "", 0, &mut add)?;
                for dir in WORK {
                    walk(ctx, dir, 22, &mut add)?
                }
            }
            "persona-backup" => walk(ctx, "config", 0, &mut add)?,
            "skill-archive" => walk(ctx, "skills/.archive", 22, &mut add)?,
            "workflow-file" => {
                for dir in FLOW {
                    walk(ctx, dir, 21, &mut add)?
                }
                db::read(ctx.db(), |tx| {
                    let mut stmt =
                        tx.prepare("SELECT run_id FROM workflow_run WHERE status='stopped'")?;
                    for id in stmt.query_map([], |r| r.get::<_, String>(0))? {
                        let id = id?;
                        if !id.contains('/') {
                            add(&format!("workflow-drafts/{id}/recovery.json"))?;
                        }
                    }
                    Ok(())
                })?;
            }
            _ => {
                trash_names = crate::trash::shared_keys(ctx, s, domain)?;
                names.extend(trash_names.keys().cloned());
            }
        }
        let private = if domain == "workspace" {
            db::read(ctx.db(), |tx| private_paths(tx, s))?
        } else {
            BTreeSet::new()
        };
        for key in names {
            if private.contains(&key.to_lowercase()) {
                db::write(ctx.db(), |tx| withdraw(tx, s, domain, &key, report))?;
                continue;
            }
            if !accepts(domain, &key) || !crate::op::key_enabled(&range, domain, &key) {
                continue;
            }
            if let Err(e) = compare(
                ctx,
                s,
                keys,
                domain,
                &key,
                trash_names.get(&key).map(String::as_str),
                report,
            ) {
                tracing::warn!("同步文件 {domain}/{key} 延期: {e}");
            }
        }
    }
    Ok(())
}

fn compare(
    ctx: &Ctx,
    s: &Settings,
    keys: &Keys,
    domain: &'static str,
    key: &str,
    trash_name: Option<&str>,
    report: &mut FilesReport,
) -> Result<()> {
    let rel = location(domain, trash_name.unwrap_or(key), s);
    let target = ctx.env.checked_path(&rel)?;
    let raw = if domain == "workflow-file"
        && rel.starts_with("workflow-drafts/")
        && rel.ends_with("/recovery.json")
    {
        db::read(ctx.db(), |tx| {
            super::recovery::checkpoint(tx, rel.split('/').nth(1).unwrap_or_default())
        })?
    } else {
        read_file(&target, s.attachment_max)?
    };
    let mut incoming = false;
    let mut wants = vec![];
    let mut changed_file = None;
    let name = format!("{domain}/{key}");
    let reload = match domain {
        "persona-backup" => Reload::Persona,
        "skill-archive" => Reload::Skills,
        "workflow-file" => Reload::Workflows,
        _ => Reload::Documents,
    };
    let shared_trash = domain.starts_with("trash-");
    let received = rel.starts_with("sync/received/");
    let wire_bytes = match raw.as_deref() {
        Some(data) if shared_trash => Some(std::borrow::Cow::Owned(crate::trash::portable_copy(
            ctx, s, domain, data,
        )?)),
        Some(data) => Some(std::borrow::Cow::Borrowed(data)),
        None => None,
    };
    let local = wire_bytes
        .as_deref()
        .map(|bytes| manifest(keys, bytes))
        .transpose()?
        .unwrap_or(Value::Null);
    db::write(ctx.db(), |tx| {
        let prior = db::state_get(tx, records::BASE, &name)?;
        let remote = super::row(tx, records::REGISTER, &name)?;
        // 读取磁盘与发布之间，用户可能已把来源会话设为仅本机。对变化的路径在写事务内再核对。
        if domain == "workspace"
            && prior.as_ref().is_none_or(|base| {
                base.hash.as_deref() != Some(&crypto::sha256_hex(local.to_string().as_bytes()))
            })
            && private_paths(tx, s)?.contains(&key.to_lowercase())
        {
            return withdraw(tx, s, domain, key, report);
        }
        if domain == "workflow-file"
            && !received
            && (super::recovery::private_file(tx, s, &rel)?
                || raw
                    .as_ref()
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .is_some_and(|text| records::clean_text(text) != text))
        {
            withdraw(tx, s, domain, key, report)?;
            return Ok(());
        }
        if received {
            // 接收区是只读镜像，在此移走文件不会回删源端。
            if remote.is_none() {
                return Ok(());
            }
            if let Some(super::Row {
                op: Op::RecordSet { value, .. },
                hlc,
                ..
            }) = remote.as_ref()
            {
                if value == &local {
                    if let Some(data) = raw.as_deref() {
                        if db::state_get(tx, "received-digest", key)?.is_none() {
                            db::state_put(
                                tx,
                                "received-digest",
                                key,
                                hlc,
                                Some(&crypto::sha256_hex(value.to_string().as_bytes())),
                                Some(&crypto::sha256_hex(data)),
                            )?;
                        }
                    }
                }
            }
            if prior.as_ref().is_some_and(|base| {
                base.hash.as_deref() != Some(&crypto::sha256_hex(local.to_string().as_bytes()))
            }) {
                db::state_del(tx, records::BASE, &name)?;
            }
        }
        // 已有相同分支的本机包时保留本地模型、项目和摘要，避免时间戳差异反复互相覆盖。
        let local = if shared_trash && raw.is_some() {
            match remote.as_ref().map(|r| &r.op) {
                Some(Op::RecordSet { value, .. }) if !value.is_null() => value.clone(),
                Some(Op::RecordSet {
                    value: Value::Null, ..
                }) if prior
                    .as_ref()
                    .is_some_and(|r| r.hash.as_deref() != Some(&crypto::sha256_hex(b"null"))) =>
                {
                    db::state_del(tx, records::BASE, &name)?;
                    local
                }
                _ => local,
            }
        } else {
            local
        };
        let before = report.published;
        let mut table = Table {
            conn: tx,
            settings: s,
            domain,
            reload,
            report,
        };
        table.sync(key, local.clone(), |value| {
            // 原设备永远不从远端记录写入工作流可执行目录（包括从旧快照补发的记录）。
            if domain == "workflow-file" && !received {
                return Ok(false);
            }
            let bytes = fetch(ctx, tx, keys, key, value, s.attachment_max, &mut wants)?;
            if !value.is_null() && bytes.is_none() {
                return Ok(false);
            }
            if shared_trash {
                if let Some(data) = &bytes {
                    crate::trash::verify_copy(s, domain, data)?;
                }
            }
            if read_file(&ctx.env.checked_path(&rel)?, s.attachment_max)? != raw {
                return Ok(false);
            }
            if domain == "workspace" && s.trash_days != 0 {
                if let Some(old) = &raw {
                    // 覆盖和删除都先保存本机版本。写入失败时不得继续。
                    archive(ctx, key, old)?;
                }
            }
            if received {
                if let Some(data) = bytes.as_deref() {
                    db::state_put(
                        tx,
                        "received-digest",
                        key,
                        db::HLC_ZERO,
                        Some(&crypto::sha256_hex(value.to_string().as_bytes())),
                        Some(&crypto::sha256_hex(data)),
                    )?;
                } else {
                    db::state_del(tx, "received-digest", key)?;
                }
            }
            if let Some(data) = bytes {
                if shared_trash {
                    let name = crate::trash::received_name(domain, key, &data)?;
                    let dst = ctx.env.checked_path(&format!("sync/trash/{name}"))?;
                    if dst.try_exists()? {
                        return Ok(false);
                    }
                    rclaw_store::atomic_write_private(dst, &data)?;
                    if let Some(id) = name.strip_suffix(".jsonl") {
                        db::state_put(tx, "trash-local", key, db::HLC_ZERO, None, Some(id))?;
                    }
                } else {
                    rclaw_store::atomic_write_private(&target, &data)?;
                }
                changed_file = Some(data);
            } else if raw.is_some() {
                fs::remove_file(&target)?;
            }
            incoming = true;
            Ok(true)
        })?;
        if matches!(domain, "trash-chat" | "trash-bot")
            && (!incoming && raw.is_some() || report.published > before)
        {
            crate::trash::sync_info(tx, s, domain, key, raw.as_deref())?;
        }
        if report.published > before {
            if let Some(bytes) = wire_bytes.as_deref() {
                queue(ctx, tx, domain, key, &local, bytes)?;
            } else if domain == "workspace" && s.trash_days != 0 {
                // 本机直接删除文件时，上一版仍可能在清单或本机缓存里。
                if let Some(super::Row {
                    op: Op::RecordSet { value, .. },
                    ..
                }) = remote
                {
                    if let Some(old) = fetch(
                        ctx,
                        tx,
                        keys,
                        key,
                        &value,
                        s.attachment_max,
                        &mut Vec::new(),
                    )? {
                        archive(ctx, key, &old)?;
                    }
                }
            }
        }
        Ok(())
    })?;
    report.want_blobs.extend(wants);
    if incoming && domain == "workspace" {
        update_document(ctx, key, changed_file.as_deref())?;
    }
    if incoming && shared_trash {
        report.status_changed = true;
    }
    Ok(())
}

pub(super) fn withdraw(
    tx: &Connection,
    s: &Settings,
    domain: &'static str,
    key: &str,
    report: &mut FilesReport,
) -> Result<()> {
    tx.execute("DELETE FROM sync_outbox WHERE json_extract(op,'$.domain')=?2 AND json_type(op,'$.value')!='null' AND json_extract(op,'$.key')=?1",[key,domain])?;
    let mut table = Table {
        conn: tx,
        settings: s,
        domain,
        reload: Reload::Workflows,
        report,
    };
    table.sync(key, Value::Null, |_| Ok(false))
}

fn update_document(ctx: &Ctx, key: &str, content: Option<&[u8]>) -> Result<()> {
    let docs = rclaw_store::document::DocumentStore::new(ctx.db().clone());
    let base = ctx.env.base().canonicalize()?;
    let root = base.to_string_lossy();
    if let Some(bytes) = content {
        let name = key.rsplit('/').next().unwrap_or_default();
        let ext = name
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let record = docs.upsert_file(
            &root,
            key,
            name,
            &ext,
            bytes.len() as i64,
            &crypto::sha256_hex(bytes),
            rclaw_store::db::now_ms(),
            None,
            true,
        )?;
        docs.set_edit_trusted(&record.doc_id, false)?;
    } else if let Some(doc) = docs.find_by_path(&root, key)? {
        docs.tombstone_if_identity(&doc)?;
    }
    Ok(())
}

fn archive(ctx: &Ctx, key: &str, old: &[u8]) -> Result<()> {
    let id = format!("{}-{}", rclaw_store::db::now_ms(), ids::random_hex::<8>());
    let data = ctx.env.checked_path(&format!("sync/versions/{id}.data"))?;
    let meta = ctx.env.checked_path(&format!("sync/versions/{id}.name"))?;
    rclaw_store::atomic_write_private(data, old)?;
    rclaw_store::atomic_write_private(meta, key.as_bytes())?;
    Ok(())
}

#[derive(Debug, serde::Serialize)]
pub struct Version {
    pub id: String,
    pub path: String,
    pub size: u64,
    pub deleted_at_ms: i64,
}

fn version(ctx: &Ctx, id: &str) -> Result<Version> {
    let (time, hex) = id
        .split_once('-')
        .ok_or_else(|| SyncError::invalid("版本标识不合规"))?;
    if time.len() != 13 || !time.bytes().all(|b| b.is_ascii_digit()) || !ids::is_lower_hex(hex, 16)
    {
        return Err(SyncError::invalid("版本标识不合规"));
    }
    let path = fs::read_to_string(ctx.env.checked_path(&format!("sync/versions/{id}.name"))?)?;
    if !accepts("workspace", &path) {
        return Err(SyncError::invalid("版本路径不合规"));
    }
    let size = ctx
        .env
        .checked_path(&format!("sync/versions/{id}.data"))?
        .metadata()?
        .len();
    Ok(Version {
        id: id.into(),
        path,
        size,
        deleted_at_ms: time.parse().unwrap_or_default(),
    })
}

pub(crate) fn versions(ctx: &Ctx) -> Result<Vec<Version>> {
    let mut entries = vec![];
    let dir = ctx.env.checked_path("sync/versions")?;
    if dir.try_exists()? {
        for e in fs::read_dir(dir)? {
            let name = e?.file_name();
            if let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".name")) {
                if let Ok(item) = version(ctx, id) {
                    entries.push(item)
                }
            }
        }
    }
    entries.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(entries)
}

pub(crate) fn change_version(ctx: &Ctx, id: &str, restore: bool) -> Result<()> {
    let item = version(ctx, id)?;
    let data = ctx.env.checked_path(&format!("sync/versions/{id}.data"))?;
    if restore {
        let target = ctx.env.checked_path(&item.path)?;
        let bytes = fs::read(&data)?;
        if let Some(current) = read_file(&target, u64::MAX)? {
            archive(ctx, &item.path, &current)?;
        }
        rclaw_store::atomic_write_private(target, &bytes)?;
        update_document(ctx, &item.path, Some(&bytes))?;
    }
    fs::remove_file(data)?;
    fs::remove_file(ctx.env.checked_path(&format!("sync/versions/{id}.name"))?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Device;

    #[test]
    fn workspace_skips_native_chat_captures_without_hiding_other_uploads() {
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.workspace = true;
        b.settings.scopes.workspace = true;
        let captures = [
            "uploads/capture-photo-123.jpg",
            "uploads/photo-edited-123.jpg",
            "uploads/photo-edited-123-2.jpg",
            "uploads/record-123.m4a",
            "uploads/.recordings/record-123.m4a",
        ];
        let ordinary = [
            "uploads/photo-edited-123-a.jpg",
            "uploads/capture-photo-notes.jpg",
            "uploads/record-123.wav",
            "uploads/project/record-123.m4a",
            "uploads/capture-video-123.mp4",
        ];
        for key in captures.into_iter().chain(ordinary) {
            rclaw_store::atomic_write(a.ctx.layout.base.join(key), b"sample").unwrap();
        }
        records::exchange(&a, &b);
        let published = db::read(a.ctx.db(), |tx| records::keys(tx, "workspace")).unwrap();
        for key in captures {
            assert!(!published.contains(key), "{key}");
            assert!(a.ctx.layout.base.join(key).exists(), "{key}");
            assert!(!b.ctx.layout.base.join(key).exists(), "{key}");
        }
        for key in ordinary {
            assert!(b.ctx.layout.base.join(key).exists(), "{key}");
        }
    }

    #[test]
    fn workspace_propagates_deletion_of_previously_synced_capture() {
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.workspace = true;
        b.settings.scopes.workspace = true;
        let key = "uploads/photo-edited-123.jpg";
        // 模拟旧版已将这张照片登记并同步到两端。
        let legacy_compare = |d: &Device| {
            compare(
                &d.ctx,
                &d.settings,
                &d.keys,
                "workspace",
                key,
                None,
                &mut FilesReport::default(),
            )
            .unwrap()
        };
        rclaw_store::atomic_write(a.ctx.layout.base.join(key), b"photo").unwrap();
        legacy_compare(&a);
        records::exchange(&a, &b);
        legacy_compare(&b);
        assert!(b.ctx.layout.base.join(key).exists());

        fs::remove_file(a.ctx.layout.base.join(key)).unwrap();
        records::exchange(&a, &b);
        assert!(!b.ctx.layout.base.join(key).exists());
    }

    #[test]
    fn workspace_does_not_publish_attachments_of_private_chats() {
        let (mut a, mut b) = (Device::new(), Device::new());
        for d in [&mut a, &mut b] {
            d.settings.scopes.workspace = true;
        }
        // 仅本机对话引用另一会话里的路径，不应撤回已共享的文件。
        let shared = "output/notes/shared.md";
        rclaw_store::atomic_write(a.ctx.layout.base.join(shared), b"shared").unwrap();
        records::exchange(&a, &b);
        assert!(b.ctx.layout.base.join(shared).exists());
        let key = "uploads/private.txt";
        rclaw_store::atomic_write(a.ctx.layout.base.join(key), b"private").unwrap();
        a.sessions()
            .append(
                "desktop",
                "private",
                &rclaw_core::Message::plain(
                    rclaw_core::Role::User,
                    format!("> 引用 1 · 助手回复\n> {shared}\n\n{key}"),
                ),
            )
            .unwrap();
        db::write(a.ctx.db(), |tx| {
            Ok(rclaw_store::sync_db::kv_put(
                tx,
                &db::local_only_key("desktop", "private"),
                "true",
            )?)
        })
        .unwrap();
        records::exchange(&a, &b);
        assert_eq!(fs::read(b.ctx.layout.base.join(shared)).unwrap(), b"shared");
        assert!(!b.ctx.layout.base.join(key).exists());
        assert!(db::read(a.ctx.db(), |tx| db::state_get(
            tx,
            records::REGISTER,
            &format!("workspace/{key}")
        ))
        .unwrap()
        .is_none());
    }

    #[test]
    fn public_file_roundtrip_rename_delete_restore_and_reject_escapes() {
        let (mut a, mut b) = (Device::new(), Device::new());
        for d in [&mut a, &mut b] {
            d.settings.scopes.workspace = true;
        }
        for key in [
            "desktop_prefs.json",
            "output/exports/chat.docx",
            "media/wxbot/desktop.png",
            "documents/cookies.txt",
            "files/secrets/log.md",
        ] {
            assert!(!accepts("workspace", key), "{key}");
        }
        let first = "output/notes/a.md";
        let renamed = "output/notes/b.md";
        let path = |d: &Device, key: &str| d.ctx.layout.base.join(key);
        rclaw_store::atomic_write(path(&a, first), b"first").unwrap();
        rclaw_store::atomic_write(path(&a, "config/private.md"), b"private").unwrap();
        records::exchange(&a, &b);
        assert_eq!(fs::read(path(&b, first)).unwrap(), b"first");
        assert!(!path(&b, "config/private.md").exists());
        fs::write(path(&b, first), b"second").unwrap();
        records::exchange(&b, &a);
        assert_eq!(fs::read(path(&a, first)).unwrap(), b"second");
        fs::rename(path(&a, first), path(&a, renamed)).unwrap();
        records::exchange(&a, &b);
        assert!(!path(&b, first).exists());
        assert_eq!(fs::read(path(&b, renamed)).unwrap(), b"second");
        fs::remove_file(path(&a, renamed)).unwrap();
        records::exchange(&a, &b);
        assert!(!path(&b, renamed).exists());
        assert!(versions(&a.ctx).unwrap().iter().any(|v| v.path == renamed));
        let id = versions(&b.ctx)
            .unwrap()
            .into_iter()
            .find(|entry| entry.path == renamed)
            .unwrap()
            .id;
        change_version(&b.ctx, &id, true).unwrap();
        records::exchange(&b, &a);
        assert_eq!(fs::read(path(&a, renamed)).unwrap(), b"second");
        for key in [
            "output/../config/x.md",
            "uploads/.env",
            "media/x.exe",
            "uploads/a\\..\\b.txt",
            "uploads/credentials.json",
            "HEARTBEAT.md",
        ] {
            assert!(!accepts("workspace", key), "{key}");
        }
    }
}
