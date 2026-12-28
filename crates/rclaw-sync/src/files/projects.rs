//! 项目用随机标识匹配；成员用会话分支匹配。目录绑定永远由本机管理。
use std::collections::BTreeMap;

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    records::{self, Table},
    FilesReport,
};
use crate::{attach::now_ms, db, ids, map, publish::Settings, Ctx, Reload, Result, SyncError};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    name: String,
    position: i64,
    pinned: bool,
    deleted_at: Option<i64>,
    created_at: i64,
}

pub(super) fn validate(domain: &str, key: &str, value: &Value) -> Result<()> {
    let valid = if domain == "member" {
        key.split_once('/')
            .is_some_and(|(sid, gid)| ids::is_sid(sid) && (gid == "root" || ids::is_gid(gid)))
            && (value.is_null() || value.as_str().is_some_and(ids::is_sid))
    } else {
        ids::is_sid(key)
            && serde_json::from_value::<Project>(value.clone()).is_ok_and(|p| {
                !p.name.trim().is_empty() && p.name.len() <= 4096 && !p.name.contains('\0')
            })
    };
    if !valid {
        return Err(SyncError::invalid("项目记录不合规"));
    }
    Ok(())
}

pub(super) fn reconcile(ctx: &Ctx, s: &Settings, report: &mut FilesReport) -> Result<()> {
    db::write(ctx.db(), |tx| {
        let mut projects = BTreeMap::new();
        let mut stmt =
            tx.prepare("SELECT id,name,position,pinned,deleted_at,created_at FROM project")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                Project {
                    name: records::clean_text(&r.get::<_, String>(1)?),
                    position: r.get(2)?,
                    pinned: r.get(3)?,
                    deleted_at: r.get(4)?,
                    created_at: r.get(5)?,
                },
            ))
        })? {
            let (id, project) = row?;
            let key = format!("project-uid/{id}");
            let uid = match db::kv_json::<String>(tx, &key)? {
                Some(uid) => uid,
                None => {
                    let uid = ids::new_sid();
                    db::kv_put_json(tx, &key, &uid)?;
                    uid
                }
            };
            projects.insert(uid, (id, project));
        }
        let mut table = Table {
            conn: tx,
            settings: s,
            domain: "project",
            reload: Reload::Projects,
            report,
        };
        let mut keys = records::keys(tx, "project")?;
        keys.extend(projects.keys().cloned());
        let mut ids = BTreeMap::new();
        for key in keys {
            let mut id = projects.get(&key).map(|p| p.0);
            let local = serde_json::to_value(projects.get(&key).map(|(_, p)| p))?;
            table.sync(&key, local, |value| {
                let p: Project = serde_json::from_value(value.clone())?;
                if let Some(id) = id {
                    tx.execute(
                        "UPDATE project SET name=?1,position=?2,pinned=?3,deleted_at=?4,updated_at=?5 WHERE id=?6",
                        params![p.name, p.position, p.pinned, p.deleted_at, now_ms(), id],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO project(name,position,pinned,deleted_at,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6)",
                        params![p.name, p.position, p.pinned, p.deleted_at, p.created_at, now_ms()],
                    )?;
                    id = Some(tx.last_insert_rowid());
                    db::kv_put_json(tx, &format!("project-uid/{}", tx.last_insert_rowid()), &key)?;
                }
                Ok(true)
            })?;
            if let Some(id) = id {
                ids.insert(key, id);
            }
        }

        table.domain = "member";
        for session in map::all_sessions(tx)? {
            if session.chat_id.starts_with("bot-") || session.channel != "desktop" {
                continue;
            }
            let channel = &session.channel;
            let chat = &session.chat_id;
            let id = session.session_id;
            let member: Option<i64> = tx
                .query_row("SELECT project_id FROM project_member WHERE channel=?1 AND chat_id=?2 AND record_id=?3", params![channel, chat, id], |row| row.get(0))
                .optional()?;
            let local = match member {
                Some(id) => {
                    serde_json::to_value(db::kv_json::<String>(tx, &format!("project-uid/{id}"))?)?
                }
                None => Value::Null,
            };
            table.session(&session, local, |value| {
                if let Some(uid) = value.as_str() {
                    let Some(pid) = ids.get(uid) else { return Ok(false) };
                    tx.execute(
                        "INSERT INTO project_member(project_id,channel,chat_id,record_id,added_at) VALUES(?1,?2,?3,?4,?5)
                        ON CONFLICT(channel,chat_id) DO UPDATE SET project_id=excluded.project_id,record_id=excluded.record_id,added_at=excluded.added_at",
                        params![pid, channel, chat, id, now_ms()],
                    )?;
                } else {
                    tx.execute("DELETE FROM project_member WHERE channel=?1 AND chat_id=?2 AND record_id=?3", params![channel, chat, id])?;
                }
                rclaw_store::project::bump_membership_version_tx(tx, channel, chat)?;
                Ok(true)
            })?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Device;
    use rclaw_core::{Message, Role};
    use rclaw_store::project::ProjectStore;
    use records::exchange;

    #[test]
    fn projects_use_portable_keys_and_never_copy_directory_bindings() {
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.projects = true;
        b.settings.scopes.projects = true;
        let pa = ProjectStore::new(a.ctx.db().clone());
        let pb = ProjectStore::new(b.ctx.db().clone());
        let dir = a.ctx.layout.base.to_str().unwrap();
        let first = pa.create("项目", Some(dir)).unwrap();
        let second = pa.create("另一个", None).unwrap();
        pa.pin(first.id, true).unwrap();
        pa.reorder(&[first.id, second.id]).unwrap();
        pb.create("独立", None).unwrap();
        a.sessions()
            .append("desktop", "chat", &Message::plain(Role::User, "一"))
            .unwrap();
        let id = a
            .sessions()
            .session_row_id("desktop", "chat")
            .unwrap()
            .unwrap();
        pa.set_member(Some(first.id), "desktop", "chat", id, None)
            .unwrap();
        exchange(&a, &b);
        let list = pb.list(false).unwrap();
        let copy = list.iter().find(|p| p.name == "项目").unwrap();
        assert_ne!(copy.id, first.id);
        assert!(copy.pinned && copy.dir.is_none());
        assert_eq!(copy.members[0].chat_id, "chat");
        assert_eq!(pb.membership_version("desktop", "chat").unwrap(), 1);
        pb.delete(copy.id).unwrap();
        exchange(&b, &a);
        assert!(pa.get(first.id).unwrap().deleted_at.is_some());
        pb.restore(copy.id).unwrap();
        pb.set_member(
            None,
            "desktop",
            "chat",
            copy.members[0].record_id,
            Some(copy.id),
        )
        .unwrap();
        exchange(&b, &a);
        let restored = pa.get(first.id).unwrap();
        assert!(restored.deleted_at.is_none() && restored.members.is_empty());
        assert_eq!(restored.dir.as_deref(), Some(dir));
        assert_eq!(pa.membership_version("desktop", "chat").unwrap(), 2);
    }

    #[test]
    fn pending_summary_is_removed_when_a_session_is_withdrawn() {
        let mut a = Device::new();
        a.settings.scopes.summaries = true;
        crate::testing::seal_all(&a);
        a.sessions()
            .append("desktop", "a", &Message::plain(Role::User, "尚未发布"))
            .unwrap();
        a.ctx
            .memory
            .write_session_summary("desktop", "a", "本机副本")
            .unwrap();
        crate::publish::scan_sessions(&a.ctx, &a.settings, true).unwrap();
        records::summaries(&a.ctx, &a.settings, &mut FilesReport::default()).unwrap();
        assert!(crate::testing::outbox(&a)
            .iter()
            .any(|v| v["domain"] == "summary"));
        a.sessions().delete_session("desktop", "a").unwrap();
        assert!(crate::testing::outbox(&a).is_empty());
        assert!(db::read(a.ctx.db(), |c| records::keys(c, "summary"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn bot_summary_lifecycle_uses_the_bot_directory() {
        let (mut a, mut b) = (Device::new(), Device::new());
        for d in [&mut a, &mut b] {
            d.settings.scopes.bot_chats = true;
            d.settings.scopes.summaries = true;
        }
        let chat = "bot-writer";
        rclaw_store::BotStore::new(&a.ctx.layout.base)
            .save(
                "writer",
                rclaw_store::BotDef {
                    title: "写手".into(),
                    description: "写作".into(),
                    persona: "写作".into(),
                    provider: None,
                    model: None,
                    effort: None,
                    denied_tools: vec![],
                },
            )
            .unwrap();
        a.sessions()
            .append("desktop", chat, &Message::plain(Role::User, "原文"))
            .unwrap();
        let store = |d: &Device| {
            rclaw_store::MemoryStore::new(rclaw_store::Layout::new(
                d.ctx.layout.base.join("bots/writer"),
            ))
        };
        store(&a)
            .write_session_summary("desktop", chat, "私聊摘要")
            .unwrap();
        exchange(&a, &b);
        assert!(store(&b)
            .read_session_summary("desktop", chat)
            .unwrap()
            .contains("私聊摘要"));
        assert!(b
            .ctx
            .memory
            .read_session_summary("desktop", chat)
            .unwrap()
            .is_empty());
        store(&b)
            .write_session_summary("desktop", chat, "修改")
            .unwrap();
        exchange(&b, &a);
        assert!(store(&a)
            .read_session_summary("desktop", chat)
            .unwrap()
            .contains("修改"));
        store(&a).remove_session_summary("desktop", chat).unwrap();
        exchange(&a, &b);
        assert!(store(&b)
            .read_session_summary("desktop", chat)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn detached_summary_never_creates_or_revives_a_chat() {
        let (mut a, mut b) = (Device::new(), Device::new());
        for d in [&mut a, &mut b] {
            d.settings.scopes.summaries = true;
        }
        let chat = "old_chat";
        let read = |d: &Device| d.ctx.memory.read_session_summary("desktop", chat).unwrap();
        a.ctx
            .memory
            .write_session_summary("desktop", chat, "旧摘要")
            .unwrap();
        exchange(&a, &b);
        assert!(read(&b).contains("旧摘要"));
        assert!(b
            .sessions()
            .session_row_id("desktop", chat)
            .unwrap()
            .is_none());
        b.ctx
            .memory
            .write_session_summary("desktop", chat, "修改")
            .unwrap();
        exchange(&b, &a);
        assert!(read(&a).contains("修改"));
        a.ctx
            .memory
            .remove_session_summary("desktop", chat)
            .unwrap();
        exchange(&a, &b);
        assert!(read(&b).is_empty());
        b.ctx
            .memory
            .write_session_summary("desktop", chat, "重新添加")
            .unwrap();
        exchange(&b, &a);
        assert!(read(&a).contains("重新添加"));
        a.sessions()
            .append("desktop", chat, &Message::plain(Role::User, "新会话"))
            .unwrap();
        exchange(&a, &b);
        assert!(read(&b).contains("重新添加"));
        a.sessions().delete_session("desktop", chat).unwrap();
        exchange(&a, &b);
        assert!(read(&b).is_empty());
        exchange(&a, &b);
        assert!(read(&b).is_empty());
    }

    #[test]
    fn summary_copies_follow_the_session_and_leave_history_intact() {
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.summaries = true;
        b.settings.scopes.summaries = true;
        a.sessions()
            .append("desktop", "a", &Message::plain(Role::User, "原文"))
            .unwrap();
        a.ctx
            .memory
            .write_session_summary("desktop", "a", "第一版")
            .unwrap();
        exchange(&a, &b);
        let text = b.ctx.memory.read_session_summary("desktop", "a").unwrap();
        assert!(text.contains("第一版"));
        b.ctx
            .memory
            .edit_summary_copy("desktop_a.md", &text, "第二版")
            .unwrap();
        exchange(&b, &a);
        assert_eq!(
            a.ctx.memory.read_session_summary("desktop", "a").unwrap(),
            "第二版"
        );
        a.ctx.memory.remove_session_summary("desktop", "a").unwrap();
        exchange(&a, &b);
        assert!(b.ctx.memory.summary_files().unwrap().is_empty());
        assert!(b
            .sessions()
            .session_row_id("desktop", "a")
            .unwrap()
            .is_some());
    }
}
