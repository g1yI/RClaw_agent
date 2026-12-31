//! 每个已落定的轮次、回答、总结都有独立标识。同步不同设备上的追问时，
//! 不能用整个对比会话覆盖另一端。预览票据、账号见证、重试授权只在本机有效。
use super::{
    records::{self, Table},
    FilesReport,
};
use crate::{db, publish::Settings, Ctx, Reload, Result, SyncError};
use rusqlite::{params_from_iter, Connection};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

// 标识来自白名单，线上数据只做绑定参数。首列恒为 id，第二列为父键。
// s/i 为字符串/整数，大写允许 NULL。
struct Rows {
    name: &'static str,
    fields: &'static str,
    types: &'static str,
}

const TABLES: [Rows; 6] = [
    Rows {
        name: "chats",
        fields: "id,title,created_ts,updated_ts",
        types: "sSii",
    },
    Rows {
        name: "participants",
        fields: "id,chat_id,vendor,model,label,effort,search,position,created_ts",
        types: "sssssSiii",
    },
    Rows {
        name: "rounds",
        fields: "id,chat_id,user_text,created_ts,state",
        types: "sssis",
    },
    Rows {
        name: "attempts",
        fields: "id,round_id,participant_id,attempt_no,vendor,model,label,effort,search,state,error_code,started_ts,finished_ts",
        types: "sssisssSisSII",
    },
    Rows {
        name: "messages",
        fields: "id,chat_id,participant_id,round_id,attempt_id,role,content,status,error_code,ts",
        types: "ssssSssSSi",
    },
    Rows {
        name: "summaries",
        fields: "id,chat_id,round_id,summarizer,template,content,ts",
        types: "ssSsssi",
    },
];

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn parts(key: &str) -> Option<(&str, &str, &str)> {
    let (name, rest) = key.split_once('/')?;
    let (chat, id) = rest.split_once('/')?;
    (valid_id(chat) && valid_id(id)).then_some((name, chat, id))
}

fn valid(key: &str, value: &Value) -> bool {
    let Some((name, chat, id)) = parts(key) else {
        return false;
    };
    let Some(spec) = TABLES.iter().find(|spec| spec.name == name) else {
        return false;
    };
    if name == "chats" && chat != id {
        return false;
    }
    if value.is_null() {
        return true;
    }
    let Some(cols) = value.as_array() else {
        return false;
    };
    if cols.len() != spec.types.len()
        || cols[0] != id
        || !cols.iter().zip(spec.types.bytes()).all(|(col, t)| {
            if col.is_null() {
                return t.is_ascii_uppercase();
            }
            match t.to_ascii_lowercase() {
                b'i' => col.is_i64(),
                _ => col.as_str().is_some_and(|text| {
                    !rclaw_store::redact::contains_pairing_code_in_chat_text(text)
                }),
            }
        })
    {
        return false;
    }
    if !matches!(name, "chats" | "attempts") && cols[1] != chat {
        return false;
    }
    match name {
        "attempts" => matches!(
            cols[9].as_str(),
            Some("done" | "error" | "interrupted" | "cancelled" | "needs_login")
        ),
        "rounds" => matches!(
            cols[4].as_str(),
            Some("done" | "interrupted" | "cancelled" | "error")
        ),
        "messages" => matches!(cols[5].as_str(), Some("user" | "assistant" | "error")),
        _ => true,
    }
}

pub(super) fn validate(key: &str, value: &Value) -> Result<()> {
    if valid(key, value) {
        Ok(())
    } else {
        Err(SyncError::invalid("多模型对比记录不合规"))
    }
}

