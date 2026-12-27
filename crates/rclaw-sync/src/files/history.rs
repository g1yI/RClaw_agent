//! 定时任务回执和已结束的工作流。接收端只读寄存器，不写调度表、执行日志或通知队列。
use super::{records, FilesReport};
use crate::{
    crypto::sha256_hex,
    db,
    error::{Result, SyncError},
    ids,
    op::Op,
    publish::Settings,
    Ctx, Reload,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    pub id: String,
    pub title: String,
    pub status: String,
    pub at: i64,
    pub text: String,
    pub steps: Vec<(String, String)>,
    #[serde(skip_deserializing, skip_serializing_if = "String::is_empty", default)]
    pub device: String,
}

fn clean(text: &str, limit: usize) -> String {
    let mut clean = records::clean_text(text);
    if clean.len() > limit {
        let mut at = limit - 3;
        while !clean.is_char_boundary(at) {
            at -= 1;
        }
        clean.truncate(at);
        clean.push('…');
    }
    clean
}

pub(super) fn validate(domain: &str, key: &str, value: &Value) -> Result<()> {
    if !ids::is_digest(key) {
        return Err(SyncError::invalid("执行记录标识无效"));
    }
    if value.is_null() && domain == "workflow" {
        return Ok(());
    }
    let item = serde_json::from_value::<History>(value.clone())
        .map_err(|_| SyncError::invalid("执行记录格式无效"))?;
    let valid_status = if domain == "workflow" {
        matches!(item.status.as_str(), "completed" | "errored" | "stopped")
    } else {
        item.steps.is_empty() && matches!(item.status.as_str(), "success" | "warning")
    };
    if item.id.len() > 512
        || item.title.len() > 1024
        || item.text.len() > 256 * 1024
        || item.at <= 0
        || !valid_status
        || item.steps.len() > 512
        || item
            .steps
            .iter()
            .any(|(op, status)| op.len() > 256 || status.len() > 64)
    {
        return Err(SyncError::invalid("执行记录内容无效"));
    }
    Ok(())
}

pub(crate) fn cron_result(
    conn: &Connection,
    s: &Settings,
    id: &str,
    name: &str,
    text: &str,
    success: bool,
) -> Result<()> {
    let key = ids::random_hex::<32>();
    let item = History {
        id: clean(id, 512),
        title: clean(name, 1024),
        text: clean(text, 256 * 1024),
        at: rclaw_store::db::now_ms(),
        status: if success { "success" } else { "warning" }.into(),
        steps: vec![],
        device: String::new(),
    };
    super::publish(
        conn,
        s,
        records::REGISTER,
        &format!("cron-result/{key}"),
        &Op::RecordSet {
            domain: "cron-result".into(),
            key,
            value: serde_json::to_value(item)?,
        },
    )
}

