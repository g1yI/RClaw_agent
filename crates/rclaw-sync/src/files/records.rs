//! 可移植记录共用后写者胜寄存器。记录、基线和本机表在同一事务里更新。
//! 每种数据单独投影，绝不把整行 SQLite、执行权限或设备路径发给远端。
use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

use super::{mark, put_remote, FilesReport, Row, HANDLED};
use crate::crypto::sha256_hex;
use crate::db::{self, Range};
use crate::error::{Result, SyncError};
use crate::map::{self, SessionMap};
use crate::op::Op;
use crate::publish::{eligible, Settings};
use crate::Reload;

pub(crate) const REGISTER: &str = "record";
pub(super) const BASE: &str = "record-base";
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// 旧记录可能包含今天的发送入口已禁止的配对码。只遮盖同步副本，避免一条
/// 历史消息阻断整个房间。折行或嵌在文件名里的残片也不能进入同步日志。
pub(super) fn clean_text(text: &str) -> String {
    let clean = rclaw_store::redact_sensitive_text(text);
    if rclaw_store::redact::contains_pairing_code_in_chat_text(&clean) {
        "[REDACTED]".into()
    } else {
        clean
    }
}

pub(crate) fn enabled(range: &Range, domain: &str) -> bool {
    match domain {
        "project" | "member" => range.projects && range.sessions,
        "comparison" => range.comparisons,
        "group" | "group-line" => range.bot_chats && range.sessions && range.bots,
        "document" => range.documents,
        "summary" => range.summaries && range.sessions,
        "skill-state" => range.skills,
        "cron-result" => range.cron_results && range.cron,
        "workflow" => range.workflows,
        "gbrain" => range.gbrain,
        _ => false,
    }
}

pub(super) fn record(conn: &Connection, hlc: &str, op: &Op, stored: &str) -> Result<bool> {
    let Op::RecordSet { domain, key, value } = op else {
        return Ok(false);
    };
    if key.is_empty()
        || key.len() > 1024
        || key.chars().any(char::is_control)
        || stored.len() > MAX_BYTES
        || !matches!(
            domain.as_str(),
            "project"
                | "member"
                | "comparison"
                | "group"
                | "group-line"
                | "document"
                | "summary"
                | "skill-state"
                | "cron-result"
                | "workflow"
                | "gbrain"
        )
    {
        return Err(SyncError::invalid("同步记录的类型、长度或键不合规"));
    }
    match domain.as_str() {
        "gbrain" => crate::knowledge::validate(key, value)?,
        "project" | "member" => super::projects::validate(domain, key, value)?,
        "workflow" | "cron-result" => super::history::validate(domain, key, value)?,
        "skill-state"
            if !super::skills::is_skill_name(key)
                || serde_json::from_value::<(bool, bool)>(value.clone()).is_err() =>
        {
            return Err(SyncError::invalid("技能状态不合规"))
        }
        "document"
            if !crate::ids::is_digest(key)
                || !(value.is_null() || value.as_u64().is_some_and(|v| (1..=3).contains(&v))) =>
        {
            return Err(SyncError::invalid("文档状态不合规"))
        }
        "comparison" => super::comparisons::validate(key, value)?,
        "group" | "group-line" => super::groups::validate(domain, key, value)?,

        "summary"
            if !key
                .split_once('/')
                .is_some_and(|(sid, gid)| crate::ids::is_sid(sid) && crate::ids::is_gid(gid))
                || !(value.is_null()
                    || value
                        .as_str()
                        .is_some_and(|s| !s.is_empty() && s.len() <= 1024 * 1024)) =>
        {
            return Err(SyncError::invalid("摘要副本不合规"))
        }
        _ => {}
    }
    let path = format!("{domain}/{key}");
    // 发言与任务回执为不可变事件。两个设备都已持有同一发言时，较新的时间戳不能再追加一次。
    if matches!(domain.as_str(), "group-line" | "cron-result")
        && db::state_get(conn, REGISTER, &path)?.is_some()
    {
        return Ok(false);
    }
    let changed = put_remote(conn, REGISTER, &path, hlc, stored)?;
    if changed && domain == "document" {
        db::state_del(conn, "document-index", "revision")?;
    }
    Ok(changed)
}