impl Rows {
    fn read(&self, tx: &Connection, chat: &str) -> Result<Vec<(String, String)>> {
        let predicate = match self.name {
            "attempts" => "round_id IN (SELECT id FROM free_multi_rounds WHERE chat_id=?1)",
            "chats" => "id=?1",
            _ => "chat_id=?1",
        };
        let sql = format!(
            "SELECT id,json_array({}) FROM free_multi_{} WHERE {predicate} ORDER BY rowid",
            self.fields, self.name
        );
        let mut stmt = tx.prepare_cached(&sql)?;
        let rows = stmt
            .query_map([chat], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn owner(&self) -> &'static str {
        match self.name {
            "chats" => "id",
            "attempts" => "(SELECT chat_id FROM free_multi_rounds WHERE id=round_id)",
            _ => "chat_id",
        }
    }

    fn apply(&self, tx: &Connection, chat: &str, id: &str, value: &Value) -> Result<bool> {
        let table = format!("free_multi_{}", self.name);
        let owner = self.owner();
        if value.is_null() {
            tx.execute(
                &format!("DELETE FROM {table} WHERE id=?1 AND {owner}=?2"),
                [id, chat],
            )?;
            tx.execute("DELETE FROM free_multi_previews WHERE chat_id=?1", [chat])?;
            return Ok(true);
        }
        // 分段下载时子行可能早于父行，依赖到齐再应用。
        if self.name != "chats"
            && !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM free_multi_chats WHERE id=?1)",
                [chat],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(false);
        }
        let round = match self.name {
            "attempts" => value[1].as_str(),
            "messages" => value[3].as_str(),
            "summaries" => value[2].as_str(),
            _ => None,
        };
        if let Some(round) = round.filter(|s| !s.is_empty()) {
            if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM free_multi_rounds WHERE id=?1 AND chat_id=?2)",
                [round, chat],
                |r| r.get::<_, bool>(0),
            )? {
                return Ok(false);
            }
        }
        if matches!(self.name, "messages" | "attempts") {
            // 已移除的参与者可以有历史回答，但不能关联到另一个会话的模型。
            let participant = value[2].as_str().unwrap_or_default();
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM free_multi_participants WHERE id=?1 AND chat_id<>?2)",
                [participant, chat],
                |r| r.get::<_, bool>(0),
            )? {
                return Ok(false);
            }
        }
        if self.name == "messages" {
            if let Some(a) = value[4].as_str() {
                if !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM free_multi_attempts WHERE id=?1 AND round_id=?2 AND participant_id=?3)",
                    [a, value[3].as_str().unwrap_or_default(), value[2].as_str().unwrap_or_default()],
                    |r| r.get::<_, bool>(0),
                )? {
                    return Ok(false);
                }
            }
        }
        // 已有 id 不允许跨会话挪用；重放不会替换父行并级联删除其他轮次。
        if tx.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id=?1 AND {owner}<>?2)"),
            [id, chat],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(false);
        }
        let mut args = Vec::new();
        for col in value
            .as_array()
            .ok_or_else(|| SyncError::invalid("多模型对比行格式错误"))?
        {
            args.push(match col {
                Value::String(v) => rusqlite::types::Value::Text(v.clone()),
                Value::Null => rusqlite::types::Value::Null,
                _ => rusqlite::types::Value::Integer(
                    col.as_i64().ok_or_else(|| SyncError::invalid("无效数字"))?,
                ),
            });
        }
        let vars = vec!["?"; args.len()].join(",");
        let update = self
            .fields
            .split(',')
            .skip(1)
            .map(|field| format!("{field}=excluded.{field}"))
            .collect::<Vec<_>>()
            .join(",");
        tx.execute(
            &format!(
                "INSERT INTO {table}({}) VALUES({vars}) ON CONFLICT(id) DO UPDATE SET {update}",
                self.fields
            ),
            params_from_iter(args),
        )?;
        tx.execute("DELETE FROM free_multi_previews WHERE chat_id=?1", [chat])?;
        Ok(true)
    }
}

