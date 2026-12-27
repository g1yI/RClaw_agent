//! 各设备只发布自己的计数和信号。读侧汇总副本，不把别处的用量重新记回本机。
use super::{
    records::{self, Table},
    FilesReport,
};
use crate::{db, ids, publish::Settings, Ctx, Reload, Result, SyncError};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs};

const COUNTERS: [&str; 5] = [
    "use_count",
    "view_count",
    "patch_count",
    "success_count",
    "failure_count",
];

pub(super) fn validate(key: &str, v: &Value) -> Result<()> {
    if !ids::is_device_id(key)
        || !v.is_null()
            && (!v["counts"].as_object().is_some_and(|o| {
                o.iter().all(|(name, counts)| {
                    super::skills::is_skill_name(name)
                        && counts.as_array().is_some_and(|a| {
                            a.len() == COUNTERS.len() && a.iter().all(Value::is_u64)
                        })
                })
            }) || !v["signals"].as_array().is_some_and(|rows| {
                rows.len() <= 300
                    && rows.iter().all(|row| {
                        row["skills"].as_array().is_some_and(|names| {
                            names
                                .iter()
                                .all(|n| n.as_str().is_some_and(super::skills::is_skill_name))
                        }) && ["kind", "ts", "source", "detail"]
                            .iter()
                            .all(|&col| row[col].as_str().is_some_and(|text| text.len() <= 2048))
                    })
            }))
    {
        return Err(SyncError::invalid("技能使用记录不合规"));
    }
    Ok(())
}

pub(super) fn reconcile(ctx: &Ctx, s: &Settings, report: &mut FilesReport) -> Result<()> {
    let mut counts = BTreeMap::new();
    let usage = ctx.env.checked_path("skills/.usage.json")?;
    if usage.try_exists()? {
        let v: Value = serde_json::from_slice(&fs::read(usage)?)?;
        if let Some(skills) = v["skills"].as_object() {
            for (name, skill) in skills {
                if super::skills::is_skill_name(name) {
                    counts.insert(
                        name.clone(),
                        COUNTERS.map(|c| skill[c].as_u64().unwrap_or_default()),
                    );
                }
            }
        }
    }
    let path = ctx.env.checked_path("skills/.signals.jsonl")?;
    let mut signals = Vec::new();
    if path.try_exists()? {
        for line in fs::read_to_string(path)?.lines().rev().take(300) {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some((channel, chat)) = v["source"].as_str().and_then(|v| v.split_once(':')) else {
                continue;
            };
            if !db::read(ctx.db(), |tx| {
                crate::publish::eligible(tx, s, channel, chat)
            })? {
                continue;
            }
            let mut signal = json!({"ts":v["ts"],"kind":v["kind"],"skills":v["skills"],"source":"sync","detail":""});
            signal["detail"] = records::clean_text(v["detail"].as_str().unwrap_or_default()).into();
            signals.push(signal);
        }
        signals.reverse();
    }
    let value = if counts.is_empty() && signals.is_empty() {
        Value::Null
    } else {
        json!({"counts":counts,"signals":signals})
    };
    validate(&s.device, &value)?;
    db::write(ctx.db(), |tx| {
        let mut table = Table {
            conn: tx,
            settings: s,
            domain: "skill-activity",
            reload: Reload::Skills,
            report,
        };
        table.sync(&s.device, value, |_| Ok(false))?;
        for row in super::unhandled(tx, records::REGISTER, "skill-activity/")? {
            if let crate::op::Op::RecordSet { key, value, .. } = row.op {
                if !s.is_me(&key) {
                    let path = ctx
                        .env
                        .checked_path(&format!("skills/.reports/{key}.json"))?;
                    if !value.is_null() {
                        rclaw_store::atomic_write_private(path, &serde_json::to_vec(&value)?)?;
                    } else if path.try_exists()? {
                        fs::remove_file(path)?;
                    }
                    report.reload.insert(Reload::Skills);
                    report.applied += 1;
                }
                super::mark(tx, records::REGISTER, &row.key, &row.hlc, super::HANDLED)?;
            }
        }
        Ok(())
    })
}
