//! 每个房间实例独立。房间设置按版本合并，发言按内容与序号去重并追加。
//! 不传播运行令牌、执行状态、内部编排会话。成员阅读位置通过发言标识映射到本机序号。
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
    if domain == "group-watermarks" {
        if suffix != instance
            || !value.is_null()
                && serde_json::from_value::<std::collections::BTreeMap<String, String>>(
                    value.clone(),
                )
                .is_err()
        {
            return Err(invalid());
        }
        return Ok(());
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

/// 删除先于尚未发布的发言到达时，保留包含归档的独立副本。重试用相同标识。
fn keep_offline_room(store: &GroupStore, room: &GroupRoom, device: &str) -> Result<()> {
    let hash = sha256_hex(
        format!("{device}/{}/{}/{}", room.id, room.instance_id, room.version).as_bytes(),
    );
    let id = &hash[..8];
    if let Some(existing) = store.sync_read(id)? {
        return if existing.instance_id == hash {
            Ok(())
        } else {
            Err(SyncError::other("群聊冲突副本标识重复，已保留原群"))
        };
    }
    let mut header = Header::of(room);
    header.name = format!(
        "【离线副本】{}",
        room.name.chars().take(34).collect::<String>()
    );
    let mut copy = header.build(id, &hash)?;
    let archive = store.archived_lines(&room.id, &room.instance_id)?;
    for line in archive.iter().chain(&room.lines) {
        copy.push_line(&line.who, &line.text, line.ts);
    }
    store.create(&mut copy)?;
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
        let header_changed = db::state_get(tx, records::BASE, &format!("group/{key}"))?
            .is_some_and(|base| base.hash != Some(sha256_hex(local.to_string().as_bytes())));
        table.sync(key, local, |value| {
            if value.is_null() {
                if let Some(current) = room.as_ref() {
                    if !outgoing.is_empty() || header_changed || records::unseen_local(tx,s,"group",key)? || tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM sync_outbox WHERE json_extract(op,'$.domain')='group-line' AND json_extract(op,'$.key') GLOB ?1)",
                        [format!("{key}/*")],|r| r.get::<_,bool>(0))? {
                        keep_offline_room(store, current, &s.device)?;
                    }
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
                tx.execute("DELETE FROM sync_state WHERE (scope='group-seq' AND key GLOB ?1) OR (scope IN ('record','record-base') AND (key GLOB ?2 OR key=?3))",
                    rusqlite::params![format!("{key}/*"),format!("group-edit/{key}/*"),format!("group-watermarks/{key}")])?;
            }
            return Ok(());
        };
        let mut present = std::collections::BTreeSet::new();
        for mut line in outgoing {
            line.text = records::clean_text(&line.text);
            let line_id = line_key(key, &line)?;
            db::state_put(
                tx,
                "group-seq",
                &format!("{key}/{}", line.seq),
                db::HLC_ZERO,
                None,
                Some(&line_id),
            )?;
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
                        seen: vec![],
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
                    let seq = room.push_line(&line.who, &line.text, line.ts);
                    db::state_put(
                        tx,
                        "group-seq",
                        &format!("{key}/{seq}"),
                        db::HLC_ZERO,
                        None,
                        row.key.strip_prefix("group-line/"),
                    )?;
                }
                super::mark(tx, REGISTER, &row.key, &row.hlc, HANDLED)?;
            }
        }
        // 旧版没有发言映射。用原始文本和时间匹配，不能只相信序号。
        if cursor > 1 && db::state_get(tx, "group-seq", &format!("{key}/{}", cursor - 1))?.is_none()
        {
            let mut known = std::collections::BTreeMap::new();
            for row in super::rows(tx, REGISTER, &prefix)? {
                if let Op::RecordSet { key: id, value, .. } = row.op {
                    let mut line: GroupLine = serde_json::from_value(value)?;
                    line.seq = 0;
                    known
                        .entry(line_key(key, &line)?)
                        .or_insert_with(Vec::new)
                        .push(id);
                }
            }
            let archive = store.archived_lines(id, instance)?;
            for mut line in archive
                .into_iter()
                .chain(room.lines.iter().cloned())
                .filter(|l| l.seq < cursor)
            {
                let seq = line.seq;
                line.seq = 0;
                line.text = records::clean_text(&line.text);
                if let Some(id) = known
                    .get_mut(&line_key(key, &line)?)
                    .and_then(|ids| ids.pop())
                {
                    db::state_put(
                        tx,
                        "group-seq",
                        &format!("{key}/{seq}"),
                        db::HLC_ZERO,
                        None,
                        Some(&id),
                    )?;
                }
            }
        }
        let mut marks_changed = false;
        if s.scopes.archives {
            let mut marks = Table {
                conn: tx,
                settings: s,
                domain: "group-watermarks",
                reload: Reload::Groups,
                report,
            };
            let mut local = serde_json::Map::new();
            for (member, seq) in &room.watermarks {
                if let Some(id) =
                    db::state_get(tx, "group-seq", &format!("{key}/{seq}"))?.and_then(|v| v.value)
                {
                    local.insert(member.clone(), Value::String(id));
                }
            }
            marks.sync(
                key,
                if local.is_empty() {
                    Value::Null
                } else {
                    Value::Object(local)
                },
                |value| {
                    let mut next = std::collections::BTreeMap::new();
                    if let Some(members) = value.as_object() {
                        let by_id: std::collections::BTreeMap<_, _> =
                            db::state_scan(tx, "group-seq", &format!("{key}/"))?
                                .into_iter()
                                .filter_map(|(k, v)| {
                                    Some((v.value?, k.rsplit('/').next()?.parse::<u64>().ok()?))
                                })
                                .collect();
                        for (member, id) in members {
                            let Some(seq) = id.as_str().and_then(|i| by_id.get(i)) else {
                                return Ok(false);
                            };
                            next.insert(member.clone(), *seq);
                        }
                    }
                    room.watermarks = next;
                    marks_changed = true;
                    Ok(true)
                },
            )?;
        }
        if room.next_seq != start || marks_changed {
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
    fn sync_guard_offline_group_lines_survive_a_remote_deletion() {
        conflict_case(false);
        conflict_case(true);
    }

    fn conflict_case(sealed: bool) {
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.bot_chats = true;
        b.settings.scopes.bot_chats = true;
        let left = GroupStore::new(&a.ctx.layout.base);
        let right = GroupStore::new(&b.ctx.layout.base);
        let id = "fedcba98";
        let mut room =
            GroupRoom::new(id, "讨论", vec!["writer".into(), "reader".into()], 1).unwrap();
        room.push_line("user", "原记录", 1);
        left.create(&mut room).unwrap();
        exchange(&a, &b);
        let mut offline = right.get(id).unwrap();
        left.delete(id).unwrap();
        offline.push_line("user", "未发送", 2);
        right.save(&mut offline).unwrap();
        if sealed {
            exchange(&b, &Device::new());
        }
        exchange(&a, &b);
        assert!(right.sync_read(id).unwrap().is_none());
        let saved = right.list();
        assert_eq!(saved.len(), 1);
        assert_eq!(
            right.get(&saved[0].id).unwrap().lines.last().unwrap().text,
            "未发送"
        );
        exchange(&b, &a);
        exchange(&a, &b);
        assert_eq!(right.list().len(), 1);
        assert_eq!(left.list().len(), 1);
    }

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
        let seq = |store: &GroupStore| {
            store
                .get(id)
                .unwrap()
                .lines
                .iter()
                .find(|l| l.text == "左端")
                .unwrap()
                .seq
        };
        assert_ne!(seq(&left), seq(&right));
        a.settings.scopes.archives = true;
        b.settings.scopes.archives = true;
        let mut l = left.get(id).unwrap();
        l.watermarks.insert("writer".into(), seq(&left));
        left.save(&mut l).unwrap();
        let instance = Some(l.instance_id.as_str());
        let correction = Some("左端更正".to_owned());
        db::write(a.ctx.db(), |tx| {
            super::super::edits::exchange(
                tx,
                &a.settings,
                id,
                instance,
                Some((seq(&left) as i64, correction.clone())),
            )
        })
        .unwrap();
        exchange(&a, &b);
        let edits = db::read(b.ctx.db(), |c| {
            super::super::edits::exchange(c, &b.settings, id, instance, None)
        })
        .unwrap();
        assert_eq!(edits.get(&(seq(&right) as i64)), Some(&correction));
        assert_eq!(
            right.get(id).unwrap().watermarks.get("writer"),
            Some(&seq(&right))
        );
        left.delete(id).unwrap();
        exchange(&a, &b);
        assert!(right.sync_read(id).unwrap().is_none());
    }
}