pub(super) fn reconcile(ctx: &Ctx, s: &Settings, report: &mut FilesReport) -> Result<()> {
    // 先收集键，按会话拿派发保护后才进事务。活跃的对比会话不妨碍其他会话收发。
    let mut chats = BTreeMap::<String, Vec<String>>::new();
    db::read(ctx.db(), |conn| {
        let mut local = conn.prepare("SELECT id FROM free_multi_chats")?;
        for chat in local.query_map([], |r| r.get::<_, String>(0))? {
            chats.entry(chat?).or_default();
        }
        let mut stored = conn.prepare("SELECT key FROM sync_state WHERE scope=?1 AND key GLOB 'comparison/*' ORDER BY hlc,key")?;
        for row in stored.query_map([records::REGISTER], |r| r.get::<_, String>(0))? {
            let path = row?;
            let key = &path["comparison/".len()..];
            if let Some((_, chat, _)) = parts(key) {
                chats.entry(chat.into()).or_default().push(key.to_string());
            }
        }
        Ok(())
    })?;
    for (chat, known) in chats {
        let mut result = Ok(());
        if !ctx
            .host
            .when_chat_idle(Reload::Comparisons, &chat, &mut || {
                result = db::write(ctx.db(), |tx| sync_chat(tx, s, report, &chat, &known));
            })
        {
            report.retry = true;
        }
        if let Err(error) = result {
            tracing::warn!("同步对比会话失败: {error}");
            report.retry = true;
        }
    }
    Ok(())
}

fn clean(spec: &Rows, value: &mut Value) {
    // 仅处理用户可见的文本，保留模型标识与父子行引用。
    let content: Option<usize> = match spec.name {
        "chats" => Some(1),
        "rounds" => Some(2),
        "messages" => Some(6),
        "summaries" => Some(5),
        _ => None,
    };
    if let Some(col) = content {
        if let Some(text) = value[col].as_str() {
            value[col] = Value::String(records::clean_text(text));
        }
    }
}

fn deleted(tx: &Connection, key: &str) -> Result<bool> {
    Ok(matches!(
        super::row(tx, records::REGISTER, key)?.map(|r| r.op),
        Some(crate::op::Op::RecordSet {
            value: Value::Null,
            ..
        })
    ))
}

