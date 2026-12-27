//! 微信原生历史与通讯录只做可检索的副本，不写入接收端的入站去重库、路由或授权表。
use super::{
    records::{self, Table},
    FilesReport,
};
use crate::{
    crypto::sha256_hex,
    db, ids, map,
    publish::{eligible, Settings},
    Ctx, Reload, Result, SyncError,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub kind: String,
    pub chat: String,
    pub sender: String,
    pub text: String,
    pub at: i64,
    pub archived: bool,
    pub sid: Option<String>,
}

pub(super) fn validate(key: &str, value: &Value) -> Result<()> {
    if !key.split_once('/').is_some_and(|(owner, rest)| {
        ids::is_device_id(owner)
            && rest.split_once('/').is_some_and(|(bucket, id)| {
                matches!(
                    bucket,
                    "messages" | "friends" | "groups" | "official_accounts" | "all"
                ) && ids::is_digest(id)
            })
    }) || (!value.is_null()
        && !serde_json::from_value::<Entry>(value.clone()).is_ok_and(|e| {
            e.kind.len() <= 64
                && e.text.len() <= 1024 * 1024
                && e.sender.len() <= 512
                && ids::valid_session_key("wxbot", &e.chat)
                && e.sid.as_ref().is_none_or(|v| ids::is_sid(v))
        }))
    {
        return Err(SyncError::invalid("通道历史内容不合规"));
    }
    Ok(())
}

fn retract(table: &mut Table<'_>, key: &str) -> Result<()> {
    table.conn.execute("DELETE FROM sync_outbox WHERE json_extract(op,'$.domain')='wxbot' AND json_extract(op,'$.key')=?1 AND json_type(op,'$.value')!='null'",[key])?;
    table.sync(key, Value::Null, |_| Ok(false))
}

pub(super) fn withdraw_private(conn: &Connection, s: &Settings, chat: &str) -> Result<()> {
    let mut stmt=conn.prepare("SELECT key FROM sync_state WHERE scope=?1 AND key GLOB ?2 AND json_extract(value,'$.op.value.chat')=?3")?;
    let keys = stmt
        .query_map(
            rusqlite::params![records::REGISTER, format!("wxbot/{}/*", s.device), chat],
            |r| r.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut table = Table {
        conn,
        settings: s,
        domain: "wxbot",
        reload: Reload::Projects,
        report: &mut FilesReport::default(),
    };
    for name in keys {
        if let Some(key) = name.strip_prefix("wxbot/") {
            retract(&mut table, key)?;
        }
    }
    Ok(())
}

fn reconcile_entries(
    tx: &Connection,
    s: &Settings,
    bucket: &str,
    rows: &BTreeMap<String, Entry>,
    report: &mut FilesReport,
) -> Result<()> {
    let prefix = format!("{}/{bucket}/", s.device);
    let mut pending: BTreeSet<_> = db::state_keys(tx, records::BASE, &format!("wxbot/{prefix}"))?
        .into_iter()
        .filter_map(|k| k.strip_prefix("wxbot/").map(String::from))
        .collect();
    let mut table = Table {
        conn: tx,
        settings: s,
        domain: "wxbot",
        reload: Reload::Projects,
        report,
    };
    for (id, entry) in rows {
        if !eligible(tx, s, "wxbot", &entry.chat)? {
            continue;
        }
        let key = format!("{prefix}{id}");
        let mut item = entry.clone();
        item.sid = map::session_map_by_key(tx, "wxbot", &item.chat)?.map(|session| session.sid);
        let value = serde_json::to_value(item)?;
        if validate(&key, &value).is_err() {
            continue;
        }
        pending.remove(&key);
        table.sync(&key, value, |_| Ok(false))?;
    }
    for key in pending {
        retract(&mut table, &key)?;
    }
    Ok(())
}

pub(super) fn reconcile(ctx: &Ctx, s: &Settings, report: &mut FilesReport) -> Result<()> {
    let path = ctx.env.checked_path("media/wxbot/message_index.db")?;
    if !path.try_exists()? {
        return Ok(());
    }
    let native = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = native.prepare(
        "SELECT dedup_key,chat_id,sender,text,create_time,archived,kind FROM inbound_messages",
    )?;
    let mut entries = BTreeMap::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id = sha256_hex(row.get::<_, String>(0)?.as_bytes());
        entries.insert(
            id,
            Entry {
                chat: row.get(1)?,
                sender: records::clean_text(&row.get::<_, String>(2)?),
                text: records::clean_text(&row.get::<_, String>(3)?),
                at: row.get(4)?,
                archived: row.get(5)?,
                kind: row.get(6)?,
                sid: None,
            },
        );
    }
    db::write(ctx.db(), |tx| {
        reconcile_entries(tx, s, "messages", &entries, report)
    })
}

