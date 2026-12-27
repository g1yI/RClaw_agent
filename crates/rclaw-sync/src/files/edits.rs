//! 历史更正只影响对话展示。分支、工具调用和文件检查点仍引用不可变的原消息。
use super::{records, HANDLED};
use crate::{
    db, map,
    op::Op,
    publish::{eligible, Settings},
    Result, SyncError,
};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::BTreeMap;

pub type Edits = BTreeMap<i64, Option<String>>;

pub(super) fn validate(domain: &str, key: &str, value: &Value) -> Result<()> {
    let valid = if domain == "group-edit" {
        key.rsplit_once('/').is_some_and(|(room, line)| {
            super::groups::validate("group", room, &Value::Null).is_ok()
                && line.split_once('-').is_some_and(|(seq, hash)| {
                    seq.len() == 20 && seq.parse::<u64>().is_ok() && crate::ids::is_digest(hash)
                })
        })
    } else {
        key.split_once('/')
            .is_some_and(|(sid, gid)| crate::ids::is_sid(sid) && crate::ids::is_gid(gid))
    };
    if !valid
        || !(value.is_null()
            || value
                .as_str()
                .is_some_and(|v| v.len() <= 65536 && records::clean_text(v) == v))
    {
        return Err(SyncError::invalid(
            "更正文本含敏感字段、超过 64 KiB 或消息标识无效",
        ));
    }
    Ok(())
}

// 映射来自本机，绝不直接接受界面传来的全局消息键。空字符串表示撤回，null 恢复原文。
pub(crate) fn exchange(
    conn: &Connection,
    s: &Settings,
    chat: &str,
    instance: Option<&str>,
    change: Option<(i64, Option<String>)>,
) -> Result<Edits> {
    let invalid = || SyncError::invalid("消息尚未同步或不在当前同步范围");
    let mut keys = BTreeMap::new();
    let (domain, prefix, session) = if let Some(instance) = instance {
        if !(s.scopes.sessions && s.scopes.bot_chats && s.scopes.bots) {
            return Err(invalid());
        }
        let room = format!("{chat}/{instance}");
        super::groups::validate("group", &room, &Value::Null)?;
        let prefix = format!("{room}/");
        for (key, row) in db::state_scan(conn, "group-seq", &prefix)? {
            if let (Ok(seq), Some(id)) = (key[prefix.len()..].parse::<i64>(), row.value) {
                keys.insert(seq, id);
            }
        }
        ("group-edit", prefix, None)
    } else {
        if !eligible(conn, s, "desktop", chat)? {
            return Err(invalid());
        }
        let Some(m) = map::session_map_by_key(conn, "desktop", chat)? else {
            return Err(invalid());
        };
        let mut stmt=conn.prepare_cached("SELECT y.message_id,y.gid FROM sync_msg y JOIN message m ON y.message_id=m.id WHERE y.session_id=?1 AND m.role IN ('user','assistant')")?;
        for pair in stmt.query_map([m.session_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })? {
            let (id, gid) = pair?;
            keys.insert(id, format!("{}/{gid}", m.sid));
        }
        (
            if chat.starts_with("bot-") {
                "bot-edit"
            } else {
                "message-edit"
            },
            format!("{}/", m.sid),
            Some(m.session_id),
        )
    };
    if let Some((id, text)) = change {
        let key = keys.get(&id).ok_or_else(invalid)?;
        let value = Value::from(text);
        validate(domain, key, &value)?;
        let op = Op::RecordSet {
            seen: vec![],
            domain: domain.into(),
            key: key.clone(),
            value,
        };
        let prepared = super::prepare(s, &op)?;
        let hlc = map::enqueue_text(conn, &s.device, session, &prepared.op)?;
        db::state_put(
            conn,
            records::REGISTER,
            &format!("{domain}/{key}"),
            &hlc,
            Some(HANDLED),
            Some(&prepared.stored),
        )?;
    }
    let mut values = BTreeMap::new();
    for (_, row) in db::state_scan(conn, records::REGISTER, &format!("{domain}/{prefix}"))? {
        if let Some(super::Stored {
            op:
                Op::RecordSet {
                    key,
                    value: Value::String(text),
                    ..
                },
            ..
        }) = row.json()
        {
            values.insert(key, text);
        }
    }
    Ok(keys
        .into_iter()
        .map(|(id, key)| (id, values.get(&key).cloned()))
        .collect())
}