// 先在同一事务里重建完整的离线分支。新行只携带可移植字段，不复制发送授权。
fn keep_followup(tx: &Connection, s: &Settings, chat: &str) -> Result<()> {
    let mut rows = Vec::new();
    // 同批收到分组删除和另一台设备的总结删除时，业务表仍有旧行。先在本事务
    // 排除这些行，否则基线或发件箱会把它们误当成待保留的离线新增。
    tx.execute(
        "DELETE FROM free_multi_summaries WHERE chat_id=?1 AND EXISTS (
           SELECT 1 FROM sync_state WHERE scope=?2 AND key='comparison/summaries/'||?1||'/'||free_multi_summaries.id
             AND json_type(value,'$.op.value')='null'
         )",
        rusqlite::params![chat, records::REGISTER],
    )?;
    if chat.starts_with("ms-") {
        // sync_chat 先发布分组删除，随后才在同一设备发布级联的成员删除。
        // 仅排除独立删除的成员。保留离线总结时，副本仍需关联原来的其余会话。
        tx.execute(
            "DELETE FROM free_multi_participants WHERE chat_id=?1 AND EXISTS (
               SELECT 1 FROM sync_state m JOIN sync_state g ON g.scope=m.scope
               WHERE m.scope=?2 AND g.key='comparison/chats/'||?1||'/'||?1
                 AND m.key='comparison/participants/'||?1||'/'||free_multi_participants.id
                 AND json_type(m.value,'$.op.value')='null'
                 AND (substr(m.hlc,-16)<>substr(g.hlc,-16) OR m.hlc<g.hlc)
             )",
            rusqlite::params![chat, records::REGISTER],
        )?;
    }
    // 同一成员或总结的新增和删除可能还一起留在发件箱。只为仍存在的新增保留分支。
    let mut changed = records::unseen_local(tx, s, "comparison", &format!("chats/{chat}/{chat}"))?
        || tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_outbox WHERE json_extract(op,'$.domain')='comparison'
               AND json_extract(op,'$.key') GLOB ?1 AND (json_extract(op,'$.key') NOT GLOB 'summaries/*'
               OR json_extract(op,'$.value[0]') IN (SELECT id FROM free_multi_summaries WHERE chat_id=?2))
               AND (json_extract(op,'$.key') NOT GLOB 'participants/ms-*'
               OR json_extract(op,'$.value[0]') IN (SELECT id FROM free_multi_participants WHERE chat_id=?2)))",
            rusqlite::params![format!("*/{chat}/*"), chat],
            |r| r.get::<_, bool>(0),
        )?;
    for spec in &TABLES {
        for (id, text) in spec.read(tx, chat)? {
            let mut v: Value = serde_json::from_str(&text)?;
            clean(spec, &mut v);
            let key = format!("comparison/{}/{chat}/{id}", spec.name);
            if !changed {
                let hash = crate::crypto::sha256_hex(v.to_string().as_bytes());
                changed = db::state_get(tx, records::BASE, &key)?.and_then(|base| base.hash)
                    != Some(hash);
            }
            rows.push((spec, v));
        }
    }
    if !changed || rows.is_empty() {
        return Ok(());
    }
    let seed = crate::ids::random_hex::<16>();
    // 新版多会话只复制分组与总结。独立会话仍由原分组标识和序号定位。
    let copy = chat.starts_with("ms-").then(|| {
        let original = rclaw_store::web_store::FreeMultiStore::session_group_origin(chat);
        format!("{original}_copy_{seed}")
    });
    let remap = |kind: &str, id: &str| {
        if let Some(group) = &copy {
            if kind == "mc" {
                return group.clone();
            }
            if kind == "mp" {
                if let Some(index) = id.strip_prefix(chat).and_then(|s| s.strip_prefix('-')) {
                    return format!("{group}-{index}");
                }
            }
        }
        format!(
            "{kind}-{}",
            &crate::crypto::sha256_hex(format!("{seed}/{kind}/{id}").as_bytes())[..32]
        )
    };
    let new_chat = remap("mc", chat);
    for (spec, mut value) in rows {
        let fields: &[&str] = match spec.name {
            "chats" => &["mc"],
            "participants" => &["mp", "mc"],
            "rounds" => &["mr", "mc"],
            "attempts" => &["ma", "mr", "mp"],
            "messages" => &["mm", "mc", "mp", "mr", "ma"],
            _ => &["ms", "mc", "mr"],
        };
        for (index, kind) in fields.iter().enumerate() {
            if let Some(id) = value[index].as_str().filter(|id| !id.is_empty()) {
                value[index] = Value::String(remap(kind, id));
            }
        }
        if spec.name == "chats" {
            value[1] = Value::String(format!(
                "【离线副本】{}",
                value[1].as_str().unwrap_or("多模型对比")
            ));
        }
        let id = value[0]
            .as_str()
            .ok_or_else(|| SyncError::invalid("对比行缺少标识"))?;
        if !spec.apply(tx, &new_chat, id, &value)? {
            return Err(SyncError::other("对比副本依赖缺失，保留原会话"));
        }
    }
    Ok(())
}