pub(super) fn keys(conn: &Connection, domain: &str) -> Result<BTreeSet<String>> {
    let prefix = format!("{domain}/");
    let mut keys = BTreeSet::new();
    for scope in [BASE, REGISTER] {
        for key in db::state_keys(conn, scope, &prefix)? {
            keys.insert(key[prefix.len()..].to_owned());
        }
    }
    Ok(keys)
}

pub(super) struct Table<'a> {
    pub conn: &'a Connection,
    pub settings: &'a Settings,
    pub domain: &'static str,
    pub reload: Reload,
    pub report: &'a mut FilesReport,
}

impl Table<'_> {
    /// 本机变更优先。没有基线时先接收已发布版本（包括删除），避免旧副本复活。
    /// apply 返回 false 表示依赖尚未就绪，保留未应用状态。
    pub fn sync(
        &mut self,
        key: &str,
        local: Value,
        apply: impl FnOnce(&Value) -> Result<bool>,
    ) -> Result<()> {
        let name = format!("{}/{key}", self.domain);
        let remote = super::row(self.conn, REGISTER, &name)?;
        self.compare(key, &name, None, remote, local, apply)
    }

    /// 与会话属性相同，按分支末条消息锚定。别的设备上 chat_id 可能不同。
    pub fn session(
        &mut self,
        session: &SessionMap,
        local: Value,
        apply: impl FnOnce(&Value) -> Result<bool>,
    ) -> Result<()> {
        let Some(tip) = session.tip.as_deref() else {
            return Ok(());
        };
        if !eligible(self.conn, self.settings, &session.channel, &session.chat_id)? {
            return Ok(());
        }
        let prefix = format!("{}/{}/", self.domain, session.sid);
        // 只读这条分支能看见的最新一份副本，不把历次摘要正文全部读进内存。
        let key: Option<String> = self
            .conn
            .query_row(
                "SELECT key FROM sync_state AS s WHERE scope=?1 AND key>=?2 AND key<?3
               AND EXISTS(SELECT 1 FROM sync_msg m WHERE m.session_id=?4 AND m.gid=substr(s.key,length(?2)+1))
               ORDER BY hlc DESC LIMIT 1",
                rusqlite::params![REGISTER, prefix, format!("{prefix}~"), session.session_id],
                |row| row.get(0),
            )
            .optional()?;
        let latest = if let Some(key) = key {
            super::row(self.conn, REGISTER, &key)?
        } else {
            None
        };
        let base = format!(
            "{}/local/{}/{}",
            self.domain, session.sid, session.session_id
        );
        self.compare(
            &format!("{}/{tip}", session.sid),
            &base,
            Some(session.session_id),
            latest,
            local,
            apply,
        )
    }

    fn compare(
        &mut self,
        key: &str,
        base_key: &str,
        session_id: Option<i64>,
        remote: Option<Row>,
        local: Value,
        apply: impl FnOnce(&Value) -> Result<bool>,
    ) -> Result<()> {
        let hash = sha256_hex(serde_json::to_string(&local)?.as_bytes());
        let base = db::state_get(self.conn, BASE, base_key)?;
        let changed = base
            .as_ref()
            .is_some_and(|base| base.hash.as_deref() != Some(hash.as_str()));
        if let Some(Row {
            key: path,
            hlc,
            op: Op::RecordSet { value, .. },
            ..
        }) = remote
        {
            if !changed || value == local {
                if base.as_ref().is_some_and(|b| b.hlc >= hlc) {
                    return Ok(());
                }
                if value != local {
                    if !apply(&value)? {
                        return Ok(());
                    }
                    self.report.applied += 1;
                    self.report.reload.insert(self.reload);
                }
                mark(self.conn, REGISTER, &path, &hlc, HANDLED)?;
                let hash = sha256_hex(serde_json::to_string(&value)?.as_bytes());
                return db::state_put(
                    self.conn,
                    BASE,
                    base_key,
                    &hlc,
                    Some(&hash),
                    base.as_ref().and_then(|r| r.value.as_deref()),
                );
            }
        } else if !changed && (base.is_some() || local.is_null()) {
            return Ok(());
        }
        let name = format!("{}/{key}", self.domain);
        let op = Op::RecordSet {
            domain: self.domain.into(),
            key: key.into(),
            value: local,
        };
        let prepared = super::prepare(self.settings, &op)?;
        if prepared.stored.len() > MAX_BYTES {
            tracing::warn!("跳过过大的{}同步记录", self.domain);
            return Ok(());
        }
        // 绑定会话行，撤销发布或改为「仅本机」会在同一事务里取消仍在排队的副本和归属。
        let hlc = map::enqueue_text(self.conn, &self.settings.device, session_id, &prepared.op)?;
        db::state_put(
            self.conn,
            REGISTER,
            &name,
            &hlc,
            Some(HANDLED),
            Some(&prepared.stored),
        )?;
        db::state_put(self.conn, BASE, base_key, &hlc, Some(&hash), None)?;
        self.report.published += 1;
        Ok(())
    }
}

