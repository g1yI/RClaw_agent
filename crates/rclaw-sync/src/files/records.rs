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
        "message-edit" => range.sessions,
        "group-edit" | "bot-edit" | "group" | "group-line" => {
            range.bot_chats && range.sessions && range.bots
        }
        "document" | "document-view" => range.documents,
        "document-origin" => range.documents && range.sessions,
        "summary" | "detached-summary" => range.summaries && range.sessions,
        "bot-summary" => range.summaries && range.sessions && range.bot_chats && range.bots,
        "saved-path" => range.preferences && range.sessions && range.attachments,
        "bot-path" => {
            range.preferences
                && range.sessions
                && range.attachments
                && range.bot_chats
                && range.bots
        }
        "session-model" | "session-search" => range.preferences && range.sessions,
        "bot-model" => range.preferences && range.sessions && range.bots && range.bot_chats,
        "skill-state" => range.skills,
        "cron-result" => range.cron_results && range.cron,
        "workflow" => range.workflows,
        "gbrain" => range.gbrain,
        "memory-layout" => range.archives && range.memory,
        "bot-layout" => range.archives && range.memory && range.bots,
        "skill-activity" => range.skills && range.archives,
        "group-watermarks" => range.archives && range.bot_chats && range.bots && range.sessions,
        "retention" => range.recycle_bin,
        "preference" => range.preferences,
        "wxbot" => {
            range.channel_data && range.sessions && range.channels.iter().any(|c| c == "wxbot")
        }
        "workspace" => range.workspace,
        "workflow-file" => range.workflows && range.workflow_files,
        "persona-backup" => range.archives && range.persona,
        "skill-archive" => range.archives && range.skills,
        "trash-summary" | "trash-bot-summary" => {
            range.summaries
                && range.recycle_bin
                && range.sessions
                && (domain == "trash-summary" || range.bot_chats && range.bots)
        }
        "trash-project" | "trash-bot-project" => {
            range.projects
                && range.recycle_bin
                && range.sessions
                && (domain == "trash-project" || range.bot_chats && range.bots)
        }
        "trash-chat" => range.recycle_bin && range.sessions,
        "trash-bot" => range.recycle_bin && range.sessions && range.bot_chats && range.bots,
        "trash-memory" => range.recycle_bin && range.memory,
        "trash-bot-memory" => range.recycle_bin && range.memory && range.bots,
        _ => false,
    }
}

// 并行对话的每个席位和每份总结都使用独立、不可复用的标识。
fn comparison_leaf(key: &str) -> bool {
    key.starts_with("summaries/") || key.starts_with("participants/ms-")
}

// 迟到的写入不能复活已删除的房间、对比分组、并行会话成员或总结。
fn final_delete(domain: &str, key: &str) -> bool {
    domain == "group"
        || (domain == "comparison" && (key.starts_with("chats/") || comparison_leaf(key)))
}

