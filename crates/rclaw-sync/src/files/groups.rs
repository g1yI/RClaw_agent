//! 每个房间实例独立。房间设置按版本合并，发言按内容与序号去重并追加。
//! 不传播运行令牌、执行状态、内部编排会话和本机成员水位线。
use super::{
    records::{self, Table, REGISTER},
    FilesReport, HANDLED,
};
use crate::{crypto::sha256_hex, db, op::Op, publish::Settings, Ctx, Reload, Result, SyncError};
use rclaw_store::{GroupActivity, GroupLine, GroupRoom, GroupStore, WebMember};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    name: String,
    members: Vec<String>,
    web: Vec<WebMember>,
    created: i64,
    activities: Vec<GroupActivity>,
}
impl Header {
    fn of(room: &GroupRoom) -> Self {
        Self {
            name: records::clean_text(&room.name),
            members: room.members.clone(),
            web: room.web_members.clone(),
            created: room.created_ts,
            activities: room.activities.clone(),
        }
    }

    fn build(self, id: &str, instance: &str) -> Result<GroupRoom> {
        let mut room =
            GroupRoom::new_with_web(id, &self.name, self.members, self.web, self.created)?;
        room.instance_id = instance.into();
        room.activities = self.activities;
        Ok(room)
    }
}

fn room_key(room: &GroupRoom) -> String {
    format!("{}/{}", room.id, room.instance_id)
}

fn line_key(key: &str, line: &GroupLine) -> Result<String> {
    Ok(format!(
        "{key}/{:020}-{}",
        line.seq,
        sha256_hex(&serde_json::to_vec(line)?)
    ))
}

