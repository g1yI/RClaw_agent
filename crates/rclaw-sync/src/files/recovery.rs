//! 运行检查点只写到接收区。用户在本机核对脚本后才能显式导入。
use super::{history, portable, records};
use crate::{db, ids, op::Op, publish::Settings, Ctx, Result, SyncError};
use rclaw_store::workflow_copy::{Checkpoint, Effect};
use rusqlite::{Connection, OptionalExtension};
use std::fs;

pub(super) fn checkpoint(tx: &Connection, id: &str) -> Result<Option<Vec<u8>>> {
    let Some(mut point)=tx.query_row("SELECT label,script_generation,snapshot_hash
        FROM workflow_run WHERE run_id=?1 AND status='stopped' AND legacy=0 AND resumable=1 AND superseded_by IS NULL
        AND NOT EXISTS(SELECT 1 FROM workflow_process WHERE run_id=?1 AND state IN ('running','unknown'))",[id],|r|{
        Ok(Checkpoint{label:r.get(0)?,generation:r.get(1)?,snapshot_hash:r.get(2)?,
            args:serde_json::Value::Null,effects:vec![],versions:vec![],replay:vec![]})
    }).optional()? else{return Ok(None)};
    let config: String = tx.query_row(
        "SELECT execution_config FROM workflow_run WHERE run_id=?1",
        [id],
        |r| r.get(0),
    )?;
    point.args = serde_json::from_str::<serde_json::Value>(&config)?["args"].take();
    let mut stmt=tx.prepare("SELECT effect_key,call_index,op,is_write,args_hash,status,result FROM workflow_effect WHERE run_id=?1 ORDER BY call_index,effect_key")?;
    point.effects = stmt
        .query_map([id], |r| {
            Ok(Effect {
                key: r.get(0)?,
                index: r.get(1)?,
                op: r.get(2)?,
                write: r.get(3)?,
                args_hash: r.get(4)?,
                status: r.get(5)?,
                result: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut versions=tx.prepare("SELECT script_generation,hash,parent_hash,replay_prefix FROM workflow_script_version WHERE run_id=?1 ORDER BY script_generation")?;
    point.versions = versions
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut events = tx.prepare(
        "SELECT seq,payload FROM journal_event WHERE kind='workflow' AND stream=?1
        AND EXISTS(SELECT 1 FROM workflow_run WHERE run_id=?1 AND cache_closed=0) ORDER BY seq",
    )?;
    let mut rows = events.query([id])?;
    while let Some(row) = rows.next()? {
        if let Ok(event) = serde_json::from_str(&row.get::<_, String>(1)?) {
            point.replay.push((row.get(0)?, event));
        }
    }
    let text = serde_json::to_string(&point)?;
    if records::clean_text(&text) != text {
        return Ok(None);
    }
    Ok(Some(text.into_bytes()))
}

pub(super) fn private_file(tx: &Connection, s: &Settings, rel: &str) -> Result<bool> {
    let mut parts = rel.split('/');
    if parts.next() == Some("workflows") {
        let mut sources=tx.prepare("SELECT session_key FROM workflow_run WHERE source_path IS NOT NULL
            AND (replace(source_path,'\\','/')=?1 COLLATE NOCASE OR substr(replace(source_path,'\\','/'),-length(?1)-1)='/'||?1 COLLATE NOCASE)")?;
        for source in sources.query_map([rel], |r| r.get::<_, String>(0))? {
            if let Some((channel, chat)) = source?.split_once('/') {
                if history::private(tx, s, channel, chat)? {
                    return Ok(true);
                }
            }
        }
        return Ok(false);
    }
    let id = parts.next().unwrap_or_default();
    let source: Option<String> = tx
        .query_row(
            "SELECT session_key FROM workflow_run WHERE run_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    match source.as_deref() {
        Some("") => Ok(false),
        Some(source) => match source.split_once('/') {
            Some((channel, chat)) => history::private(tx, s, channel, chat),
            None => Ok(true),
        },
        None => Ok(true),
    }
}

pub(super) fn retract_private(
    conn: &Connection,
    s: &Settings,
    report: &mut super::FilesReport,
) -> Result<()> {
    for key in records::keys(conn, "workflow-file")? {
        if let Some((from, rel)) = key.split_once('/') {
            if s.is_me(from) && private_file(conn, s, rel)? {
                portable::withdraw(conn, s, "workflow-file", &key, report)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn received(ctx: &Ctx, s: &Settings) -> Result<Vec<String>> {
    db::read(ctx.db(), |c| {
        let mut result = vec![];
        for key in db::state_keys(c, records::REGISTER, "workflow-file/")? {
            let name = &key["workflow-file/".len()..];
            if !name.ends_with(".dwf.js")
                || name.split_once('/').is_none_or(|(from, _)| s.is_me(from))
            {
                continue;
            }
            if matches!(
                super::row(c, records::REGISTER, &key)?.map(|r| r.op),
                Some(Op::RecordSet {
                    value: serde_json::Value::Object(_),
                    ..
                })
            ) {
                result.push(name.to_owned());
            }
        }
        Ok(result)
    })
}

pub(crate) fn load(ctx: &Ctx, s: &Settings, key: &str) -> Result<(String, Option<Checkpoint>)> {
    let invalid = || SyncError::invalid("工作流脚本未收到、校验失败或已被撤回");
    let (device, rel) = key.split_once('/').ok_or_else(invalid)?;
    if s.is_me(device) || !ids::is_device_id(device) || !rel.ends_with(".dwf.js") {
        return Err(invalid());
    }
    let read = |name: &str| -> Result<Option<Vec<u8>>> {
        portable::validate("workflow-file", name, &serde_json::Value::Null)?;
        let path = ctx.env.checked_path(&format!("sync/received/{name}"))?;
        let registered = db::read(ctx.db(), |c| {
            super::row(c, records::REGISTER, &format!("workflow-file/{name}"))
        })?;
        let Some(super::Row {
            origin,
            op: Op::RecordSet { value, .. },
            ..
        }) = registered
        else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        if origin != device || !path.is_file() || path.metadata()?.len() > s.attachment_max {
            return Err(invalid());
        }
        let bytes = fs::read(path)?;
        let digest = db::read(ctx.db(), |c| db::state_get(c, "received-digest", name))?;
        if digest.as_ref().and_then(|r| r.value.as_deref())
            != Some(&crate::crypto::sha256_hex(&bytes))
            || digest.as_ref().and_then(|r| r.hash.as_deref())
                != Some(&crate::crypto::sha256_hex(value.to_string().as_bytes()))
        {
            return Err(invalid());
        }
        Ok(Some(bytes))
    };
    let script = String::from_utf8(read(key)?.ok_or_else(invalid)?).map_err(|_| invalid())?;
    let mut state = None;
    if let Some((run, file)) = rel
        .strip_prefix("workflow-drafts/")
        .and_then(|v| v.split_once('/'))
    {
        if let Some(bytes) = read(&format!("{device}/workflow-drafts/{run}/recovery.json"))? {
            let point: Checkpoint = serde_json::from_slice(&bytes)?;
            if file == format!("g{}.dwf.js", point.generation) {
                state = Some(point)
            }
        }
    }
    Ok((script, state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Device;
    #[test]
    fn stopped_run_is_passive_verified_and_withdrawn_with_source() {
        let (mut a, mut b) = (Device::new(), Device::new());
        for d in [&mut a, &mut b] {
            d.settings.scopes.workflows = true;
            d.settings.scopes.workflow_files = true;
        }
        let script = "workflow-drafts/w1/g1.dwf.js";
        let saved = "workflows/sample.dwf.js";
        let key = format!("{}/{script}", a.settings.device);
        for path in [script, saved, "workflow-artifacts/w1/output.txt"] {
            rclaw_store::atomic_write(a.ctx.layout.base.join(path), b"return 2;").unwrap();
        }
        db::write(a.ctx.db(),|tx|{
            tx.execute_batch("INSERT INTO workflow_run(run_id,session_key,label,source_path,snapshot_hash,status,created_at,updated_at)
                VALUES('w1','desktop/local','example','root/workflows/sample.dwf.js','hash','stopped',1,2);
                INSERT INTO workflow_effect(run_id,effect_key,first_script_generation,last_exec_generation,call_index,op,is_write,args_hash,status,decision,created_at,updated_at)
                VALUES('w1','key',1,1,0,'write',1,'test','started','rerun',1,2);")?;
            Ok(())
        }).unwrap();
        records::exchange(&a, &b);
        assert_eq!(received(&b.ctx, &b.settings).unwrap().len(), 2);
        assert!(!b.ctx.layout.base.join(saved).exists());
        let (code, point) = load(&b.ctx, &b.settings, &key).unwrap();
        assert_eq!(code, "return 2;");
        let point = point.unwrap();
        assert_eq!(point.effects.len(), 1);
        assert!(!serde_json::to_string(&point).unwrap().contains("rerun"));
        let received_path = b.ctx.paths.root.join("received").join(&key);
        fs::write(&received_path, b"return 3;").unwrap();
        assert!(load(&b.ctx, &b.settings, &key).is_err());
        db::write(a.ctx.db(), |tx| {
            rclaw_store::sync_db::kv_put(tx, &db::local_only_key("desktop", "local"), "true")?;
            history::withdraw_private(tx, &a.settings, "desktop", "local")
        })
        .unwrap();
        records::exchange(&a, &b);
        assert!(received(&b.ctx, &b.settings).unwrap().is_empty());
        assert!(!received_path.exists());
        assert!(a.ctx.layout.base.join(saved).exists());
    }
}
