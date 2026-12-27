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
    let mut table = Table {
        conn: tx,
        settings: s,
        domain: "comparison",
        reload: Reload::Comparisons,
        report,
    };
    for spec in &TABLES {
        let prefix = format!("{}/{chat}/", spec.name);
        let predicate = match spec.name {
            "attempts" => "round_id IN (SELECT id FROM free_multi_rounds WHERE chat_id=?1)",
            "chats" => "id=?1",
            _ => "chat_id=?1",
        };
        let sql = format!(
            "SELECT id,json_array({}) FROM free_multi_{} WHERE {predicate} ORDER BY rowid",
            spec.fields, spec.name
        );
        let mut stmt = tx.prepare_cached(&sql)?;
        let rows = stmt
            .query_map([chat], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut present = BTreeSet::new();
        // 相同时间戳的轮次依赖 rowid 排序。按原顺序发布，接收端按 HLC 顺序插入。
        for (id, text) in rows {
            let key = format!("{prefix}{id}");
            present.insert(key.clone());
            let mut value: Value = serde_json::from_str(&text)?;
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
    }
}