pub(super) fn validate(domain: &str, key: &str, value: &Value) -> Result<()> {
    let invalid = || SyncError::invalid("群聊记录不合规");
    let (id, suffix) = key.split_once('/').ok_or_else(invalid)?;
    let (instance, tail) = suffix.split_once('/').unwrap_or((suffix, ""));
    if !rclaw_store::is_valid_group_id(id)
        || instance.is_empty()
        || instance.len() > 100
        || !instance.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        || rclaw_store::redact::contains_pairing_code_in_chat_text(&value.to_string())
    {
        return Err(invalid());
    }
    if domain == "group" {
        if suffix != instance {
            return Err(invalid());
        }
        if !value.is_null() {
            let header: Header = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
            if header.activities.len() > rclaw_store::GROUP_ACTIVITY_MAX {
                return Err(invalid());
            }
            header.build(id, instance).map_err(|_| invalid())?;
        }
    } else {
        let line: GroupLine = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
        if tail.is_empty()
            || line.seq == 0
            || line_key(&format!("{id}/{instance}"), &line)? != key
            || line.who.len() > 1024
        {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) fn reconcile(ctx: &Ctx, s: &Settings, report: &mut FilesReport) -> Result<()> {
    let store = GroupStore::new(&ctx.layout.base);
    let mut keys = db::read(ctx.db(), |c| records::keys(c, "group"))?;
    for mut room in store.list() {
        if room.instance_id.is_empty() {
            room = store.get(&room.id)?;
            if room.running {
                continue;
            }
            store.save(&mut room)?;
        }
        keys.insert(room_key(&room));
    }
    for key in keys {
        let Some((id, _)) = key.split_once('/') else {
            continue;
        };
        let mut result = Ok(());
        if !ctx.host.when_chat_idle(Reload::Groups, id, &mut || {
            result = sync_room(ctx, s, report, &store, &key);
        }) {
            report.retry = true;
        }
        if let Err(error) = result {
            tracing::warn!("同步群聊 {key} 失败: {error}");
            report.retry = true;
        }
    }
    Ok(())
}

fn sync_room(
    ctx: &Ctx,
    s: &Settings,
    report: &mut FilesReport,
    store: &GroupStore,
    key: &str,
) -> Result<()> {
    let Some((id, instance)) = key.split_once('/') else {
        return Ok(());
    };
    let mut room = store.sync_read(id)?;
    if room.as_ref().is_some_and(|r| r.running) {
        report.retry = true;
        return Ok(());
    }
    let foreign = room.as_ref().is_some_and(|r| r.instance_id != instance);
    if foreign {
        room = None;
    }
    let local = serde_json::to_value(room.as_ref().map(Header::of))?;
    validate("group", key, &local)?;
    let prefix = format!("group-line/{key}/");
    // 用本地 next_seq 记录已经对比过的范围。第一次或热窗口滚动后才读归档。
    let cursor = db::read(ctx.db(), |c| {
        Ok(db::state_get(c, "group-cursor", key)?
            .and_then(|r| r.json::<u64>())
            .unwrap_or(1))
    })?;
    let mut outgoing = Vec::new();
    if let Some(current) = &room {
        let boundary = current.lines.first().map_or(current.next_seq, |l| l.seq);
        if cursor < boundary {
            outgoing.extend(
                store
                    .archived_lines(id, instance)?
                    .into_iter()
                    .filter(|l| l.seq >= cursor && l.seq < boundary),
            );
        }
        outgoing.extend(current.lines.iter().filter(|l| l.seq >= cursor).cloned());
    }
    db::write(ctx.db(), |tx| {
        let mut table = Table {
            conn: tx,
            settings: s,
            domain: "group",
            reload: Reload::Groups,
            report,
        };
        table.sync(key, local, |value| {
            if value.is_null() {
                if let Some(current) = room.as_ref() {
                    if !store.delete_checked(id, Some((instance, current.version)))? {
                        return Ok(false);
                    }
                }
                room = None;
                return Ok(true);
            }
            if foreign {
                return Ok(false);
            }
            let new = serde_json::from_value::<Header>(value.clone())?.build(id, instance)?;
            if let Some(current) = room.as_mut() {
                current.name = new.name;
                current.members = new.members;
                current.web_members = new.web_members;
                current.activities = new.activities;
                store.save(current)?;
            } else {
                let mut new = new;
                store.create(&mut new)?;
                room = Some(new);
            }
            Ok(true)
        })?;
        let Some(room) = room.as_mut() else {
            // 删除记录保留；删除实例的历史不能随快照复活。
            if matches!(
                super::row(tx, REGISTER, &format!("group/{key}"))?.map(|r| r.op),
                Some(Op::RecordSet {
                    value: Value::Null,
                    ..
                })
            ) {
                tx.execute(
                    "DELETE FROM sync_state WHERE scope=?1 AND key>=?2 AND key<?3",
                    rusqlite::params![REGISTER, prefix, format!("{prefix}~")],
                )?;
                db::state_del(tx, "group-cursor", key)?;
            }
            return Ok(());
        };
        let mut present = std::collections::BTreeSet::new();
        for mut line in outgoing {
            line.text = records::clean_text(&line.text);
            let line_id = line_key(key, &line)?;
            let value = serde_json::to_value(line)?;
            validate("group-line", &line_id, &value)?;
            let path = format!("group-line/{line_id}");
            if db::state_get(tx, REGISTER, &path)?.is_none() {
                super::publish(
                    tx,
                    s,
                    REGISTER,
                    &path,
                    &Op::RecordSet {
                        domain: "group-line".into(),
                        key: line_id,
                        value,
                    },
                )?;
                report.published += 1;
            }
            present.insert(path);
        }
        let mut pending = super::unhandled(tx, REGISTER, &prefix)?;
        pending.sort_by(|a, b| a.key.cmp(&b.key));
        let start = room.next_seq;
        for row in pending {
            if let Op::RecordSet { value, .. } = row.op {
                if !present.contains(&row.key) {
                    let line: GroupLine = serde_json::from_value(value)?;
                    room.push_line(&line.who, &line.text, line.ts);
                }
                super::mark(tx, REGISTER, &row.key, &row.hlc, HANDLED)?;
            }
        }
        if room.next_seq != start {
            store.save(room)?;
            report.applied += 1;
            report.reload.insert(Reload::Groups);
        }
        if cursor != room.next_seq {
            db::state_put_json(tx, "group-cursor", key, db::HLC_ZERO, &room.next_seq)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Device;
    use records::exchange;
    #[test]
    fn room_history_including_archive_edits_and_deletion_sync_without_running() {
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.bot_chats = true;
        b.settings.scopes.bot_chats = true;
        let (left, right) = (
            GroupStore::new(&a.ctx.layout.base),
            GroupStore::new(&b.ctx.layout.base),
        );
        let id = "fedcba98";
        let mut room =
            GroupRoom::new(id, "分组", vec!["writer".into(), "reader".into()], 1).unwrap();
        room.push_line("user", &format!("rclaw-pair-v1.{}", "x".repeat(90)), 0);
        for i in 1..502 {
            room.push_line("user", &format!("发言{i}"), i);
        }
        left.create(&mut room).unwrap();
        exchange(&a, &b);
        let mut r = right.get(id).unwrap();
        let archive = right.archived_lines(id, &r.instance_id).unwrap();
        assert_eq!(archive.len(), 2);
        assert_eq!(archive[0].text, "[REDACTED]");
        assert_eq!(r.lines.len(), 500);
        assert!(!r.running && r.run_marker.is_empty());
        r.name = "改名".into();
        r.push_line("bot:writer", "新内容", 503);
        right.save(&mut r).unwrap();
        exchange(&b, &a);
        let r = left.get(id).unwrap();
        assert_eq!(r.name, "改名");
        assert_eq!(r.lines.last().unwrap().text, "新内容");
        // 并发发言使用各自的本地序号。同序号不同正文应都保留，重放不再追加。
        let mut l = left.get(id).unwrap();
        let mut r = right.get(id).unwrap();
        l.push_line("user", "左端", 504);
        r.push_line("user", "右端", 504);
        left.save(&mut l).unwrap();
        right.save(&mut r).unwrap();
        exchange(&a, &b);
        exchange(&b, &a);
        crate::testing::replay(&a, &b);
        b.merge();
        exchange(&a, &b);
        for store in [&left, &right] {
            let lines = store.get(id).unwrap().lines;
            assert_eq!(lines.iter().filter(|l| l.text == "左端").count(), 1);
            assert_eq!(lines.iter().filter(|l| l.text == "右端").count(), 1);
        }
        left.delete(id).unwrap();
        exchange(&a, &b);
        assert!(right.sync_read(id).unwrap().is_none());
    }
}