// 只以本机确实落地的变更作为删除依据，收件箱及尚未写入群文件的发言不算。
fn observed(conn: &Connection, domain: &str, key: &str, live_only: bool) -> Result<Vec<String>> {
    if domain == "comparison" && comparison_leaf(key) {
        return Ok(Vec::new());
    }
    let (sql, pattern, filter) = if domain == "group" {
        (
            "SELECT max(hlc) FROM (
            SELECT hlc FROM sync_state WHERE scope='record' AND key GLOB ?1 AND hash IS NOT NULL
            UNION ALL SELECT hlc FROM sync_state WHERE scope='record-base' AND key=?2
         ) GROUP BY substr(hlc,-16)",
            format!("group-line/{key}/*"),
            Some(format!("group/{key}")),
        )
    } else {
        // 发送分组删除时记录曾见过的全部版本。接收删除时，已删的成员和总结不算离线新增。
        let chat = key.rsplit('/').next().unwrap_or_default();
        (
            "SELECT max(hlc) FROM sync_state WHERE scope='record-base' AND key GLOB ?1
             AND (?2 IS NULL OR key NOT GLOB 'comparison/summaries/*' OR key IN (
               SELECT 'comparison/summaries/'||chat_id||'/'||id FROM free_multi_summaries WHERE chat_id=?2
             ))
             AND (?2 IS NULL OR key NOT GLOB 'comparison/participants/ms-*' OR key IN (
               SELECT 'comparison/participants/'||chat_id||'/'||id FROM free_multi_participants WHERE chat_id=?2
             ))
         GROUP BY substr(hlc,-16)",
            format!("comparison/*/{chat}/*"),
            live_only.then(|| chat.to_owned()),
        )
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(rusqlite::params![pattern, filter], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

// 已封段的本机发言或追问不再留在发件箱；删除端未看到的版本仍须保留一份。
pub(super) fn unseen_local(
    conn: &Connection,
    s: &Settings,
    domain: &str,
    key: &str,
) -> Result<bool> {
    let Some(Op::RecordSet {
        seen,
        value: Value::Null,
        ..
    }) = super::row(conn, REGISTER, &format!("{domain}/{key}"))?.map(|r| r.op)
    else {
        return Ok(false);
    };
    if seen.is_empty() {
        return Ok(false);
    }
    Ok(observed(conn, domain, key, true)?.iter().any(|clock| {
        clock.rsplit_once('-').is_some_and(|(_, id)| {
            s.is_me(id)
                && !seen
                    .iter()
                    .any(|known| known.ends_with(id) && known >= clock)
        })
    }))
}

pub(super) fn record(conn: &Connection, hlc: &str, op: &Op, stored: &str) -> Result<bool> {
    let Op::RecordSet {
        domain, key, value, ..
    } = op
    else {
        return Ok(false);
    };
    if key.is_empty()
        || key.len() > 1024
        || key.chars().any(char::is_control)
        || stored.len() > MAX_BYTES
        || !(super::portable::DOMAINS.contains(&domain.as_str())
            || matches!(
                domain.as_str(),
                "project"
                    | "member"
                    | "comparison"
                    | "group"
                    | "group-line"
                    | "message-edit"
                    | "bot-edit"
                    | "group-edit"
                    | "document"
                    | "document-view"
                    | "document-origin"
                    | "trash-summary"
                    | "trash-bot-summary"
                    | "trash-project"
                    | "trash-bot-project"
                    | "detached-summary"
                    | "summary"
                    | "bot-summary"
                    | "session-model"
                    | "session-search"
                    | "bot-model"
                    | "saved-path"
                    | "bot-path"
                    | "skill-state"
                    | "cron-result"
                    | "workflow"
                    | "gbrain"
                    | "preference"
                    | "retention"
                    | "wxbot"
                    | "skill-activity"
                    | "group-watermarks"
                    | "memory-layout"
                    | "bot-layout"
            ))
    {
        return Err(SyncError::invalid("同步记录的类型、长度或键不合规"));
    }
    match domain.as_str() {
        name if super::portable::DOMAINS.contains(&name) => {
            super::portable::validate(name, key, value)?
        }
        "message-edit" | "bot-edit" | "group-edit" => super::edits::validate(domain, key, value)?,
        "skill-activity" => super::activity::validate(key, value)?,
        "memory-layout" | "bot-layout" => super::memory::validate_layout(domain, key, value)?,
        "group-watermarks" => super::groups::validate(domain, key, value)?,
        "wxbot" => super::channels::validate(key, value)?,
        "retention"
            if key != "days"
                || value
                    .as_u64()
                    .is_none_or(|days| !(1..=36500).contains(&days)) =>
        {
            return Err(SyncError::invalid("回收站保留天数不合规"))
        }
        "preference" => super::preferences::validate(key, value)?,
        "gbrain" => crate::knowledge::validate(key, value)?,
        "project" | "member" => super::projects::validate(domain, key, value)?,
        "workflow" | "cron-result" => super::history::validate(domain, key, value)?,
        "skill-state"
            if !super::skills::is_skill_name(key)
                || serde_json::from_value::<(bool, bool)>(value.clone()).is_err() =>
        {
            return Err(SyncError::invalid("技能状态不合规"))
        }
        "trash-summary" | "trash-bot-summary" | "trash-project" | "trash-bot-project"
            if !crate::trash::valid_chat_key(key)
                || !value.is_null()
                    && !value.as_str().is_some_and(|v| {
                        if domain.ends_with("summary") {
                            v.len() <= 1024 * 1024
                        } else {
                            crate::ids::is_sid(v)
                        }
                    }) =>
        {
            return Err(SyncError::invalid("回收站关联信息不合规"))
        }
        "document-view" if !crate::ids::is_digest(key) || value.as_i64().is_none_or(|n| n <= 0) => {
            return Err(SyncError::invalid("文档打开时间无效"));
        }
        "document-origin"
            if !crate::ids::is_digest(key)
                || !(value.is_null() || value.as_str().is_some_and(crate::ids::is_sid)) =>
        {
            return Err(SyncError::invalid("文档来源无效"));
        }
        "document"
            if !crate::ids::is_digest(key)
                || !(value.is_null() || value.as_u64().is_some_and(|v| (1..=3).contains(&v))) =>
        {
            return Err(SyncError::invalid("文档状态不合规"))
        }
        "comparison" => super::comparisons::validate(key, value)?,
        "group" | "group-line" => super::groups::validate(domain, key, value)?,

        "saved-path" | "bot-path"
            if !key
                .split_once('/')
                .is_some_and(|(sid, gid)| crate::ids::is_sid(sid) && crate::ids::is_gid(gid))
                || !super::preferences::valid_paths(value) =>
        {
            return Err(SyncError::invalid("附件另存路径无效"))
        }
        "session-search"
            if !key.split_once('/').is_some_and(|(sid, gid)| {
                crate::ids::is_sid(sid) && (gid == "root" || crate::ids::is_gid(gid))
            }) || !(value.is_null() || value.is_boolean()) =>
        {
            return Err(SyncError::invalid("会话搜索设置无效"));
        }
        "session-model" | "bot-model"
            if !key.split_once('/').is_some_and(|(sid, gid)| {
                crate::ids::is_sid(sid) && (gid == "root" || crate::ids::is_gid(gid))
            }) || (!value.is_null()
                && super::preferences::selection(value).as_ref() != Some(value)) =>
        {
            return Err(SyncError::invalid("会话模型设置无效"));
        }
        "detached-summary"
            if !key.split_once('/').is_some_and(|(channel, chat)| {
                crate::ids::is_valid_channel(channel)
                    && crate::ids::valid_session_key(channel, chat)
                    && !crate::merge::is_internal_chat(channel, chat)
            }) || !(value.is_null()
                || value
                    .as_str()
                    .is_some_and(|v| !v.is_empty() && v.len() <= 1024 * 1024)) =>
        {
            return Err(SyncError::invalid("独立摘要副本不合规"))
        }
        "summary" | "bot-summary"
            if !key.split_once('/').is_some_and(|(sid, gid)| {
                crate::ids::is_sid(sid) && (gid == "root" || crate::ids::is_gid(gid))
            }) || !(value.is_null()
                || value
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.len() <= 1024 * 1024)) =>
        {
            return Err(SyncError::invalid("摘要副本不合规"))
        }
        _ => {}
    }
    let path = format!("{domain}/{key}");
    if final_delete(domain, key) {
        if matches!(
            super::row(conn, REGISTER, &path)?.map(|r| r.op),
            Some(Op::RecordSet {
                value: Value::Null,
                ..
            })
        ) {
            return Ok(false);
        }
        if value.is_null() {
            db::state_put(conn, REGISTER, &path, hlc, None, Some(stored))?;
            return Ok(true);
        }
    }
    // 发言为不可变事件。两个设备都已持有同一发言时，较新的时间戳不能再追加一次。
    if domain == "group-line" && db::state_get(conn, REGISTER, &path)?.is_some() {
        return Ok(false);
    }
    if domain == "document-view" {
        // 查看时间是单调值，离线设备的较新操作时钟不能覆盖更晚的查看时间。
        if let Some(Op::RecordSet { value: prior, .. }) =
            super::row(conn, REGISTER, &path)?.map(|r| r.op)
        {
            if prior.as_i64() >= value.as_i64() {
                return Ok(false);
            }
        }
        db::state_put(conn, REGISTER, &path, hlc, None, Some(stored))?;
        db::state_del(conn, "document-index", "revision")?;
        return Ok(true);
    }
    let changed = put_remote(conn, REGISTER, &path, hlc, stored)?;
    if changed && domain.starts_with("document") {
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
        let tip = session.tip.as_deref().unwrap_or("root");
        if !eligible(self.conn, self.settings, &session.channel, &session.chat_id)? {
            return Ok(());
        }
        let prefix = format!("{}/{}/", self.domain, session.sid);
        // 只读这条分支能看见的最新一份副本，不把历次摘要正文全部读进内存。
        let key: Option<String> = self
            .conn
            .query_row(
                "SELECT key FROM sync_state AS s WHERE scope=?1 AND key>=?2 AND key<?3
               AND (key=?2||'root' OR EXISTS(SELECT 1 FROM sync_msg m WHERE m.session_id=?4 AND m.gid=substr(s.key,length(?2)+1)))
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
        let changed = (self.domain == "document-view"
            && remote.as_ref().is_some_and(
                |row| matches!(&row.op,Op::RecordSet{value,..} if local.as_i64()>value.as_i64()),
            ))
            || base
                .as_ref()
                .is_some_and(|base| base.hash.as_deref() != Some(hash.as_str()));
        if let Some(Row {
            key: path,
            hlc,
            op: Op::RecordSet { value, .. },
            ..
        }) = remote
        {
            let deleted = value.is_null() && final_delete(self.domain, key);
            if !changed || value == local || deleted {
                if base.as_ref().is_some_and(|b| {
                    if deleted {
                        b.hlc == hlc && local.is_null()
                    } else {
                        b.hlc >= hlc
                    }
                }) {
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
            seen: if local.is_null() && final_delete(self.domain, key) {
                observed(self.conn, self.domain, key, false)?
            } else {
                Vec::new()
            },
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

pub(crate) fn summary_store(
    ctx: &crate::Ctx,
    channel: &str,
    chat: &str,
) -> Result<rclaw_store::MemoryStore> {
    if channel == "desktop" {
        if let Some(name) = rclaw_store::bots::bot_name_for_chat(chat) {
            let path = ctx.env.checked_path(&format!("bots/{name}"))?;
            return Ok(rclaw_store::MemoryStore::new(rclaw_store::Layout::new(
                path,
            )));
        }
    }
    Ok(ctx.memory.clone())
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
    detached_summaries(ctx, s, report, &names, &sessions)?;
    for session in sessions {
        let channel = &session.channel;
        let chat = &session.chat_id;
        if !chat.starts_with("bot-")
            && !tracked.contains(&session.sid)
            && !names.contains(&format!(
                "{}_{}.md",
                rclaw_store::percent_encode_key(channel),
                rclaw_store::percent_encode_key(chat)
            ))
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
        if let Some(name) = rclaw_store::bots::bot_name_for_chat(chat) {
            if rclaw_store::BotStore::new(&ctx.layout.base)
                .get(name)
                .is_err()
            {
                continue;
            }
        }
        let memory = summary_store(ctx, channel, chat)?;
        let text = match memory.read_session_summary(channel, chat) {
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
                domain: if chat.starts_with("bot-") {
                    "bot-summary"
                } else {
                    "summary"
                },
                reload: Reload::Memory,
                report,
            };
            table.session(&session, local, |remote| {
                Ok(memory.sync_summary_copy(channel, chat, &text, remote.as_str())?)
            })
        })?;
    }
    Ok(())
}

// 没有会话行的历史副本只同步 Markdown，不据此创建会话。会话出现后改用分支记录。
fn detached_summaries(
    ctx: &crate::Ctx,
    s: &Settings,
    report: &mut FilesReport,
    names: &BTreeSet<String>,
    sessions: &[SessionMap],
) -> Result<()> {
    let domain = "detached-summary";
    let mut pending = db::read(ctx.db(), |tx| keys(tx, domain))?;
    let mapped = sessions
        .iter()
        .map(|v| format!("{}/{}", v.channel, v.chat_id))
        .collect::<BTreeSet<_>>();
    let mut collect = |name: &str, bot: Option<&str>| {
        let Some((channel, chat)) = name.strip_suffix(".md").and_then(|n| n.split_once('_')) else {
            return;
        };
        let (Ok(channel), Ok(chat)) = (
            percent_encoding::percent_decode_str(channel).decode_utf8(),
            percent_encoding::percent_decode_str(chat).decode_utf8(),
        ) else {
            return;
        };
        let owner = if channel == "desktop" {
            rclaw_store::bots::bot_name_for_chat(&chat)
        } else {
            None
        };
        let key = format!("{channel}/{chat}");
        if owner == bot && !mapped.contains(&key) {
            pending.insert(key);
        }
    };
    for name in names {
        collect(name, None);
    }
    let bots = rclaw_store::BotStore::new(&ctx.layout.base);
    if s.scopes.bots && s.scopes.bot_chats {
        for (bot, _) in bots.list() {
            for name in summary_store(ctx, "desktop", &format!("bot-{bot}"))?.summary_files()? {
                collect(&name, Some(&bot));
            }
        }
    }
    for key in pending {
        let Some((channel, chat)) = key.split_once('/') else {
            continue;
        };
        if !db::read(ctx.db(), |tx| eligible(tx, s, channel, chat))? {
            continue;
        }
        if channel == "desktop"
            && rclaw_store::bots::bot_name_for_chat(chat).is_some_and(|bot| bots.get(bot).is_err())
        {
            continue;
        }
        let Some(_guard) = ctx.gate.begin_merge(channel, chat) else {
            report.retry = true;
            continue;
        };
        let memory = summary_store(ctx, channel, chat)?;
        db::write(ctx.db(), |tx| {
            if !eligible(tx, s, channel, chat)? {
                return Ok(());
            }
            if rclaw_store::session::raw::find_session(tx, channel, chat)?.is_some()
                || db::state_get(tx, "summary-closed", &key)?.is_some()
            {
                return super::portable::withdraw(tx, s, domain, &key, report);
            }
            let text = memory.read_session_summary(channel, chat)?;
            if text.len() > 1024 * 1024 {
                return Ok(());
            }
            let local = if text.is_empty() {
                Value::Null
            } else {
                Value::String(clean_text(&text))
            };
            let mut table = Table {
                conn: tx,
                settings: s,
                domain,
                reload: Reload::Memory,
                report,
            };
            table.sync(&key, local, |remote| {
                Ok(memory.sync_summary_copy(channel, chat, &text, remote.as_str())?)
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