fn workflows(conn: &Connection, s: &Settings, report: &mut FilesReport) -> Result<()> {
    let mut table = records::Table {
        conn,
        settings: s,
        domain: "workflow",
        reload: Reload::Workflows,
        report,
    };
    // updated_at 是工作流写入时间。未变化的运行不读取结果大字段。
    let mut stmt = conn.prepare("SELECT run_id,updated_at FROM workflow_run WHERE status IN ('completed','errored','stopped')")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let run: String = row.get(0)?;
        let at: i64 = row.get(1)?;
        let key = sha256_hex(run.as_bytes());
        if db::state_get(conn, "workflow-time", &key)?
            .and_then(|r| r.value)
            .as_deref()
            == Some(&at.to_string())
        {
            continue;
        }
        let (title, status, text): (String, String, String) = conn.query_row("SELECT label,status,coalesce(nullif(error,''),result_json,stop_reason,'') FROM workflow_run WHERE run_id=?1", [&run], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        let mut effects = conn.prepare(
            "SELECT op,status FROM workflow_effect WHERE run_id=?1 ORDER BY call_index LIMIT 512",
        )?;
        let steps = effects
            .query_map([&run], |r| {
                Ok((
                    clean(&r.get::<_, String>(0)?, 256),
                    clean(&r.get::<_, String>(1)?, 64),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let item = History {
            id: clean(&run, 512),
            title: clean(&title, 1024),
            at,
            status,
            text: clean(&text, 256 * 1024),
            steps,
            device: String::new(),
        };
        table.sync(&key, serde_json::to_value(item)?, |_| Ok(false))?;
        db::state_put(
            conn,
            "workflow-time",
            &key,
            db::HLC_ZERO,
            None,
            Some(&at.to_string()),
        )?;
    }
    // 只按本机明确的删除记录撤回，同名的远端运行、尚未结束的本机运行都不推断删除。
    let mut deleted = conn.prepare("SELECT run_id FROM workflow_deleted")?;
    for run in deleted.query_map([], |r| r.get::<_, String>(0))? {
        let key = sha256_hex(run?.as_bytes());
        if db::state_get(conn, "workflow-time", &key)?.is_some() {
            table.sync(&key, Value::Null, |_| Ok(false))?;
            db::state_del(conn, "workflow-time", &key)?;
        }
    }
    Ok(())
}

pub(super) fn reconcile(ctx: &Ctx, s: &Settings, report: &mut FilesReport) -> Result<()> {
    db::write(ctx.db(), |tx| {
        if s.scopes.workflows {
            workflows(tx, s, report)?
        }
        for (domain, enabled, reload) in [
            ("workflow", s.scopes.workflows, Reload::Workflows),
            (
                "cron-result",
                s.scopes.cron_results && s.scopes.cron,
                Reload::Cron,
            ),
        ] {
            if !enabled {
                continue;
            }
            let n = tx.execute(
                "UPDATE sync_state SET hash=?1 WHERE scope=?2 AND key GLOB ?3 AND hash IS NULL",
                rusqlite::params![super::HANDLED, records::REGISTER, format!("{domain}/*")],
            )?;
            if n > 0 {
                report.applied += n;
                report.reload.insert(reload);
            }
        }
        Ok(())
    })
}

/// 分页按执行时间倒序读取，设备展示名始终由本机设备表解析。
pub(crate) fn list(conn: &Connection, domain: &str, offset: u32) -> Result<Vec<History>> {
    let mut stmt = conn.prepare(
        "SELECT value FROM sync_state WHERE scope=?1 AND key GLOB ?2 AND json_type(value,'$.op.value')='object'
         ORDER BY json_extract(value,'$.op.value.at') DESC,key DESC LIMIT 30 OFFSET ?3",
    )?;
    let mut rows = stmt.query(rusqlite::params![
        records::REGISTER,
        format!("{domain}/*"),
        offset
    ])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let stored: super::Stored = serde_json::from_str(&row.get::<_, String>(0)?)?;
        if let Op::RecordSet { value, .. } = stored.op {
            let mut item: History = serde_json::from_value(value)?;
            item.device = db::device_label(conn, &stored.origin)?;
            out.push(item);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Device;
    #[test]
    fn results_are_read_only_and_workflow_deletion_propagates() {
        let (mut a, mut b) = (Device::new(), Device::new());
        for d in [&mut a, &mut b] {
            d.settings.scopes.cron = true;
            d.settings.scopes.cron_results = true;
            d.settings.scopes.workflows = true;
        }
        db::write(a.ctx.db(), |tx| {
            cron_result(tx, &a.settings, "j", "检查", "执行完毕", true)?;
            tx.execute(
                "INSERT INTO workflow_run(run_id,label,status,created_at,updated_at,cwd,result_json)
             VALUES ('r','日报','completed',1,2,'private','report'),('running','执行中','running',1,2,'private',NULL)",
                [],
            )?;
            tx.execute(
                "INSERT INTO workflow_effect(run_id,effect_key,first_script_generation,last_exec_generation,call_index,op,args_hash,status,created_at,updated_at) VALUES('r','step',1,1,1,'report','args','done',1,2)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        records::exchange(&a, &b);
        db::read(b.ctx.db(), |conn| {
            assert_eq!(list(conn, "cron-result", 0)?[0].text, "执行完毕");
            let history = list(conn, "workflow", 0)?;
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].steps[0].0, "report");
            assert_eq!(history[0].text, "report");
            assert_eq!(
                conn.query_row("SELECT count(*) FROM workflow_run", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            Ok(())
        })
        .unwrap();
        db::write(a.ctx.db(), |tx| {
            tx.execute("DELETE FROM workflow_run WHERE run_id='r'", [])?;
            tx.execute("INSERT INTO workflow_deleted VALUES('r',3)", [])?;
            Ok(())
        })
        .unwrap();
        records::exchange(&a, &b);
        assert!(db::read(b.ctx.db(), |c| list(c, "workflow", 0))
            .unwrap()
            .is_empty());
    }
}