fn sync_chat(
    tx: &Connection,
    s: &Settings,
    report: &mut FilesReport,
    chat: &str,
    known: &[String],
) -> Result<()> {
    let busy = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM free_multi_rounds r WHERE chat_id=?1 AND
          (state IN ('running','queued') OR EXISTS(SELECT 1 FROM free_multi_attempts a
          WHERE a.round_id=r.id AND a.state IN ('running','queued'))))",
        [chat],
        |r| r.get::<_, bool>(0),
    )?;
    if busy {
        return Ok(());
    }
    if deleted(tx, &format!("comparison/chats/{chat}/{chat}"))? {
        keep_followup(tx, s, chat)?;
    }
    let mut table = Table {
        conn: tx,
        settings: s,
        domain: "comparison",
        reload: Reload::Comparisons,
        report,
    };
    for spec in &TABLES {
        let prefix = format!("{}/{chat}/", spec.name);
        let rows = spec.read(tx, chat)?;
        let mut present = BTreeSet::new();
        // 相同时间戳的轮次依赖 rowid 排序。按原顺序发布，接收端按 HLC 顺序插入。
        for (id, text) in rows {
            let key = format!("{prefix}{id}");
            present.insert(key.clone());
            let mut value: Value = serde_json::from_str(&text)?;
            clean(spec, &mut value);
            if valid(&key, &value) {
                table.sync(&key, value, |v| spec.apply(tx, chat, &id, v))?;
            }
        }
        for key in known
            .iter()
            .filter(|k| k.starts_with(&prefix) && !present.contains(*k))
        {
            let id = &key[prefix.len()..];
            table.sync(key, Value::Null, |v| spec.apply(tx, chat, id, v))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Device;
    use records::exchange;

    fn summary(chat: &str, id: &str, ts: i64) -> rclaw_store::web_store::MultiSummary {
        rclaw_store::web_store::MultiSummary {
            id: id.into(),
            chat_id: chat.into(),
            round_id: None,
            summarizer: "local".into(),
            template: "standard".into(),
            content: id.into(),
            ts,
        }
    }

    #[test]
    fn synced_followup_supersedes_the_previous_local_answer() {
        use rclaw_core::{Message, Role};
        use rclaw_store::web_store::{FreeMultiStore, MessageMeta};
        let (a, b) = (Device::new(), Device::new());
        let store = FreeMultiStore::new(a.ctx.env.sessions.clone());
        store
            .create_session_group("ms-1-abcdef", "比较", 2, 1)
            .unwrap();
        let member = "ms-1-abcdef-1";
        for (role, text, meta) in [
            (Role::User, "旧问题", MessageMeta::user_chat()),
            (Role::Assistant, "旧回答", MessageMeta::assistant_chat()),
        ] {
            a.sessions()
                .append_with_meta("desktop", member, &Message::plain(role, text), &meta)
                .unwrap();
        }
        exchange(&a, &b);
        assert!(store.latest_group_answer(member).unwrap().is_some());
        b.sessions()
            .append_with_meta(
                "desktop",
                member,
                &Message::plain(Role::User, "异地追问"),
                &MessageMeta::user_chat(),
            )
            .unwrap();
        exchange(&b, &a);
        assert!(store.latest_group_answer(member).unwrap().is_none());
    }

    #[test]
    fn edited_session_group_syncs_actual_members_and_rejects_stale_copies() {
        use rclaw_store::web_store::FreeMultiStore;
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.comparisons = true;
        b.settings.scopes.comparisons = true;
        let left = FreeMultiStore::new(a.sessions().clone());
        let right = FreeMultiStore::new(b.sessions().clone());
        let chat = "ms-123-abcdef";
        left.create_session_group(chat, "比较", 4, 1).unwrap();
        exchange(&a, &b);
        let old = right.participants(chat).unwrap();
        for i in [1, 3] {
            assert!(a.sessions().delete_session("desktop", &old[i].id).unwrap());
        }
        let mut expected = vec![old[0].id.clone(), old[2].id.clone()];
        expected.extend(left.add_session_members(chat, 3, 1_800_000_000).unwrap());
        exchange(&a, &b);
        assert_eq!(right.list_chat_briefs().unwrap()[0].member_ids, expected);
        for id in &expected {
            assert!(b.sessions().session_exists("desktop", id).unwrap());
        }

        // 旧设备恢复已删的成员行，不得把同名会话重新加入群发。
        right.add_participant(&old[1]).unwrap();
        exchange(&b, &a);
        exchange(&a, &b);
        for store in [left, right] {
            assert_eq!(store.list_chat_briefs().unwrap()[0].member_ids, expected);
        }
    }

    #[test]
    fn removing_a_member_does_not_resurrect_a_concurrently_deleted_group() {
        use rclaw_store::web_store::FreeMultiStore;
        for sealed in [false, true] {
            let (mut a, mut b) = (Device::new(), Device::new());
            a.settings.scopes.comparisons = true;
            b.settings.scopes.comparisons = true;
            let left = FreeMultiStore::new(a.sessions().clone());
            let right = FreeMultiStore::new(b.sessions().clone());
            let chat = "ms-123-abcdef";
            left.create_session_group(chat, "比较", 2, 1).unwrap();
            exchange(&a, &b);
            assert!(b
                .sessions()
                .delete_session("desktop", "ms-123-abcdef-1")
                .unwrap());
            reconcile(&b.ctx, &b.settings, &mut FilesReport::default()).unwrap();
            if sealed {
                crate::testing::seal_all(&b);
            }
            left.delete_chat(chat).unwrap();
            exchange(&a, &b);
            exchange(&b, &a);
            for store in [left, right] {
                assert!(store.list_chat_briefs().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn deleting_a_summary_preserves_concurrent_additions_and_rejects_stale_copies() {
        use rclaw_store::web_store::FreeMultiStore;
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.comparisons = true;
        b.settings.scopes.comparisons = true;
        let left = FreeMultiStore::new(a.ctx.env.sessions.clone());
        let right = FreeMultiStore::new(b.ctx.env.sessions.clone());
        let chat = "ms-123-abcdef";
        left.create_session_group(chat, "比较", 2, 1).unwrap();
        let removed = summary(chat, "summary-1", 2);
        let kept = summary(chat, "summary-2", 3);
        let added = summary(chat, "summary-3", 4);
        left.append_summary(&removed).unwrap();
        left.append_summary(&kept).unwrap();
        exchange(&a, &b);
        assert_eq!(right.summaries(chat).unwrap().len(), 2);
        left.delete_summaries(chat, std::slice::from_ref(&removed.id))
            .unwrap();
        right.append_summary(&added).unwrap();
        exchange(&a, &b);
        exchange(&b, &a);
        assert_eq!(
            right.summaries(chat).unwrap(),
            [kept.clone(), added.clone()]
        );

        // 恢复了旧本地数据的设备重新同步，不能把删掉的总结当作新增再次发布。
        right.append_summary(&removed).unwrap();
        exchange(&b, &a);
        exchange(&a, &b);
        for store in [left, right] {
            assert_eq!(
                store.summaries(chat).unwrap(),
                [kept.clone(), added.clone()]
            );
            assert_eq!(store.participants(chat).unwrap().len(), 2);
        }
    }

    #[test]
    fn summary_deletions_alone_do_not_resurrect_a_deleted_group() {
        use rclaw_store::web_store::FreeMultiStore;
        for sealed in [false, true] {
            let (mut a, mut b) = (Device::new(), Device::new());
            a.settings.scopes.comparisons = true;
            b.settings.scopes.comparisons = true;
            let left = FreeMultiStore::new(a.ctx.env.sessions.clone());
            let right = FreeMultiStore::new(b.ctx.env.sessions.clone());
            let chat = "ms-123-abcdef";
            left.create_session_group(chat, "比较", 2, 1).unwrap();
            left.append_summary(&summary(chat, "old", 2)).unwrap();
            exchange(&a, &b);
            right.append_summary(&summary(chat, "draft", 3)).unwrap();
            reconcile(&b.ctx, &b.settings, &mut FilesReport::default()).unwrap();
            right
                .delete_summaries(chat, &["old".into(), "draft".into()])
                .unwrap();
            reconcile(&b.ctx, &b.settings, &mut FilesReport::default()).unwrap();
            if sealed {
                crate::testing::seal_all(&b);
            }
            left.delete_chat(chat).unwrap();
            exchange(&a, &b);
            exchange(&b, &a);
            for store in [left, right] {
                assert!(store.list_chat_briefs().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn concurrent_summary_and_group_deletions_do_not_create_an_empty_copy() {
        use rclaw_store::web_store::FreeMultiStore;
        let (mut a, mut b, mut c) = (Device::new(), Device::new(), Device::new());
        for device in [&mut a, &mut b, &mut c] {
            device.settings.scopes.comparisons = true;
        }
        let owner = FreeMultiStore::new(a.sessions().clone());
        let writer = FreeMultiStore::new(b.sessions().clone());
        let reader = FreeMultiStore::new(c.sessions().clone());
        let chat = "ms-123-abcdef";
        owner.create_session_group(chat, "比较", 2, 1).unwrap();
        exchange(&a, &b);
        exchange(&a, &c);
        writer.append_summary(&summary(chat, "draft", 2)).unwrap();
        exchange(&b, &c);
        // A 没见过 B 的新增，C 确认删除了它。B 同一轮才收到两份删除。
        reader.delete_summaries(chat, &["draft".into()]).unwrap();
        reconcile(&c.ctx, &c.settings, &mut FilesReport::default()).unwrap();
        crate::testing::ship(&c, &b);
        owner.delete_chat(chat).unwrap();
        exchange(&a, &b);
        assert!(writer.list_chat_briefs().unwrap().is_empty());
    }

    #[test]
    fn concurrent_member_and_group_deletions_do_not_restore_the_member() {
        use rclaw_store::web_store::FreeMultiStore;
        for offline_summary in [false, true] {
            let (mut a, mut b, mut c) = (Device::new(), Device::new(), Device::new());
            for device in [&mut a, &mut b, &mut c] {
                device.settings.scopes.comparisons = true;
            }
            c.settings.scopes.sessions = false;
            let owner = FreeMultiStore::new(a.sessions().clone());
            let writer = FreeMultiStore::new(b.sessions().clone());
            let reader = FreeMultiStore::new(c.sessions().clone());
            let chat = "ms-123-abcdef";
            owner.create_session_group(chat, "比较", 2, 1).unwrap();
            exchange(&a, &b);
            exchange(&a, &c);
            let original = writer.session_member_ids(chat).unwrap();
            let added = writer.add_session_members(chat, 1, 2).unwrap();
            exchange(&b, &c);
            // C 只同步分组，未下载会话本身。这个成员在 B 仍有记录，A 未见过它。
            reader
                .remove_missing_session_member(chat, &added[0])
                .unwrap();
            reconcile(&c.ctx, &c.settings, &mut FilesReport::default()).unwrap();
            crate::testing::ship(&c, &b);
            if offline_summary {
                writer.append_summary(&summary(chat, "draft", 3)).unwrap();
            }
            owner.delete_chat(chat).unwrap();
            exchange(&a, &b);
            let groups = writer.list_chat_briefs().unwrap();
            if offline_summary {
                assert_eq!(groups.len(), 1);
                assert_eq!(groups[0].member_ids, original);
            } else {
                assert!(groups.is_empty());
            }
        }
    }

    #[test]
    fn offline_summary_keeps_the_session_group_after_remote_deletion() {
        use rclaw_store::web_store::{FreeMultiStore, MultiSummary};
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.comparisons = true;
        b.settings.scopes.comparisons = true;
        let left = FreeMultiStore::new(a.ctx.env.sessions.clone());
        let right = FreeMultiStore::new(b.ctx.env.sessions.clone());
        let id = "ms-123-abcdef";
        left.create_session_group(id, "比较", 2, 1).unwrap();
        exchange(&a, &b);
        left.delete_chat(id).unwrap();
        right
            .append_summary(&MultiSummary {
                id: "summary-1".into(),
                chat_id: id.into(),
                round_id: None,
                summarizer: "local".into(),
                template: "standard".into(),
                content: "离线总结".into(),
                ts: 9,
            })
            .unwrap();
        exchange(&a, &b);
        exchange(&b, &a);
        for store in [left, right] {
            let groups = store.list_chat_briefs().unwrap();
            assert_eq!(groups.len(), 1);
            let copy = &groups[0].id;
            assert!(copy.starts_with("ms-123-abcdef_copy_"), "{copy}");
            assert_eq!(store.summaries(copy).unwrap()[0].content, "离线总结");
            let members = store.participants(copy).unwrap();
            assert_eq!(members.len(), 2);
            for (i, member) in members.iter().enumerate() {
                assert_eq!(member.id, format!("{copy}-{}", i + 1));
            }
        }
    }

    #[test]
    fn completed_comparison_and_followups_travel_without_send_tickets() {
        let (mut a, mut b) = (Device::new(), Device::new());
        a.settings.scopes.comparisons = true;
        b.settings.scopes.comparisons = true;
        db::write(a.ctx.db(), |tx| {
            tx.execute_batch(
                "INSERT INTO free_multi_chats VALUES('mc-1','标题',1,2);
            INSERT INTO free_multi_participants VALUES('mp-1','mc-1','paid','local','A',NULL,0,0,1);
            INSERT INTO free_multi_rounds VALUES('mr-1','mc-1','问',1,'running');
            INSERT INTO free_multi_attempts VALUES('ma-1','mr-1','mp-1',1,'paid','local','A',NULL,0,'running',NULL,1,NULL,'本机投影');
            INSERT INTO free_multi_messages VALUES('mm-1','mc-1','mp-1','mr-1',NULL,'user','rclaw-pair-v1.abcdefghijklmnopqrstuvwxyz',NULL,NULL,1);
            INSERT INTO free_multi_previews VALUES('mv-1','mc-1','send',NULL,'','授权','本机',1,NULL);",
            )?;
            Ok(())
        })
        .unwrap();
        let count = |d: &Device, name: &str| {
            db::read(d.ctx.db(), |c| {
                Ok(c.query_row(
                    &format!("SELECT COUNT(*) FROM free_multi_{name}"),
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap()
        };
        exchange(&a, &b);
        assert_eq!(count(&b, "chats"), 0);
        db::write(a.ctx.db(), |tx| {
            tx.execute_batch(
                "UPDATE free_multi_attempts SET state='done';UPDATE free_multi_rounds SET state='done';
            INSERT INTO free_multi_messages VALUES('mm-2','mc-1','mp-1','mr-1','ma-1','assistant','答',NULL,NULL,2);
            INSERT INTO free_multi_summaries VALUES('ms-1','mc-1','mr-1','m','short','总结',3);",
            )?;
            Ok(())
        })
        .unwrap();
        exchange(&a, &b);
        assert_eq!(count(&b, "participants"), 1);
        assert_eq!(count(&b, "messages"), 2);
        assert_eq!(count(&b, "messages WHERE content='[REDACTED]'"), 1);
        assert_eq!(count(&b, "summaries"), 1);
        assert_eq!(count(&b, "previews"), 0);
        assert_eq!(count(&b, "attempts WHERE projection_json IS NOT NULL"), 0);
        db::write(b.ctx.db(), |tx| {
            tx.execute_batch(
                "UPDATE free_multi_chats SET title='改名';
              INSERT INTO free_multi_rounds VALUES('mr-2','mc-1','追问',5,'done')",
            )?;
            Ok(())
        })
        .unwrap();
        exchange(&b, &a);
        assert_eq!(count(&a, "chats WHERE title='改名'"), 1);
        assert_eq!(count(&a, "rounds"), 2);
        db::write(a.ctx.db(), |tx| {
            Ok(tx.execute("DELETE FROM free_multi_chats", [])?)
        })
        .unwrap();
        exchange(&a, &b);
        assert_eq!(count(&b, "chats"), 0);
        assert_eq!(count(&b, "messages"), 0);
        db::write(a.ctx.db(), |c| {
            Ok(c.execute_batch(
                "INSERT INTO free_multi_chats VALUES('mc-2','并发',1,1);
            INSERT INTO free_multi_rounds VALUES('mr-3','mc-2','第一问',1,'done');",
            )?)
        })
        .unwrap();
        exchange(&a, &b);
        db::write(a.ctx.db(), |c| {
            Ok(c.execute("DELETE FROM free_multi_chats", [])?)
        })
        .unwrap();
        db::write(b.ctx.db(), |c| {
            Ok(c.execute_batch(
                "UPDATE free_multi_chats SET updated_ts=9;
            INSERT INTO free_multi_rounds VALUES('mr-4','mc-2','离线追问',9,'done');",
            )?)
        })
        .unwrap();
        exchange(&b, &Device::new());
        exchange(&a, &b);
        exchange(&b, &a);
        for d in [&a, &b] {
            assert_eq!(count(d, "chats WHERE id='mc-2'"), 0);
            assert_eq!(count(d, "chats WHERE title='【离线副本】并发'"), 1);
            assert_eq!(count(d, "rounds"), 2);
        }
    }
}