pub(super) fn summaries(ctx: &crate::Ctx, s: &Settings, report: &mut FilesReport) -> Result<()> {
    let names: BTreeSet<_> = ctx.memory.summary_files()?.into_iter().collect();
    let (sessions, tracked) = db::read(ctx.db(), |conn| {
        let tracked = keys(conn, "summary")?
            .into_iter()
            .filter_map(|key| {
                key.strip_prefix("local/")
                    .unwrap_or(&key)
                    .split_once('/')
                    .map(|(sid, _)| sid.to_string())
            })
            .collect::<BTreeSet<_>>();
        Ok((map::all_sessions(conn)?, tracked))
    })?;
    for session in sessions {
        let channel = &session.channel;
        let chat = &session.chat_id;
        if session.tip.is_none()
            || (!tracked.contains(&session.sid)
                && !names.contains(&format!(
                    "{}_{}.md",
                    rclaw_store::percent_encode_key(channel),
                    rclaw_store::percent_encode_key(chat)
                )))
        {
            continue;
        }
        if !db::read(ctx.db(), |c| eligible(c, s, channel, chat))? {
            continue;
        }
        let Some(_guard) = ctx.gate.begin_merge(channel, chat) else {
            report.retry = true;
            continue;
        };
        let text = match ctx.memory.read_session_summary(channel, chat) {
            Ok(text) if text.len() <= 1024 * 1024 => text,
            Ok(_) => {
                tracing::warn!("跳过超过 1 MiB 的会话摘要副本");
                continue;
            }
            Err(error) => {
                tracing::warn!("读取会话摘要副本失败: {error}");
                continue;
            }
        };
        let local = if text.is_empty() {
            Value::Null
        } else {
            Value::String(clean_text(&text))
        };
        db::write(ctx.db(), |tx| {
            if map::session_map(tx, session.session_id)?.as_ref() != Some(&session) {
                report.retry = true;
                return Ok(());
            }
            let mut table = Table {
                conn: tx,
                settings: s,
                domain: "summary",
                reload: Reload::Memory,
                report,
            };
            table.session(&session, local, |remote| {
                Ok(ctx
                    .memory
                    .sync_summary_copy(channel, chat, &text, remote.as_str())?)
            })
        })?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn exchange(a: &crate::testing::Device, b: &crate::testing::Device) {
    use crate::{files, testing};
    let compare = |d: &testing::Device| {
        crate::publish::scan_sessions(&d.ctx, &d.settings, true).unwrap();
        files::reconcile(
            &d.ctx,
            &d.settings,
            &d.keys,
            &mut files::Cache::default(),
            true,
        );
    };
    compare(a);
    testing::seal_all(a);
    testing::ship(a, b);
    b.merge();
    compare(b);
}