pub(crate) fn contacts(
    ctx: &Ctx,
    s: &Settings,
    bucket: &str,
    rows: Vec<(String, String, String, String)>,
) -> Result<()> {
    if !matches!(bucket, "friends" | "groups" | "official_accounts" | "all") {
        return Err(SyncError::invalid("联系人类型无效"));
    }
    let mut entries = BTreeMap::new();
    for (wxid, nickname, custom, remark) in rows {
        let kind = if bucket == "groups" || wxid.ends_with("@chatroom") {
            "group"
        } else {
            "user"
        };
        let chat = format!("{kind}:{wxid}");
        entries.insert(
            sha256_hex(chat.as_bytes()),
            Entry {
                chat,
                kind: "contact".into(),
                sender: records::clean_text(&nickname),
                text: records::clean_text(format!("{remark} {custom}").trim()),
                at: 0,
                archived: false,
                sid: None,
            },
        );
    }
    db::write(ctx.db(), |tx| {
        reconcile_entries(tx, s, bucket, &entries, &mut FilesReport::default())
    })
}

pub(crate) fn list(ctx: &Ctx, offset: u32, contacts: bool) -> Result<Vec<Entry>> {
    db::read(ctx.db(), |conn| {
        let mut stmt=conn.prepare("SELECT json_extract(value,'$.op.value') FROM sync_state
            WHERE scope=?1 AND key GLOB 'wxbot/*' AND json_type(value,'$.op.value')='object'
              AND (key NOT GLOB 'wxbot/*/messages/*')=?2 ORDER BY json_extract(value,'$.op.value.at') DESC,key LIMIT 50 OFFSET ?3")?;
        let mut rows = stmt.query(rusqlite::params![records::REGISTER, contacts, offset])?;
        let mut entries = vec![];
        while let Some(row) = rows.next()? {
            entries.push(serde_json::from_str(&row.get::<_, String>(0)?)?)
        }
        Ok(entries)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Device;
    #[test]
    fn wxbot_projection_does_not_inject_inbound_events() {
        let (mut a, mut b) = (Device::new(), Device::new());
        for d in [&mut a, &mut b] {
            d.settings.scopes.channel_data = true;
            d.settings.channels.push("wxbot".into());
        }
        let path = a.ctx.layout.base.join("media/wxbot/message_index.db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let native = Connection::open(path).unwrap();
        native.execute_batch("CREATE TABLE inbound_messages(dedup_key,chat_id,sender,text,create_time,archived,kind);
            INSERT INTO inbound_messages VALUES('id','group:account:abc@chatroom','from','test',1,1,'text');").unwrap();
        records::exchange(&a, &b);
        assert_eq!(
            list(&b.ctx, 0, false).unwrap()[0].chat,
            "group:account:abc@chatroom"
        );
        assert!(!b
            .ctx
            .layout
            .base
            .join("media/wxbot/message_index.db")
            .exists());
        db::write(a.ctx.db(), |tx| {
            withdraw_private(tx, &a.settings, "group:account:abc@chatroom")
        })
        .unwrap();
        assert!(list(&a.ctx, 0, false).unwrap().is_empty());
        native.execute("DELETE FROM inbound_messages", []).unwrap();
        records::exchange(&a, &b);
        assert!(list(&b.ctx, 0, false).unwrap().is_empty());
    }
}
