//! 免费网页模型相关的持久化（设计稿 §15.3 / §18.1 / §25.2 / §26.2）。
//!
//! 三组数据：
//! - **消息来源元数据**（`message_meta` 侧表）：决定一条消息能否进入 Web 外发投影；
//! - **发送票据**（`pending_turns`）：发送时的模型/凭据代际冻结，防止排队期切换；
//! - **多模型对比**（`free_multi_*`）：轮次/尝试/线程/总结。

use rusqlite::{params, OptionalExtension};

use rclaw_core::Message;

use crate::db::now_ms;
use crate::session::{ensure_session, insert_message, SessionStore};
use crate::Result;

/// Web 首发 `/goal Set` 的同票事务结果（R7 P1-03）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalTicketWrite {
    /// 首次执行：目标已写入。
    Applied,
    /// 同票已执行过（结果 KV 已存在）：不得重复 upsert/刷新 `created_at`。
    AlreadyApplied,
    /// 票据/会话/期限/见证失配：未写入。
    Rejected,
}

/// `/goal` 同票事务读取的票面行：(record_id, created_at, 账号指纹, 凭据发布身份, 选择快照)。
type PendingGoalRow = (i64, i64, Option<String>, Option<String>, Option<String>);

/// [`WebStore::pending_turn_binding`] 的只读票面快照（R8 P1-01/P1-02）。
pub struct PendingTurnBinding {
    pub channel: String,
    pub chat_id: String,
    pub model_id: String,
    pub record_id: i64,
    /// 用户行所属会话（由 record_id 反查）。
    pub session_row_id: Option<i64>,
    pub account_fingerprint: Option<String>,
    pub credential_publish_id: Option<String>,
    pub selection_json: Option<String>,
}

/// 与答复同事务条件建立的首次外发授权（A04）。
pub struct EgressEstablish<'a> {
    /// `web_egress/{channel}/{chat_id}/{vendor}`（与 `SlashRegistry` 同一键）。
    pub key: String,
    pub authorization_id: &'a str,
    pub payload_digest: &'a str,
    pub generation: u64,
    pub fingerprint: &'a str,
}

/// 消息来源（谁写的）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageSourceKind {
    User,
    Assistant,
    Heartbeat,
    Workflow,
    Internal,
    Cron,
}

impl MessageSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MessageSourceKind::User => "user",
            MessageSourceKind::Assistant => "assistant",
            MessageSourceKind::Heartbeat => "heartbeat",
            MessageSourceKind::Workflow => "workflow",
            MessageSourceKind::Internal => "internal",
            MessageSourceKind::Cron => "cron",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "user" => MessageSourceKind::User,
            "assistant" => MessageSourceKind::Assistant,
            "heartbeat" => MessageSourceKind::Heartbeat,
            "workflow" => MessageSourceKind::Workflow,
            "internal" => MessageSourceKind::Internal,
            "cron" => MessageSourceKind::Cron,
            _ => return None,
        })
    }
}

/// 轮次类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    NormalChat,
    Bot,
    Group,
    Cron,
    Heartbeat,
    Workflow,
    Tool,
}

impl TurnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TurnKind::NormalChat => "normal_chat",
            TurnKind::Bot => "bot",
            TurnKind::Group => "group",
            TurnKind::Cron => "cron",
            TurnKind::Heartbeat => "heartbeat",
            TurnKind::Workflow => "workflow",
            TurnKind::Tool => "tool",
        }
    }
}

/// 摘要来源（只有 `UserOnly` 允许进入 Web 投影）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryProvenance {
    UserOnly,
    Mixed,
    Unknown,
}

impl SummaryProvenance {
    pub fn as_str(self) -> &'static str {
        match self {
            SummaryProvenance::UserOnly => "user_only",
            SummaryProvenance::Mixed => "mixed",
            SummaryProvenance::Unknown => "unknown",
        }
    }
}

/// 消息来源元数据。新消息写入时必须生成（§27.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageMeta {
    pub source: MessageSourceKind,
    pub turn_kind: TurnKind,
    pub summary_provenance: Option<SummaryProvenance>,
}

impl MessageMeta {
    pub fn user_chat() -> Self {
        MessageMeta {
            source: MessageSourceKind::User,
            turn_kind: TurnKind::NormalChat,
            summary_provenance: None,
        }
    }

    pub fn assistant_chat() -> Self {
        MessageMeta {
            source: MessageSourceKind::Assistant,
            turn_kind: TurnKind::NormalChat,
            summary_provenance: None,
        }
    }

    /// 取消/失败确认等系统写出的 assistant 行：不进入 Web 外发投影。
    pub fn assistant_internal() -> Self {
        MessageMeta {
            source: MessageSourceKind::Internal,
            turn_kind: TurnKind::Tool,
            summary_provenance: None,
        }
    }

    /// 是否允许进入 Web 外发投影。
    pub fn web_eligible(&self) -> bool {
        matches!(
            self.source,
            MessageSourceKind::User | MessageSourceKind::Assistant
        ) && self.turn_kind == TurnKind::NormalChat
    }
}

/// 一条仍有效的持久发送票据（启动重投用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredPendingTurn {
    pub send_id: String,
    /// 同一事务写入的用户消息行主键（正文从这里取回）。
    pub message_row_id: i64,
    pub channel: String,
    pub chat_id: String,
    pub model_id: String,
    pub selection_revision: u64,
    pub credential_generation: u64,
    /// 签票时冻结的稳定账号指纹：跨进程重启后只有它能证明「仍是同一账号」。
    pub account_fingerprint: String,
    /// 签票时冻结的附件身份摘要（顺序 path+sha256）；重投时用它证明附件未变。
    /// `None` = v9 之前的旧票（无法区分「无附件」与「未记录」），必须拒绝重投。
    pub attachments_digest: Option<String>,
    /// 签票时冻结的完整正文摘要（v10）；`None` = 旧票，拒绝重投（A02）。
    pub content_digest: Option<String>,
    /// 签票时凭据的发布身份（凭据内容哈希，v10）；`None` = 旧票。
    pub credential_publish_id: Option<String>,
    /// 签票时的完整选择身份（v11）；`None` = 旧票。
    pub selection_json: Option<String>,
    /// 签票时间（秒）：重投等待期间据此按票龄收口（R16 P1-02）。
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingTurnState {
    Pending,
    Claimed,
    Answered,
    Rejected,
    Expired,
}

impl PendingTurnState {
    pub fn as_str(self) -> &'static str {
        match self {
            PendingTurnState::Pending => "pending",
            PendingTurnState::Claimed => "claimed",
            PendingTurnState::Answered => "answered",
            PendingTurnState::Rejected => "rejected",
            PendingTurnState::Expired => "expired",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => PendingTurnState::Pending,
            "claimed" => PendingTurnState::Claimed,
            "answered" => PendingTurnState::Answered,
            "rejected" => PendingTurnState::Rejected,
            "expired" => PendingTurnState::Expired,
            _ => return None,
        })
    }
}

/// 一次提交的发送票据（§16.1 / §18.1）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTurn {
    pub send_id: String,
    pub record_id: i64,
    pub channel: String,
    pub chat_id: String,
    pub model_id: String,
    pub selection_revision: u64,
    pub credential_generation: u64,
    pub state: PendingTurnState,
    pub created_at: i64,
    /// 发送时冻结的账号身份；`None` = 旧票，无法证明仍是同一账号（R15-03）。
    pub account_fingerprint: Option<String>,
    /// 冻结的附件摘要；`None` = 旧票（无法区分「无附件」与「未记录」）。
    pub attachments_digest: Option<String>,
    /// 冻结的完整正文摘要（v10）；`None` = 旧票，重投一律拒绝（A02）。
    pub content_digest: Option<String>,
    /// 签票时凭据的发布身份（凭据内容哈希，v10）；`None` = 旧票。
    pub credential_publish_id: Option<String>,
    /// 签票时的完整选择身份（canonical/effort/search JSON，v11）；`None` = 旧票。
    pub selection_json: Option<String>,
}

impl SessionStore {
    /// 会话来源标记（§4.3）：`None` = 未知/本地（迁移默认、旧库），`Some(true)`
    /// = 含 Web 来源。`Some(false)` 只有在材料全可证时才会出现。
    pub fn session_web_origin(&self, channel: &str, chat_id: &str) -> Result<Option<bool>> {
        self.db().with(|conn| {
            let value: Option<Option<i64>> = conn
                .query_row(
                    "SELECT has_web_origin FROM session WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(match value {
                Some(Some(1)) => Some(true),
                Some(Some(0)) => Some(false),
                _ => None,
            })
        })
    }

    /// 来源标记与来源版本（同一行一次读）：外部摘要准入必须在计划的同一来源
    /// 版本上判定，版本不一致即按「未知」本地处理（§4.3）。
    pub fn session_web_origin_snapshot(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<Option<(i64, Option<bool>, i64)>> {
        self.db().with(|conn| {
            let row: Option<(i64, Option<i64>, i64)> = conn
                .query_row(
                    "SELECT id, has_web_origin, IFNULL(source_version, 0) FROM session \
                     WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            Ok(row.map(|(row_id, origin, version)| {
                (
                    row_id,
                    match origin {
                        Some(1) => Some(true),
                        Some(0) => Some(false),
                        _ => None,
                    },
                    version,
                )
            }))
        })
    }

    /// 追加一条消息并在**同一事务**写入来源元数据（通用路径）。
    ///
    /// 来源标记**保持既有值**：本 API 同时服务付费桌面、CLI、插队与付费答复，
    /// 不能把它们一律标成「含 Web」（R15 P1-04）。可证明的新 Web 来源必须走
    /// `create_web_send` / `append_web_answer` / `append_web_internal_with_meta`。
    pub fn append_with_meta(
        &self,
        channel: &str,
        chat_id: &str,
        message: &Message,
        meta: &MessageMeta,
    ) -> Result<i64> {
        self.db().transaction(|tx| {
            let sid = ensure_session(tx, channel, chat_id)?;
            let id = insert_message(tx, sid, message, None)?;
            crate::session::record_attachment_owners(tx, sid, message)?;
            tx.execute(
                "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, turn_kind, summary_provenance) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    sid,
                    meta.source.as_str(),
                    meta.turn_kind.as_str(),
                    meta.summary_provenance.map(|value| value.as_str())
                ],
            )?;
            Ok(id)
        })
    }

    /// 追加一条消息并在**同一事务**写来源元数据 + 模型元数据（模型可选）。
    ///
    /// 消息行与 `message_model_meta` 侧表必须同事务：并发的增量读取按行 id 推进
    /// 游标，分开写会让「先读走消息、后落侧表」的元数据永远补不回来（2026-12-16
    /// codex r1）。turn 收尾的最终回复 / 取消确认都走这里。
    pub fn append_with_meta_and_model(
        &self,
        channel: &str,
        chat_id: &str,
        message: &Message,
        meta: &MessageMeta,
        model: Option<&crate::session::ModelMetaRecord>,
    ) -> Result<i64> {
        self.db().transaction(|tx| {
            let sid = ensure_session(tx, channel, chat_id)?;
            let id = insert_message(tx, sid, message, None)?;
            crate::session::record_attachment_owners(tx, sid, message)?;
            tx.execute(
                "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, turn_kind, summary_provenance) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    sid,
                    meta.source.as_str(),
                    meta.turn_kind.as_str(),
                    meta.summary_provenance.map(|value| value.as_str())
                ],
            )?;
            if let Some(model) = model {
                crate::session::insert_model_meta(tx, sid, id, model)?;
            }
            Ok(id)
        })
    }

    /// 追加一条消息并在**同一事务**写模型元数据（无来源元数据的路径：CLI / 插队
    /// 等不走 `message_meta` 的 assistant 行）。
    pub fn append_with_model(
        &self,
        channel: &str,
        chat_id: &str,
        message: &Message,
        model: Option<&crate::session::ModelMetaRecord>,
    ) -> Result<i64> {
        self.db().transaction(|tx| {
            let sid = ensure_session(tx, channel, chat_id)?;
            let id = insert_message(tx, sid, message, None)?;
            crate::session::record_attachment_owners(tx, sid, message)?;
            if let Some(model) = model {
                crate::session::insert_model_meta(tx, sid, id, model)?;
            }
            Ok(id)
        })
    }

    /// Web 轮内的特殊行（如取消确认）：可证明来源为 Web，同一事务置 1 并推进版本。
    /// `model` = 同事务写入的模型元数据（可选）。
    pub fn append_web_internal_with_meta(
        &self,
        channel: &str,
        chat_id: &str,
        message: &Message,
        meta: &MessageMeta,
        model: Option<&crate::session::ModelMetaRecord>,
    ) -> Result<i64> {
        self.db().transaction(|tx| {
            let sid = ensure_session(tx, channel, chat_id)?;
            tx.execute(
                "UPDATE session SET has_web_origin = 1, source_version = IFNULL(source_version, 0) + 1 WHERE id = ?1",
                params![sid],
            )?;
            let id = insert_message(tx, sid, message, None)?;
            crate::session::record_attachment_owners(tx, sid, message)?;
            tx.execute(
                "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, turn_kind, summary_provenance) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    sid,
                    meta.source.as_str(),
                    meta.turn_kind.as_str(),
                    meta.summary_provenance.map(|value| value.as_str())
                ],
            )?;
            if let Some(model) = model {
                crate::session::insert_model_meta(tx, sid, id, model)?;
            }
            Ok(id)
        })
    }

    /// 条件追加用户行（首发/插队）：会话行必须仍等于 `expected`（`None` = 必须
    /// 不存在），检查与写入在**同一事务**里完成（R7/B8）。
    pub fn append_if_session_record(
        &self,
        channel: &str,
        chat_id: &str,
        message: &Message,
        meta: Option<&MessageMeta>,
        expected_record: Option<i64>,
        require_absent: bool,
    ) -> Result<Option<(i64, i64)>> {
        self.db().transaction(|tx| {
            let actual = crate::session::session_id(tx, channel, chat_id)?;
            let record_ok = if require_absent {
                actual.is_none()
            } else {
                actual == expected_record
            };
            if !record_ok {
                return Ok(None);
            }
            let sid = ensure_session(tx, channel, chat_id)?;
            let id = insert_message(tx, sid, message, None)?;
            crate::session::record_attachment_owners(tx, sid, message)?;
            if let Some(meta) = meta {
                tx.execute(
                    "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, turn_kind, summary_provenance)                      VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        id,
                        sid,
                        meta.source.as_str(),
                        meta.turn_kind.as_str(),
                        meta.summary_provenance.map(|value| value.as_str())
                    ],
                )?;
            }
            Ok(Some((sid, id)))
        })
    }

    /// Web 投影可用的历史：只含本机写入、来源为 User/Assistant 且 NormalChat 的消息。
    ///
    /// 无 `message_meta` 的行（同步/导入/旧行/后台轮）一律排除；这是安全边界，
    /// 不是迁移逻辑（§27.6）。
    pub fn web_history(&self, channel: &str, chat_id: &str) -> Result<Vec<Message>> {
        self.db().read_snapshot(|conn| {
            let Some(sid) = crate::session::session_id(conn, channel, chat_id)? else {
                return Ok(Vec::new());
            };
            let mut stmt = conn.prepare(
                "SELECT m.id, m.data FROM message m \
                 JOIN message_meta mm ON mm.message_id = m.id \
                 WHERE m.session_id = ?1 \
                   AND mm.source IN ('user', 'assistant') \
                   AND mm.turn_kind = 'normal_chat' \
                   AND m.role IN ('user', 'assistant') \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM pending_turns p \
                       WHERE p.record_id = m.id AND p.chat_id = ?2 AND p.channel = ?3 \
                         AND p.state <> 'answered' \
                   ) \
                 ORDER BY m.id ASC",
            )?;
            let rows = stmt.query_map(params![sid, chat_id, channel], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (id, data) = row?;
                if let Ok(mut message) = serde_json::from_str::<Message>(&data) {
                    message.id = id;
                    out.push(message);
                }
            }
            Ok(out)
        })
    }

    /// Web 外发条目数（首次外发确认要展示「将发送 N 条正文」）。
    pub fn web_history_count(&self, channel: &str, chat_id: &str) -> Result<usize> {
        Ok(self.web_history(channel, chat_id)?.len())
    }

    /// Web 发送的原子入口：会话 + 用户消息 + 来源元数据 + 发送票据**同一事务**。
    ///
    /// 返回用户消息行 id（票据的 `record_id` 已绑定到该行）。
    #[allow(clippy::too_many_arguments)]
    pub fn create_web_send(
        &self,
        channel: &str,
        chat_id: &str,
        message: &Message,
        meta: &MessageMeta,
        send_id: &str,
        model_id: &str,
        selection_revision: u64,
        credential_generation: u64,
        expected_record_id: Option<i64>,
        require_absent: bool,
        account_fingerprint: &str,
        attachments_digest: &str,
        content_digest: &str,
        credential_publish_id: &str,
        selection_json: &str,
        expected_commit_epoch: i64,
        now: i64,
    ) -> Result<i64> {
        self.db().transaction(|tx| {
            // 提交代次核验（P0-1，与落库同一写事务）：签票冻结的代次被任何删除
            // 事务推进过 → 拒绝。准入查询（runtime 删除登记快照）与这里的写事务
            // 之间的删除插窗由这条同事务核验闭合——SQLite 串行化两个事务，
            // 「查完再删」不再可能穿过。
            let epoch_now = crate::session::raw::commit_epoch_get_tx(tx, channel, chat_id)?;
            if epoch_now != expected_commit_epoch {
                return Err(crate::StoreError::Other(
                    "会话记录已变化，消息未发送".to_string(),
                ));
            }
            // 同一事务内复核「界面按下发送时所在会话行」：期间删除/重建一律拒绝签票；
            // 首发票据（require_absent）还要求该行确实尚不存在（不被别人的新行吞掉）。
            let current: Option<i64> = tx
                .query_row(
                    "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            if require_absent && current.is_some() {
                return Err(crate::StoreError::Other(
                    "会话记录已变化，消息未发送".to_string(),
                ));
            }
            if let Some(expected) = expected_record_id {
                if current != Some(expected) {
                    return Err(crate::StoreError::Other(
                        "会话记录已变化，消息未发送".to_string(),
                    ));
                }
            }
            let sid = ensure_session(tx, channel, chat_id)?;
            // 来源标记与用户行同一事务（§4.3）：外部摘要准入按它判定。
            tx.execute(
                "UPDATE session SET has_web_origin = 1, source_version = IFNULL(source_version, 0) + 1 WHERE id = ?1",
                params![sid],
            )?;
            let id = insert_message(tx, sid, message, None)?;
            crate::session::record_attachment_owners(tx, sid, message)?;
            tx.execute(
                "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, turn_kind, summary_provenance)                  VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    sid,
                    meta.source.as_str(),
                    meta.turn_kind.as_str(),
                    meta.summary_provenance.map(|value| value.as_str())
                ],
            )?;
            tx.execute(
                "INSERT INTO pending_turns(send_id, record_id, channel, chat_id, model_id,                  selection_revision, credential_generation, account_fingerprint, attachments_digest,                  content_digest, credential_publish_id, selection_json, state, created_at)                  VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'pending', ?13)",
                params![
                    send_id,
                    id,
                    channel,
                    chat_id,
                    model_id,
                    selection_revision as i64,
                    credential_generation as i64,
                    account_fingerprint,
                    attachments_digest,
                    content_digest,
                    credential_publish_id,
                    selection_json,
                    now
                ],
            )?;
            Ok(id)
        })
    }

    /// 按 send_id 原子领取票据（`pending → claimed`），并校验收件会话一致。
    /// 读取票据冻结的跨进程身份（账号指纹 + 附件摘要）。
    ///
    /// 运行时在领取前用它复核「仍是同一账号、同一批附件」，因为代际/revision
    /// 在重启后都会重置（R14-02）。
    pub fn pending_turn_identity(
        &self,
        send_id: &str,
        channel: &str,
        chat_id: &str,
    ) -> Result<Option<(Option<String>, Option<String>)>> {
        self.db().read_snapshot(|conn| {
            let row: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT account_fingerprint, attachments_digest FROM pending_turns                      WHERE send_id = ?1 AND channel = ?2 AND chat_id = ?3",
                    params![send_id, channel, chat_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            Ok(row)
        })
    }

    pub fn claim_pending_turn_by_id(
        &self,
        send_id: &str,
        channel: &str,
        chat_id: &str,
        now: i64,
        ttl_secs: i64,
    ) -> Result<Option<PendingTurn>> {
        self.db().transaction(|tx| {
            let row = tx
                .query_row(
                    "SELECT send_id, record_id, channel, chat_id, model_id, selection_revision,                      credential_generation, state, created_at, account_fingerprint,                      attachments_digest, content_digest, credential_publish_id,                      selection_json FROM pending_turns                      WHERE send_id = ?1 AND channel = ?2 AND chat_id = ?3 AND state = 'pending'",
                    params![send_id, channel, chat_id],
                    read_pending_row,
                )
                .optional()?;
            let Some(mut turn) = row else {
                return Ok(None);
            };
            // 领取必须仍在有效期内：超时票据按拒绝处理（调用方提示重新发送）。
            if turn.created_at.saturating_add(ttl_secs) < now {
                let _ = tx.execute(
                    "UPDATE pending_turns SET state = 'rejected'                      WHERE send_id = ?1 AND state = 'pending'",
                    params![send_id],
                )?;
                return Ok(None);
            }
            let changed = tx.execute(
                "UPDATE pending_turns SET state = 'claimed' WHERE send_id = ?1 AND state = 'pending'",
                params![send_id],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            turn.state = PendingTurnState::Claimed;
            Ok(Some(turn))
        })
    }

    /// 收尾只允许「拒绝」：答复事务独占 `answered` 跃迁，不允许把票据恢复为可领取。
    pub fn finish_pending_turn(&self, send_id: &str, state: PendingTurnState) -> Result<()> {
        if !matches!(
            state,
            PendingTurnState::Rejected | PendingTurnState::Expired
        ) {
            return Err(crate::StoreError::Other(
                "非法票据收尾状态（answered 只能由答复事务写入）".to_string(),
            ));
        }
        self.db().transaction(|tx| {
            tx.execute(
                "UPDATE pending_turns SET state = ?2                  WHERE send_id = ?1 AND state IN ('pending', 'claimed')",
                params![send_id, state.as_str()],
            )?;
            Ok(())
        })
    }

    /// C2（R3 P1-05）：只读查看票据绑定（不领取），用于会话级副作用前的准入复核。
    ///
    /// 只返回仍处于 pending 的票；已领取/终态返回 `None`。附带票面冻结的账号/凭据
    /// 发布身份与选择快照（R8 P1-01：写目标前必须与实时值逐一核对）。
    pub fn pending_turn_binding(&self, send_id: &str) -> Result<Option<PendingTurnBinding>> {
        self.db().with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT p.channel, p.chat_id, p.model_id, p.record_id, s.id, \
                            p.account_fingerprint, p.credential_publish_id, p.selection_json \
                     FROM pending_turns p \
                     LEFT JOIN message m ON m.id = p.record_id \
                     LEFT JOIN session s ON s.id = m.session_id \
                     WHERE p.send_id = ?1 AND p.state = 'pending'",
                    params![send_id],
                    |row| {
                        Ok(PendingTurnBinding {
                            channel: row.get(0)?,
                            chat_id: row.get(1)?,
                            model_id: row.get(2)?,
                            record_id: row.get(3)?,
                            session_row_id: row.get(4)?,
                            account_fingerprint: row.get(5)?,
                            credential_publish_id: row.get(6)?,
                            selection_json: row.get(7)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Web 首发 `/goal Set` 的同票事务（R6 P1-03，R7 P1-03，R8 P1-01）：
    /// pending 票、用户行所属会话、有效期、**票面账号/凭据/选择见证**、
    /// **持久命令正文** 与目标 KV 写入在**同一事务**里完成，并按 `send_id` 写一份
    /// 持久执行结果；重复交付只返回 [`GoalTicketWrite::AlreadyApplied`]，不会再次 upsert。
    #[allow(clippy::too_many_arguments)]
    pub fn set_goal_for_pending_ticket(
        &self,
        key: &str,
        payload: &serde_json::Value,
        send_id: &str,
        channel: &str,
        chat_id: &str,
        now: i64,
        ttl_secs: i64,
        expected_fingerprint: &str,
        expected_publish_id: &str,
        expected_selection: &str,
        expected_command: &str,
        gen_key: &str,
    ) -> Result<GoalTicketWrite> {
        let text = serde_json::to_string(payload)?;
        let result_key = format!("web_goal_result/{send_id}");
        self.db().transaction(|tx| {
            // 先看同票结果：在 pending 票被重复交付时保持幂等。
            let executed: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    params![result_key],
                    |row| row.get(0),
                )
                .optional()?;
            if executed.is_some() {
                // 票是否仍有效与本结果无关：首次执行已完成，重复交付不得改写目标。
                return Ok(GoalTicketWrite::AlreadyApplied);
            }
            let row: Option<PendingGoalRow> = tx
                .query_row(
                    "SELECT record_id, created_at, account_fingerprint, \
                            credential_publish_id, selection_json \
                     FROM pending_turns \
                     WHERE send_id = ?1 AND channel = ?2 AND chat_id = ?3 AND state = 'pending'",
                    params![send_id, channel, chat_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((record_id, created_at, fingerprint, publish_id, selection)) = row else {
                return Ok(GoalTicketWrite::Rejected);
            };
            if created_at.saturating_add(ttl_secs) < now {
                return Ok(GoalTicketWrite::Rejected);
            }
            // R8 P1-01：账号、持久凭据发布身份、完整选择必须仍是票面冻结的那一份。
            if expected_fingerprint.is_empty()
                || fingerprint.as_deref() != Some(expected_fingerprint)
                || publish_id.as_deref() != Some(expected_publish_id)
                || selection.as_deref() != Some(expected_selection)
            {
                return Ok(GoalTicketWrite::Rejected);
            }
            // 用户行必须仍在**本会话**里，且正文就是这次要解析的命令（同一事务内
            // 核对持久原文，不只信总线副本）。
            let session_and_data: Option<(i64, String)> = tx
                .query_row(
                    "SELECT m.session_id, m.data FROM message m \
                     JOIN session s ON s.id = m.session_id \
                     WHERE m.id = ?1 AND s.channel = ?2 AND s.chat_id = ?3",
                    params![record_id, channel, chat_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((_session_row, data)) = session_and_data else {
                return Ok(GoalTicketWrite::Rejected);
            };
            let persisted_command = serde_json::from_str::<Message>(&data).ok().and_then(|message| {
                message
                    .content
                    .iter()
                    .find_map(|block| block.as_text())
                    .map(str::to_string)
            });
            if persisted_command.as_deref() != Some(expected_command) {
                return Ok(GoalTicketWrite::Rejected);
            }
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![key, text, now_ms()],
            )?;
            crate::journal::increment_goal_generation_tx(tx, gen_key)?;
            // 同票执行结果与目标同事务：先于回执/路由持久化，重投可据此判断。
            tx.execute(
                "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                params![result_key, text, now_ms()],
            )?;
            Ok(GoalTicketWrite::Applied)
        })
    }

    /// C2 作用域收尾（未领取）：只拒绝**仍处于 pending** 的票。
    ///
    /// 进入 Web 轮但还没领取（或领取被别人抢先）时，作用域不能用
    /// `finish_pending_turn`——那会把另一个消费者已 `claimed` 的票改成 rejected。
    pub fn reject_pending_turn_if_pending(&self, send_id: &str) -> Result<()> {
        self.db().transaction(|tx| {
            tx.execute(
                "UPDATE pending_turns SET state = 'rejected' WHERE send_id = ?1 AND state = 'pending'",
                params![send_id],
            )?;
            Ok(())
        })
    }

    /// C2 作用域收尾（未领取，带会话绑定）：只拒绝本会话仍在 pending 的票。
    ///
    /// `send_id` 由消息携带，领取失败可能因为 channel/chat 不匹配（票属于另一会话）；
    /// 作用域不得凭一个 id 改到别的会话的票。
    pub fn reject_pending_turn_if_pending_in(
        &self,
        send_id: &str,
        channel: &str,
        chat_id: &str,
    ) -> Result<()> {
        self.db().transaction(|tx| {
            tx.execute(
                "UPDATE pending_turns SET state = 'rejected' WHERE send_id = ?1 AND channel = ?2 AND chat_id = ?3 AND state = 'pending'",
                params![send_id, channel, chat_id],
            )?;
            Ok(())
        })
    }

    /// C2 作用域收尾（已领取）：只拒绝本会话仍处于 claimed 的票。
    ///
    /// 领取成功后该票归本作用域所有；显式 `finish_pending_turn` 可能已把它改成
    /// 终态（幂等），这里只收口 claimed，不触碰 answered/rejected。
    pub fn reject_claimed_turn_in(
        &self,
        send_id: &str,
        channel: &str,
        chat_id: &str,
    ) -> Result<()> {
        self.db().transaction(|tx| {
            tx.execute(
                "UPDATE pending_turns SET state = 'rejected' WHERE send_id = ?1 AND channel = ?2 AND chat_id = ?3 AND state = 'claimed'",
                params![send_id, channel, chat_id],
            )?;
            Ok(())
        })
    }

    /// 启动恢复：`claimed` 一律拒绝；`pending` 仅拒绝超过 TTL 的（未过期仍可领取）。
    /// 启动恢复：拒绝过期/遗留 `claimed`，并返回仍需重投的 `pending`（按创建顺序）。
    ///
    /// 调用方必须在**总线就绪后**用返回的 `send_id` 走原领取 CAS 重放；
    /// 重放前仍需按真实账号/选择/授权/附件复核，无法恢复的按 `send_id` 拒绝（A02）。
    pub fn recover_pending_turns(
        &self,
        now: i64,
        ttl_secs: i64,
    ) -> Result<Vec<RecoveredPendingTurn>> {
        self.db().transaction(|tx| {
            let cutoff = now.saturating_sub(ttl_secs);
            tx.execute(
                "UPDATE pending_turns SET state = 'rejected'                  WHERE state = 'claimed' OR (state = 'pending' AND created_at < ?1)",
                params![cutoff],
            )?;
            // 旧票（v8 之前写入）没有账号身份，无法证明仍是同一账号：一律拒绝，不重投。
            tx.execute(
                "UPDATE pending_turns SET state = 'rejected'                  WHERE state = 'pending' AND (account_fingerprint IS NULL                  OR account_fingerprint = '')",
                [],
            )?;
            // v10 之前的旧票没有正文/凭据发布见证，同样无法证明「仍是同一次提交」。
            tx.execute(
                "UPDATE pending_turns SET state = 'rejected'                  WHERE state = 'pending' AND (content_digest IS NULL OR credential_publish_id IS NULL)",
                [],
            )?;
            // v11 之前的旧票没有选择身份见证：同 canonical 换档位/搜索无法辨识。
            tx.execute(
                "UPDATE pending_turns SET state = 'rejected'                  WHERE state = 'pending' AND selection_json IS NULL",
                [],
            )?;
            let mut statement = tx.prepare(
                "SELECT send_id, record_id, channel, chat_id, model_id,                  selection_revision, credential_generation, account_fingerprint,                  attachments_digest, content_digest, credential_publish_id,                  selection_json, created_at FROM pending_turns WHERE state = 'pending' ORDER BY created_at ASC",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok(RecoveredPendingTurn {
                        send_id: row.get(0)?,
                        message_row_id: row.get(1)?,
                        channel: row.get(2)?,
                        chat_id: row.get(3)?,
                        model_id: row.get(4)?,
                        selection_revision: row.get::<_, i64>(5)? as u64,
                        credential_generation: row.get::<_, i64>(6)? as u64,
                        account_fingerprint: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                        attachments_digest: row.get::<_, Option<String>>(8)?,
                        content_digest: row.get::<_, Option<String>>(9)?,
                        credential_publish_id: row.get::<_, Option<String>>(10)?,
                        selection_json: row.get::<_, Option<String>>(11)?,
                        created_at: row.get(12)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// 按主键读取消息，并校验它属于 `(channel, chat_id)` 的当前会话。
    pub fn message_by_id(
        &self,
        channel: &str,
        chat_id: &str,
        message_id: i64,
    ) -> Result<Option<Message>> {
        self.db().read_snapshot(|conn| {
            let Some(session_id) = crate::session::session_id(conn, channel, chat_id)? else {
                return Ok(None);
            };
            let row: Option<(i64, String)> = conn
                .query_row(
                    "SELECT session_id, data FROM message WHERE id = ?1",
                    params![message_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((row_session_id, data)) = row else {
                return Ok(None);
            };
            if row_session_id != session_id {
                return Ok(None);
            }
            let mut message: Message = serde_json::from_str(&data)
                .map_err(|error| crate::StoreError::Other(format!("消息行解析失败: {error}")))?;
            message.id = message_id;
            Ok(Some(message))
        })
    }

    /// Web 答复提交：票据必须仍是 claimed，且原用户消息仍在当前会话里；
    /// 答复落库与 `claimed → answered` 在同一事务。`model` = 同事务写入的模型
    /// 元数据（可选；与答复同事务避免增量读取游标把晚到的侧表行甩掉）。
    /// 返回同一事务写入的 (会话行 id, 答复行 id)。
    #[allow(clippy::too_many_arguments)]
    pub fn append_web_answer(
        &self,
        channel: &str,
        chat_id: &str,
        message: &Message,
        meta: &MessageMeta,
        send_id: &str,
        // 与「答复 + 票据成功」同事务条件置位的首次外发建立（A04）：答复真的
        // 落库了才建立，而不是等外发通知的结果。
        establish: Option<&EgressEstablish<'_>>,
        model: Option<&crate::session::ModelMetaRecord>,
    ) -> Result<(i64, i64)> {
        self.db().transaction(|tx| {
            let session_id = crate::session::ensure_session(tx, channel, chat_id)?;
            // 答复落库也证明本会话含 Web 来源（与答复同事务）。
            tx.execute(
                "UPDATE session SET has_web_origin = 1, source_version = IFNULL(source_version, 0) + 1 WHERE id = ?1",
                params![session_id],
            )?;
            let (record_id, state): (i64, String) = tx.query_row(
                "SELECT record_id, state FROM pending_turns                  WHERE send_id = ?1 AND channel = ?2 AND chat_id = ?3",
                params![send_id, channel, chat_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if state != "claimed" {
                return Err(crate::StoreError::Other(
                    "发送票据状态已变化，答复未保存".to_string(),
                ));
            }
            let bound: i64 = tx.query_row(
                "SELECT COUNT(*) FROM message WHERE id = ?1 AND session_id = ?2",
                params![record_id, session_id],
                |row| row.get(0),
            )?;
            if bound == 0 {
                return Err(crate::StoreError::Other(
                    "原用户消息已不在当前会话，答复未保存".to_string(),
                ));
            }
            let id = crate::session::insert_message(tx, session_id, message, None)?;
            tx.execute(
                "INSERT OR REPLACE INTO message_meta(message_id, session_id, source, turn_kind, summary_provenance) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    session_id,
                    meta.source.as_str(),
                    meta.turn_kind.as_str(),
                    meta.summary_provenance.map(|value| value.as_str())
                ],
            )?;
            if let Some(model) = model {
                crate::session::insert_model_meta(tx, session_id, id, model)?;
            }
            let changed = tx.execute(
                "UPDATE pending_turns SET state = 'answered'                  WHERE send_id = ?1 AND state = 'claimed'",
                params![send_id],
            )?;
            if changed == 0 {
                return Err(crate::StoreError::Other(
                    "发送票据状态已变化，答复未保存".to_string(),
                ));
            }
            if let Some(establish) = establish {
                mark_established_tx(tx, establish)?;
            }
            if *meta == MessageMeta::assistant_chat() {
                crate::session::mark_reply_unread_tx(tx, channel, chat_id, session_id, id, message)?;
            }
            Ok((session_id, id))
        })
    }

    /// 读取某条消息的来源元数据（测试/诊断用）。
    pub fn message_meta(&self, message_id: i64) -> Result<Option<MessageMeta>> {
        self.db().read_snapshot(|conn| {
            let row = conn
                .query_row(
                    "SELECT source, turn_kind, summary_provenance FROM message_meta WHERE message_id = ?1",
                    params![message_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((source, turn_kind, provenance)) = row else {
                return Ok(None);
            };
            let Some(source) = MessageSourceKind::parse(&source) else {
                return Ok(None);
            };
            let turn_kind = match turn_kind.as_str() {
                "normal_chat" => TurnKind::NormalChat,
                "bot" => TurnKind::Bot,
                "group" => TurnKind::Group,
                "cron" => TurnKind::Cron,
                "heartbeat" => TurnKind::Heartbeat,
                "workflow" => TurnKind::Workflow,
                "tool" => TurnKind::Tool,
                _ => return Ok(None),
            };
            let provenance = provenance.and_then(|value| match value.as_str() {
                "user_only" => Some(SummaryProvenance::UserOnly),
                "mixed" => Some(SummaryProvenance::Mixed),
                "unknown" => Some(SummaryProvenance::Unknown),
                _ => None,
            });
            Ok(Some(MessageMeta {
                source,
                turn_kind,
                summary_provenance: provenance,
            }))
        })
    }
}

fn read_pending_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingTurn> {
    let state: String = row.get(7)?;
    Ok(PendingTurn {
        send_id: row.get(0)?,
        record_id: row.get(1)?,
        channel: row.get(2)?,
        chat_id: row.get(3)?,
        model_id: row.get(4)?,
        selection_revision: row.get::<_, i64>(5)? as u64,
        credential_generation: row.get::<_, i64>(6)? as u64,
        state: PendingTurnState::parse(&state).unwrap_or(PendingTurnState::Expired),
        created_at: row.get(8)?,
        account_fingerprint: row.get::<_, Option<String>>(9)?,
        attachments_digest: row.get::<_, Option<String>>(10)?,
        content_digest: row.get::<_, Option<String>>(11)?,
        credential_publish_id: row.get::<_, Option<String>>(12)?,
        selection_json: row.get::<_, Option<String>>(13)?,
    })
}

// ---------------------------------------------------------------------------
// 多模型对比（§25.2 / §26.2）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiChat {
    pub id: String,
    pub title: String,
    pub created_ts: i64,
    pub updated_ts: i64,
}

/// 侧栏会话摘要行（评审 P2-2）：会话元数据 + 席位数，单条聚合 SQL 一次取齐。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiChatBriefRow {
    pub id: String,
    pub title: String,
    pub updated_ts: i64,
    pub participants: i64,
    pub member_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiParticipant {
    pub id: String,
    pub chat_id: String,
    pub vendor: String,
    pub model: String,
    pub label: String,
    pub effort: Option<String>,
    pub search: bool,
    pub position: i64,
    pub created_ts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiRound {
    pub id: String,
    pub chat_id: String,
    pub user_text: String,
    pub created_ts: i64,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiAttempt {
    pub id: String,
    pub round_id: String,
    pub participant_id: String,
    pub attempt_no: i64,
    pub vendor: String,
    pub model: String,
    /// 入轮时的展示名快照（总结归因不随参与者改名漂移）。
    pub label: String,
    pub effort: Option<String>,
    pub search: bool,
    pub state: String,
    pub error_code: Option<String>,
    /// 入轮时确认过的实际历史投影（JSON：`[[role, content], ...]`）；重试复用。
    pub projection_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiMessage {
    pub id: String,
    pub chat_id: String,
    pub participant_id: String,
    pub round_id: String,
    pub attempt_id: Option<String>,
    pub role: String,
    pub content: String,
    pub status: Option<String>,
    pub error_code: Option<String>,
    pub ts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiSummary {
    pub id: String,
    pub chat_id: String,
    pub round_id: Option<String>,
    pub summarizer: String,
    pub template: String,
    pub content: String,
    pub ts: i64,
}

/// 外发预览票据（§26.1 / §26.3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiPreview {
    pub id: String,
    pub chat_id: String,
    pub kind: String,
    /// send：第一次绑定的轮次；retry/summary：预览时指定的轮次。
    pub round_id: Option<String>,
    /// retry：目标参与者；summary：总结模型标识；send：空串。
    pub target: String,
    pub payload: String,
    pub fingerprint: String,
    pub created_ts: i64,
    pub consumed_ts: Option<i64>,
}

/// 多模型对比的 SQL 访问（薄封装；事务边界由运行时/桌面负责）。
#[derive(Clone)]
pub struct FreeMultiStore {
    store: SessionStore,
}

impl FreeMultiStore {
    pub fn new(store: SessionStore) -> Self {
        FreeMultiStore { store }
    }

    /// 分组被删除时，冲突副本只换分组标识，成员会话本身没有被删除或复制。
    pub fn session_group_origin(id: &str) -> &str {
        id.split_once("_copy_")
            .filter(|(_, suffix)| {
                suffix.len() == 32 && suffix.bytes().all(|c| c.is_ascii_hexdigit())
            })
            .map_or(id, |(original, _)| original)
    }

    // position 是身份的一部分，删除后不补号。0 表示非会话席位或不可信的同步记录，
    // 仍计入旧版对比的席位数，但不能据此访问其他本机会话。
    const POSITIONS: &str = "(SELECT json_group_array(CASE WHEN p.vendor='session' \
        AND p.position>0 AND p.id=c.id||'-'||p.position THEN p.position ELSE 0 END) \
        FROM free_multi_participants p WHERE p.chat_id=c.id)";

    fn member_ids(id: &str, positions: &[i64]) -> Result<Vec<String>> {
        let origin = Self::session_group_origin(id);
        if !origin.starts_with("ms-")
            || !origin
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || origin.contains("-s-")
            || positions.contains(&0)
        {
            return Err(crate::StoreError::Other("并行对话成员记录无效".into()));
        }
        Ok(positions.iter().map(|p| format!("{origin}-{p}")).collect())
    }

    fn positions(tx: &rusqlite::Connection, id: &str) -> Result<Vec<i64>> {
        let json: String = tx
            .query_row(
                &format!(
                    "SELECT {} FROM free_multi_chats c WHERE c.id=?1",
                    Self::POSITIONS
                ),
                [id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| crate::StoreError::Other("分组不存在".into()))?;
        let mut positions: Vec<i64> = serde_json::from_str(&json)?;
        positions.sort_unstable();
        Ok(positions)
    }

    pub fn session_member_ids(&self, id: &str) -> Result<Vec<String>> {
        self.store
            .db()
            .read_snapshot(|tx| Self::member_ids(id, &Self::positions(tx, id)?))
    }

    /// A group owns only its membership and summaries. Each member has a normal
    /// desktop session from creation, including before its first message.
    pub fn create_session_group(
        &self,
        id: &str,
        title: &str,
        count: usize,
        now: i64,
    ) -> Result<()> {
        if !(2..=8).contains(&count) {
            return Err(crate::StoreError::Other("请选择 2–8 个会话".into()));
        }
        self.store.db().transaction(|tx| {
            tx.execute(
                "INSERT INTO free_multi_chats(id,title,created_ts,updated_ts) VALUES (?1,?2,?3,?3)",
                params![id, title, now],
            )?;
            for index in 1..=count {
                let member = format!("{id}-{index}");
                if crate::session::session_id(tx, "desktop", &member)?.is_some() {
                    return Err(crate::StoreError::Other("会话已存在，请重新创建".into()));
                }
                ensure_session(tx, "desktop", &member)?;
                tx.execute(
                    "INSERT INTO free_multi_participants(id,chat_id,vendor,model,label,position,created_ts) \
                     VALUES (?1,?2,'session','',?3,?4,?5)",
                    params![member, id, format!("会话 {index}"), index as i64, now],
                )?;
            }
            Ok(())
        })
    }

    pub fn add_session_members(&self, id: &str, count: usize, now: i64) -> Result<Vec<String>> {
        self.store.db().transaction(|tx| {
            let positions = Self::positions(tx, id)?;
            Self::member_ids(id, &positions)?;
            if !(1..=8).contains(&count) || positions.len() + count > 8 {
                return Err(crate::StoreError::Other("每组最多 8 个会话".into()));
            }
            let origin = Self::session_group_origin(id);
            // 同一秒重加、离线多端同时添加都不能复用旧会话或同步墓碑的键。
            let mut position = now
                .saturating_mul(1_000_000_000)
                .max(positions.last().copied().unwrap_or(8));
            let mut members = Vec::with_capacity(count);
            for index in positions.len() + 1..=positions.len() + count {
                position = position
                    .checked_add(i64::from(rand::random::<u32>()) + 1)
                    .ok_or_else(|| crate::StoreError::Other("并行对话成员编号无效".into()))?;
                let member = format!("{origin}-{position}");
                if member.len() > 64
                    || crate::session::session_id(tx, "desktop", &member)?.is_some()
                    || crate::session::raw::commit_epoch_get_tx(tx, "desktop", &member)? != 0
                {
                    return Err(crate::StoreError::Other("会话标识无效或已存在，请重试".into()));
                }
                ensure_session(tx, "desktop", &member)?;
                tx.execute(
                    "INSERT INTO free_multi_participants(id,chat_id,vendor,model,label,position,created_ts) \
                     VALUES (?1,?2,'session','',?3,?4,?5)",
                    params![format!("{id}-{position}"), id, format!("会话 {index}"), position, now],
                )?;
                members.push(member);
            }
            Ok(members)
        })
    }

    /// 只移除本机没有对应会话的席位。同步刚刚补齐了会话时必须重新走确认删除。
    pub fn remove_missing_session_member(&self, id: &str, member: &str) -> Result<()> {
        self.store.db().transaction(|tx| {
            let positions = Self::positions(tx, id)?;
            let ids = Self::member_ids(id, &positions)?;
            let index = ids
                .iter()
                .position(|m| m == member)
                .ok_or_else(|| crate::StoreError::Other("会话已不在分组中".into()))?;
            if crate::session::session_id(tx, "desktop", member)?.is_some() {
                return Err(crate::StoreError::Other(
                    "会话记录已变化，请刷新后重试".into(),
                ));
            }
            tx.execute(
                "DELETE FROM free_multi_participants WHERE chat_id=?1 AND position=?2",
                params![id, positions[index]],
            )?;
            Ok(())
        })
    }

    /// 区分归档与缺失/未回答，生成总结时不列出已归档的会话。
    pub fn session_member_archived(&self, member: &str) -> Result<bool> {
        Ok(self
            .store
            .session_summary("desktop", member)?
            .is_some_and(|row| row.archived))
    }

    /// Read only final user-facing text. Never forward tool output, reasoning,
    /// imported history or the previous answer after an unanswered follow-up.
    /// Tool results and media also use Role::User but have no user_chat provenance.
    pub fn latest_group_answer(&self, member: &str) -> Result<Option<(String, String, String)>> {
        self.store.db().read_snapshot(|db| {
            let Some(sid) = crate::session::session_id(db, "desktop", member)? else {
                return Ok(None);
            };
            // 跨端追问没有本机 message_meta。它不能作为外发材料，也不能越过它取旧回答。
            let pair = db.query_row(
                "SELECT q.data, a.data, COALESCE(model.model,'') FROM message q \
                 JOIN message_meta qm ON qm.message_id=q.id AND qm.source='user' AND qm.turn_kind='normal_chat' \
                 JOIN message a ON a.session_id=q.session_id AND a.id>q.id AND a.role='assistant' \
                 JOIN message_meta am ON am.message_id=a.id AND am.source='assistant' AND am.turn_kind='normal_chat' \
                 LEFT JOIN message_model_meta model ON model.message_id=a.id \
                 WHERE q.session_id=?1 AND q.id=(SELECT MAX(message_id) FROM message_meta \
                   WHERE session_id=?1 AND source='user' AND turn_kind='normal_chat') \
                   AND NOT EXISTS (SELECT 1 FROM message next WHERE next.session_id=?1 \
                     AND next.id>a.id AND next.role='user' AND next.meta IS NULL) \
                   AND EXISTS (SELECT 1 FROM session WHERE id=?1 AND archived_at IS NULL) \
                 ORDER BY a.id DESC LIMIT 1",
                [sid],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
            ).optional()?;
            let Some((question, answer, model)) = pair else { return Ok(None) };
            let text = |raw: &str| -> Result<String> {
                let msg: Message = serde_json::from_str(raw)?;
                Ok(msg.content.iter().filter_map(|block| block.as_text()).collect::<Vec<_>>().join("\n"))
            };
            Ok(Some((text(&question)?, text(&answer)?, model)))
        })
    }

    pub fn create_chat(&self, id: &str, title: &str, now: i64) -> Result<MultiChat> {
        self.store.db().transaction(|tx| {
            tx.execute(
                "INSERT INTO free_multi_chats(id, title, created_ts, updated_ts) VALUES (?1, ?2, ?3, ?3)",
                params![id, title, now],
            )?;
            Ok(())
        })?;
        Ok(MultiChat {
            id: id.to_string(),
            title: title.to_string(),
            created_ts: now,
            updated_ts: now,
        })
    }

    pub fn list_chats(&self) -> Result<Vec<MultiChat>> {
        self.store.db().read_snapshot(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, title, created_ts, updated_ts FROM free_multi_chats ORDER BY updated_ts DESC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(MultiChat {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    created_ts: row.get(2)?,
                    updated_ts: row.get(3)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 侧栏会话摘要行（评审 P2-2）：单条聚合 SQL 返回会话元数据 + 席位数，
    /// 不做逐会话子查询——并发删除时多次查询可能各自来自不同数据库快照。
    pub fn list_chat_briefs(&self) -> Result<Vec<MultiChatBriefRow>> {
        self.store.db().read_snapshot(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT c.id, c.title, MAX(c.updated_ts, \
                        COALESCE((SELECT MAX(s.updated_at) / 1000 FROM free_multi_participants p \
                          JOIN session s ON s.channel='desktop' AND s.chat_id=CASE \
                            WHEN instr(c.id,'_copy_')>0 THEN substr(c.id,1,instr(c.id,'_copy_')-1)||'-'||p.position \
                            ELSE p.id END \
                          WHERE p.chat_id=c.id AND p.vendor='session' AND s.archived_at IS NULL), 0), \
                        COALESCE((SELECT MAX(m.ts) FROM free_multi_summaries m WHERE m.chat_id=c.id), 0)) AS last_ts, \
                        {} \
                 FROM free_multi_chats c ORDER BY last_ts DESC, c.rowid DESC",
                Self::POSITIONS,
            ))?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let mut positions: Vec<i64> = serde_json::from_str(&row.get::<_, String>(3)?)?;
                positions.sort_unstable();
                out.push(MultiChatBriefRow {
                    member_ids: Self::member_ids(&id, &positions).unwrap_or_default(),
                    id,
                    title: row.get(1)?,
                    updated_ts: row.get(2)?,
                    participants: positions.len() as i64,
                });
            }
            Ok(out)
        })
    }

    pub fn get_chat(&self, id: &str) -> Result<Option<MultiChat>> {
        self.store.db().read_snapshot(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, title, created_ts, updated_ts FROM free_multi_chats WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(MultiChat {
                            id: row.get(0)?,
                            title: row.get(1)?,
                            created_ts: row.get(2)?,
                            updated_ts: row.get(3)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    pub fn touch_chat(&self, id: &str, now: i64) -> Result<()> {
        self.store.db().transaction(|tx| {
            tx.execute(
                "UPDATE free_multi_chats SET updated_ts = ?2 WHERE id = ?1",
                params![id, now],
            )?;
            Ok(())
        })
    }

    /// 重命名对比会话（2026-12-09 问题 1）：只改 title，不动 updated_ts——
    /// 与普通会话改名一致（写 kv 标题不碰记录时间），改名不应把会话顶到
    /// 列表最上面。0 行受影响 = 会话不存在（与 detail() 的同文案对齐）。
    pub fn rename_chat(&self, id: &str, title: &str) -> Result<()> {
        self.store.db().transaction(|tx| {
            let n = tx.execute(
                "UPDATE free_multi_chats SET title = ?2 WHERE id = ?1",
                params![id, title],
            )?;
            if n == 0 {
                return Err(crate::StoreError::Other("会话不存在".into()));
            }
            Ok(())
        })
    }

    pub fn delete_chat(&self, id: &str) -> Result<()> {
        self.store.db().transaction(|tx| {
            // 外键级联删除 participants/rounds/attempts/messages/summaries/previews。
            tx.execute("DELETE FROM free_multi_chats WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    pub fn add_participant(&self, participant: &MultiParticipant) -> Result<()> {
        self.store.db().transaction(|tx| {
            tx.execute(
                "INSERT INTO free_multi_participants(id, chat_id, vendor, model, label, effort, search, position, created_ts) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    participant.id,
                    participant.chat_id,
                    participant.vendor,
                    participant.model,
                    participant.label,
                    participant.effort,
                    participant.search as i64,
                    participant.position,
                    participant.created_ts
                ],
            )?;
            Ok(())
        })
    }

    pub fn participants(&self, chat_id: &str) -> Result<Vec<MultiParticipant>> {
        self.store.db().read_snapshot(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, chat_id, vendor, model, label, effort, search, position, created_ts \
                 FROM free_multi_participants WHERE chat_id = ?1 ORDER BY position ASC, created_ts ASC",
            )?;
            let rows = stmt.query_map(params![chat_id], |row| {
                Ok(MultiParticipant {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    vendor: row.get(2)?,
                    model: row.get(3)?,
                    label: row.get(4)?,
                    effort: row.get(5)?,
                    search: row.get::<_, i64>(6)? != 0,
                    position: row.get(7)?,
                    created_ts: row.get(8)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn get_participant(&self, id: &str) -> Result<Option<MultiParticipant>> {
        self.store.db().read_snapshot(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, chat_id, vendor, model, label, effort, search, position, created_ts                      FROM free_multi_participants WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(MultiParticipant {
                            id: row.get(0)?,
                            chat_id: row.get(1)?,
                            vendor: row.get(2)?,
                            model: row.get(3)?,
                            label: row.get(4)?,
                            effort: row.get(5)?,
                            search: row.get::<_, i64>(6)? != 0,
                            position: row.get(7)?,
                            created_ts: row.get(8)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    pub fn update_participant(
        &self,
        id: &str,
        model: Option<(&str, &str)>,
        effort: Option<Option<&str>>,
        search: Option<bool>,
        label: Option<&str>,
    ) -> Result<()> {
        self.store.db().transaction(|tx| {
            if let Some((vendor, model)) = model {
                tx.execute(
                    "UPDATE free_multi_participants SET vendor = ?2, model = ?3 WHERE id = ?1",
                    params![id, vendor, model],
                )?;
            }
            if let Some(effort) = effort {
                tx.execute(
                    "UPDATE free_multi_participants SET effort = ?2 WHERE id = ?1",
                    params![id, effort],
                )?;
            }
            if let Some(search) = search {
                tx.execute(
                    "UPDATE free_multi_participants SET search = ?2 WHERE id = ?1",
                    params![id, search as i64],
                )?;
            }
            if let Some(label) = label {
                tx.execute(
                    "UPDATE free_multi_participants SET label = ?2 WHERE id = ?1",
                    params![id, label],
                )?;
            }
            Ok(())
        })
    }

    pub fn remove_participant(&self, id: &str) -> Result<()> {
        self.store.db().transaction(|tx| {
            // 已提交轮次的消息保留（participant_id 仍在 messages 里，用于历史展示）。
            tx.execute(
                "DELETE FROM free_multi_participants WHERE id = ?1",
                params![id],
            )?;
            Ok(())
        })
    }

    /// 一轮广播的原子入口：轮次 + 全量尝试 + 每个参与者的用户行**同一事务**。
    ///
    /// 全部尝试先落 `queued` 再派发，避免首个快速失败在其余成员入轮前把本轮收尾。
    /// 同一事务内创建轮次、尝试、用户行，并刷新会话时间戳。
    ///
    /// `touch_ts` 同步更新 `chat` 的更新时间：拆成两步会让「入轮成功但 touch 失败」
    /// 留下无 worker 的 queued 行（B02）。
    pub fn create_round_with_attempts(
        &self,
        round: &MultiRound,
        attempts: &[MultiAttempt],
        user_messages: &[MultiMessage],
        touch_ts: i64,
        // 预览绑定并入同一事务（B02）：轮次/尝试/用户行任一失败则绑定一并回滚，
        // 预览不会被「入轮失败」白白消费。None = 不绑（无预览的调用方）。
        preview_id: Option<&str>,
    ) -> Result<()> {
        self.store.db().transaction(|tx| {
            if let Some(preview_id) = preview_id {
                let changed = tx.execute(
                    "UPDATE free_multi_previews SET round_id = ?2                      WHERE id = ?1 AND (round_id IS NULL OR round_id = ?2)",
                    params![preview_id, round.id],
                )?;
                if changed == 0 {
                    return Err(crate::StoreError::Other(
                        "预览已授权其他轮次，请重新确认".to_string(),
                    ));
                }
            }
            tx.execute(
                "INSERT INTO free_multi_rounds(id, chat_id, user_text, created_ts, state)                  VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    round.id,
                    round.chat_id,
                    round.user_text,
                    round.created_ts,
                    round.state
                ],
            )?;
            for attempt in attempts {
                tx.execute(
                    "INSERT INTO free_multi_attempts(id, round_id, participant_id, attempt_no, vendor, model, label, effort, search, state, error_code, started_ts, finished_ts, projection_json)                      VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, NULL, ?12)",
                    params![
                        attempt.id,
                        attempt.round_id,
                        attempt.participant_id,
                        attempt.attempt_no,
                        attempt.vendor,
                        attempt.model,
                        attempt.label,
                        attempt.effort,
                        attempt.search as i64,
                        attempt.state,
                        attempt.error_code,
                        attempt.projection_json
                    ],
                )?;
            }
            for message in user_messages {
                tx.execute(
                    "INSERT INTO free_multi_messages(id, chat_id, participant_id, round_id, attempt_id, role, content, status, error_code, ts)                      VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        message.id,
                        message.chat_id,
                        message.participant_id,
                        message.round_id,
                        message.attempt_id,
                        message.role,
                        message.content,
                        message.status,
                        message.error_code,
                        message.ts
                    ],
                )?;
            }
            // 会话时间戳与入轮同一事务：失败则整轮回滚（不留孤立尝试）。
            tx.execute(
                "UPDATE free_multi_chats SET updated_ts = ?2 WHERE id = ?1",
                params![round.chat_id, touch_ts],
            )?;
            Ok(())
        })
    }

    pub fn create_round(&self, round: &MultiRound) -> Result<()> {
        self.store.db().transaction(|tx| {
            tx.execute(
                "INSERT INTO free_multi_rounds(id, chat_id, user_text, created_ts, state) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    round.id,
                    round.chat_id,
                    round.user_text,
                    round.created_ts,
                    round.state
                ],
            )?;
            Ok(())
        })
    }

    pub fn latest_round(&self, chat_id: &str) -> Result<Option<MultiRound>> {
        self.store.db().read_snapshot(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, chat_id, user_text, created_ts, state FROM free_multi_rounds \
                     WHERE chat_id = ?1 ORDER BY created_ts DESC, rowid DESC LIMIT 1",
                    params![chat_id],
                    |row| {
                        Ok(MultiRound {
                            id: row.get(0)?,
                            chat_id: row.get(1)?,
                            user_text: row.get(2)?,
                            created_ts: row.get(3)?,
                            state: row.get(4)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    pub fn get_round(&self, round_id: &str) -> Result<Option<MultiRound>> {
        self.store.db().read_snapshot(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, chat_id, user_text, created_ts, state FROM free_multi_rounds WHERE id = ?1",
                    params![round_id],
                    |row| {
                        Ok(MultiRound {
                            id: row.get(0)?,
                            chat_id: row.get(1)?,
                            user_text: row.get(2)?,
                            created_ts: row.get(3)?,
                            state: row.get(4)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// 本轮全部尝试终结且无在途时把轮次置 done；返回是否发生跃迁。
    pub fn finish_round_if_idle(&self, round_id: &str, chat_id: &str) -> Result<bool> {
        self.store.db().transaction(|tx| {
            let changed = tx.execute(
                "UPDATE free_multi_rounds SET state = 'done'                  WHERE id = ?1 AND chat_id = ?2 AND state = 'running'                    AND EXISTS (SELECT 1 FROM free_multi_attempts WHERE round_id = ?1)                    AND NOT EXISTS (SELECT 1 FROM free_multi_attempts WHERE round_id = ?1 AND state IN ('queued', 'running'))",
                params![round_id, chat_id],
            )?;
            Ok(changed > 0)
        })
    }

    /// 返回是否发生状态跃迁（并发收尾只有一个能把轮次推进到终态）。
    pub fn set_round_state(&self, round_id: &str, state: &str) -> Result<bool> {
        self.store.db().transaction(|tx| {
            let changed = tx.execute(
                "UPDATE free_multi_rounds SET state = ?2 WHERE id = ?1 AND state <> ?2",
                params![round_id, state],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn create_attempt(&self, attempt: &MultiAttempt) -> Result<()> {
        self.store.db().transaction(|tx| {
            tx.execute(
                "INSERT INTO free_multi_attempts(id, round_id, participant_id, attempt_no, vendor, model, label, effort, search, state, error_code, started_ts, finished_ts, projection_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, NULL, ?12)",
                params![
                    attempt.id,
                    attempt.round_id,
                    attempt.participant_id,
                    attempt.attempt_no,
                    attempt.vendor,
                    attempt.model,
                    attempt.label,
                    attempt.effort,
                    attempt.search as i64,
                    attempt.state,
                    attempt.error_code,
                    attempt.projection_json
                ],
            )?;
            Ok(())
        })
    }

    pub fn attempts(&self, round_id: &str) -> Result<Vec<MultiAttempt>> {
        self.store.db().read_snapshot(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, round_id, participant_id, attempt_no, vendor, model, label, effort, search, state, error_code, projection_json \
                 FROM free_multi_attempts WHERE round_id = ?1 ORDER BY started_ts ASC, attempt_no ASC",
            )?;
            let rows = stmt.query_map(params![round_id], |row| {
                Ok(MultiAttempt {
                    id: row.get(0)?,
                    round_id: row.get(1)?,
                    participant_id: row.get(2)?,
                    attempt_no: row.get(3)?,
                    vendor: row.get(4)?,
                    model: row.get(5)?,
                    label: row.get(6)?,
                    effort: row.get(7)?,
                    search: row.get::<_, i64>(8)? != 0,
                    state: row.get(9)?,
                    error_code: row.get(10)?,
                    projection_json: row.get(11)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn finish_attempt(
        &self,
        attempt_id: &str,
        state: &str,
        error_code: Option<&str>,
        now: i64,
    ) -> Result<()> {
        self.store.db().transaction(|tx| {
            tx.execute(
                "UPDATE free_multi_attempts SET state = ?2, error_code = ?3, finished_ts = ?4 WHERE id = ?1",
                params![attempt_id, state, error_code, now],
            )?;
            Ok(())
        })
    }

    /// 答复（或错误行）与尝试终态**同一事务**提交。
    /// 重试的原子入口：可选地消费 retry 票据，然后在同一事务里确认「该参与者
    /// 本轮没有在途尝试」、分配唯一 `attempt_no` 并创建尝试（§26.2）。
    ///
    /// 返回 `None` 表示票据已被使用（调用方要求重新确认）。
    #[allow(clippy::too_many_arguments)]
    /// 取某轮某参与者最近一次尝试的冻结投影（重试复用）。
    pub fn attempt_projection(
        &self,
        round_id: &str,
        participant_id: &str,
    ) -> Result<Option<String>> {
        self.store.db().read_snapshot(|conn| {
            Ok(conn
                .query_row(
                    "SELECT projection_json FROM free_multi_attempts \
                     WHERE round_id = ?1 AND participant_id = ?2 AND projection_json IS NOT NULL \
                     ORDER BY attempt_no DESC LIMIT 1",
                    params![round_id, participant_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_retry_attempt(
        &self,
        preview_id: Option<&str>,
        now: i64,
        id: &str,
        round_id: &str,
        participant_id: &str,
        vendor: &str,
        model: &str,
        label: &str,
        effort: Option<&str>,
        search: bool,
        projection_json: Option<&str>,
    ) -> Result<Option<MultiAttempt>> {
        self.store.db().transaction(|tx| {
            if let Some(preview_id) = preview_id {
                let consumed = tx.execute(
                    "UPDATE free_multi_previews SET consumed_ts = ?2 \
                     WHERE id = ?1 AND consumed_ts IS NULL",
                    params![preview_id, now],
                )?;
                if consumed == 0 {
                    return Ok(None);
                }
            }
            let inflight: i64 = tx.query_row(
                "SELECT COUNT(*) FROM free_multi_attempts \
                 WHERE round_id = ?1 AND participant_id = ?2 AND state IN ('queued', 'running')",
                params![round_id, participant_id],
                |row| row.get(0),
            )?;
            if inflight > 0 {
                return Err(crate::StoreError::Other(
                    "该参与者仍在执行，请等待完成或先取消".to_string(),
                ));
            }
            let attempt_no: i64 = tx.query_row(
                "SELECT COALESCE(MAX(attempt_no), 0) + 1 FROM free_multi_attempts \
                 WHERE round_id = ?1 AND participant_id = ?2",
                params![round_id, participant_id],
                |row| row.get(0),
            )?;
            // 重试属于该轮的新一轮执行：同事务把轮次从 done 重开为 running。
            tx.execute(
                "UPDATE free_multi_rounds SET state = 'running' WHERE id = ?1 AND state = 'done'",
                params![round_id],
            )?;
            tx.execute(
                "INSERT INTO free_multi_attempts(id, round_id, participant_id, attempt_no, vendor, model, label, effort, search, state, error_code, started_ts, finished_ts, projection_json) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'queued', NULL, NULL, NULL, ?10)",
                params![
                    id,
                    round_id,
                    participant_id,
                    attempt_no,
                    vendor,
                    model,
                    label,
                    effort,
                    search as i64,
                    projection_json
                ],
            )?;
            Ok(Some(MultiAttempt {
                id: id.to_string(),
                round_id: round_id.to_string(),
                participant_id: participant_id.to_string(),
                attempt_no,
                vendor: vendor.to_string(),
                model: model.to_string(),
                label: label.to_string(),
                effort: effort.map(str::to_string),
                search,
                projection_json: projection_json.map(str::to_string),
                state: "queued".to_string(),
                error_code: None,
            }))
        })
    }

    /// 派发开始：queued → running（只对仍是 queued 的尝试生效）。
    /// 转入 running；返回 false 表示已被取消/已终态（调用方不得继续执行）。
    pub fn start_attempt(&self, attempt_id: &str) -> Result<bool> {
        self.store.db().transaction(|tx| {
            let changed = tx.execute(
                "UPDATE free_multi_attempts SET state = 'running'                  WHERE id = ?1 AND state = 'queued'",
                params![attempt_id],
            )?;
            Ok(changed > 0)
        })
    }

    /// 取消在途尝试（排队 + 运行）：与提交事务的条件更新互斥。
    pub fn cancel_inflight(
        &self,
        chat_id: &str,
        participant_id: Option<&str>,
        now: i64,
    ) -> Result<usize> {
        self.store.db().transaction(|tx| {
            let changed = match participant_id {
                Some(participant_id) => tx.execute(
                    "UPDATE free_multi_attempts SET state = 'cancelled', finished_ts = ?3                      WHERE participant_id = ?2 AND state IN ('queued', 'running')                        AND round_id IN (SELECT id FROM free_multi_rounds WHERE chat_id = ?1)",
                    params![chat_id, participant_id, now],
                )?,
                None => tx.execute(
                    "UPDATE free_multi_attempts SET state = 'cancelled', finished_ts = ?2                      WHERE state IN ('queued', 'running')                        AND round_id IN (SELECT id FROM free_multi_rounds WHERE chat_id = ?1)",
                    params![chat_id, now],
                )?,
            };
            Ok(changed)
        })
    }

    /// 尝试终态条件更新 + 答复/错误行**同一事务**。
    ///
    /// 只有仍处于 `queued`/`running` 的尝试能收口（取消、迟到回调、旧尝试
    /// 都不能补写）；条件更新失败则整事务回滚、不写消息。
    pub fn finish_attempt_with_message(
        &self,
        message: &MultiMessage,
        attempt_id: &str,
        state: &str,
        error_code: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        self.store.db().transaction(|tx| {
            let changed = tx.execute(
                "UPDATE free_multi_attempts SET state = ?2, error_code = ?3, finished_ts = ?4                  WHERE id = ?1 AND state IN ('queued', 'running')",
                params![attempt_id, state, error_code, now],
            )?;
            if changed == 0 {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO free_multi_messages(id, chat_id, participant_id, round_id, attempt_id, role, content, status, error_code, ts)                  VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    message.id,
                    message.chat_id,
                    message.participant_id,
                    message.round_id,
                    message.attempt_id,
                    message.role,
                    message.content,
                    message.status,
                    message.error_code,
                    message.ts
                ],
            )?;
            Ok(true)
        })
    }

    pub fn append_message(&self, message: &MultiMessage) -> Result<()> {
        self.store.db().transaction(|tx| {
            tx.execute(
                "INSERT INTO free_multi_messages(id, chat_id, participant_id, round_id, attempt_id, role, content, status, error_code, ts) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    message.id,
                    message.chat_id,
                    message.participant_id,
                    message.round_id,
                    message.attempt_id,
                    message.role,
                    message.content,
                    message.status,
                    message.error_code,
                    message.ts
                ],
            )?;
            Ok(())
        })
    }

    pub fn messages(&self, chat_id: &str) -> Result<Vec<MultiMessage>> {
        self.store.db().read_snapshot(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, chat_id, participant_id, round_id, attempt_id, role, content, status, error_code, ts \
                 FROM free_multi_messages WHERE chat_id = ?1 ORDER BY ts ASC, rowid ASC",
            )?;
            let rows = stmt.query_map(params![chat_id], |row| {
                Ok(MultiMessage {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    participant_id: row.get(2)?,
                    round_id: row.get(3)?,
                    attempt_id: row.get(4)?,
                    role: row.get(5)?,
                    content: row.get(6)?,
                    status: row.get(7)?,
                    error_code: row.get(8)?,
                    ts: row.get(9)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 某参与者在指定轮次之前的投影线程（用于外发历史）。
    ///
    /// 规则（§26.2）：轮次按插入顺序（rounds.rowid）界定，避免同秒时间戳把
    /// 新轮次的消息算进旧投影；每轮只取该参与者的一条用户消息与**最终成功
    /// 尝试**的助手答复（重试的旧尝试与失败行都不外发）。
    pub fn thread_before_round(
        &self,
        chat_id: &str,
        participant_id: &str,
        round_id: &str,
    ) -> Result<Vec<MultiMessage>> {
        self.thread(chat_id, participant_id, Some(round_id))
    }

    /// 全部已有轮次的投影线程（广播预览用；新轮次另行创建）。
    pub fn thread_all(&self, chat_id: &str, participant_id: &str) -> Result<Vec<MultiMessage>> {
        self.thread(chat_id, participant_id, None)
    }

    fn thread(
        &self,
        chat_id: &str,
        participant_id: &str,
        before_round: Option<&str>,
    ) -> Result<Vec<MultiMessage>> {
        self.store.db().read_snapshot(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.chat_id, m.participant_id, m.round_id, m.attempt_id, m.role, m.content, m.status, m.error_code, m.ts FROM free_multi_messages m JOIN free_multi_rounds r ON r.id = m.round_id LEFT JOIN free_multi_attempts a ON a.id = m.attempt_id WHERE m.chat_id = ?1 AND m.participant_id = ?2 AND (?3 IS NULL OR r.rowid < (SELECT rowid FROM free_multi_rounds WHERE id = ?3)) AND (m.role = 'user' OR (m.role = 'assistant' AND a.state = 'done')) AND m.id = (SELECT m2.id FROM free_multi_messages m2 LEFT JOIN free_multi_attempts a2 ON a2.id = m2.attempt_id WHERE m2.chat_id = m.chat_id AND m2.participant_id = m.participant_id AND m2.round_id = m.round_id AND m2.role = m.role AND (m2.role = 'user' OR (m2.role = 'assistant' AND a2.state = 'done')) ORDER BY COALESCE(a2.attempt_no, 0) DESC, m2.ts DESC, m2.id DESC LIMIT 1) ORDER BY r.rowid ASC, CASE m.role WHEN 'user' THEN 0 ELSE 1 END ASC, m.ts ASC, m.id ASC",
            )?;
            let rows = stmt.query_map(params![chat_id, participant_id, before_round], |row| {
                Ok(MultiMessage {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    participant_id: row.get(2)?,
                    round_id: row.get(3)?,
                    attempt_id: row.get(4)?,
                    role: row.get(5)?,
                    content: row.get(6)?,
                    status: row.get(7)?,
                    error_code: row.get(8)?,
                    ts: row.get(9)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    /// 启动清空所有外发预览票据（进程重启后旧确认/预览一律失效）。
    pub fn clear_previews(&self) -> Result<usize> {
        self.store.db().transaction(|tx| {
            let n = tx.execute("DELETE FROM free_multi_previews", [])?;
            Ok(n)
        })
    }

    /// 启动清空主会话的「首次外发」确认与预览（重启后需重新确认，§15.3）。
    pub fn clear_web_egress_state(&self) -> Result<usize> {
        self.store.db().transaction(|tx| {
            let n = tx.execute(
                "DELETE FROM kv WHERE key LIKE 'web_egress/%' OR key LIKE 'web_egress_preview/%'",
                [],
            )?;
            Ok(n)
        })
    }

    /// 启动收口：没有运行任务的未完成尝试/轮次标 `interrupted`（§26.2）。
    pub fn recover_interrupted(&self, now: i64) -> Result<usize> {
        self.store.db().transaction(|tx| {
            let attempts = tx.execute(
                "UPDATE free_multi_attempts SET state = 'interrupted', error_code = 'interrupted', finished_ts = ?1 \
                 WHERE state IN ('queued', 'running')",
                params![now],
            )?;
            tx.execute(
                "UPDATE free_multi_rounds SET state = 'interrupted' \
                 WHERE state = 'running' \
                   AND NOT EXISTS (SELECT 1 FROM free_multi_attempts a WHERE a.round_id = free_multi_rounds.id \
                                   AND a.state IN ('queued', 'running'))",
                [],
            )?;
            Ok(attempts)
        })
    }

    /// 单会话收口（2026-12-09）：同 [`Self::recover_interrupted`] 的语义，但
    /// 范围限定该会话——运行中的 `get`/`send` 按需调用（调用方已确认该会话
    /// 无活动 run），把无所有者的 queued/running 孤儿尝试标 interrupted。
    pub fn recover_interrupted_chat(&self, now: i64, chat_id: &str) -> Result<usize> {
        self.store.db().transaction(|tx| {
            let attempts = tx.execute(
                "UPDATE free_multi_attempts SET state = 'interrupted', error_code = 'interrupted', finished_ts = ?1 \
                 WHERE state IN ('queued', 'running') \
                   AND round_id IN (SELECT id FROM free_multi_rounds WHERE chat_id = ?2)",
                params![now, chat_id],
            )?;
            tx.execute(
                "UPDATE free_multi_rounds SET state = 'interrupted' \
                 WHERE chat_id = ?2 AND state = 'running' \
                   AND NOT EXISTS (SELECT 1 FROM free_multi_attempts a WHERE a.round_id = free_multi_rounds.id \
                                   AND a.state IN ('queued', 'running'))",
                params![now, chat_id],
            )?;
            Ok(attempts)
        })
    }

    pub fn create_preview(&self, preview: &MultiPreview) -> Result<()> {
        self.store.db().transaction(|tx| {
            // 顺手清理该会话 1 小时前的过期票据（TTL 10 分钟；只保留近期几条）。
            tx.execute(
                "DELETE FROM free_multi_previews WHERE chat_id = ?1 AND created_ts < ?2",
                params![preview.chat_id, preview.created_ts - 3600],
            )?;
            tx.execute(
                "INSERT INTO free_multi_previews(id, chat_id, kind, round_id, target, payload, fingerprint, created_ts, consumed_ts) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
                params![
                    preview.id,
                    preview.chat_id,
                    preview.kind,
                    preview.round_id,
                    preview.target,
                    preview.payload,
                    preview.fingerprint,
                    preview.created_ts
                ],
            )?;
            Ok(())
        })
    }

    pub fn get_preview(&self, id: &str) -> Result<Option<MultiPreview>> {
        self.store.db().read_snapshot(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, chat_id, kind, round_id, target, payload, fingerprint, created_ts, consumed_ts \
                     FROM free_multi_previews WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(MultiPreview {
                            id: row.get(0)?,
                            chat_id: row.get(1)?,
                            kind: row.get(2)?,
                            round_id: row.get(3)?,
                            target: row.get(4)?,
                            payload: row.get(5)?,
                            fingerprint: row.get(6)?,
                            created_ts: row.get(7)?,
                            consumed_ts: row.get(8)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// 把 send 票据绑定到它授权的唯一轮次；重复绑定同一轮返回 true。
    ///
    /// 绑定失败说明该票据已授权过别的轮次（一次性语义）。
    pub fn bind_preview_round(&self, id: &str, round_id: &str) -> Result<bool> {
        self.store.db().transaction(|tx| {
            let changed = tx.execute(
                "UPDATE free_multi_previews SET round_id = ?2 \
                 WHERE id = ?1 AND (round_id IS NULL OR round_id = ?2)",
                params![id, round_id],
            )?;
            Ok(changed > 0)
        })
    }

    /// 一次性消费（summary 用）；已消费返回 false。
    pub fn consume_preview(&self, id: &str, now: i64) -> Result<bool> {
        self.store.db().transaction(|tx| {
            let changed = tx.execute(
                "UPDATE free_multi_previews SET consumed_ts = ?2 WHERE id = ?1 AND consumed_ts IS NULL",
                params![id, now],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn append_summary(&self, summary: &MultiSummary) -> Result<()> {
        self.store.db().transaction(|tx| {
            tx.execute(
                "INSERT INTO free_multi_summaries(id, chat_id, round_id, summarizer, template, content, ts) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    summary.id,
                    summary.chat_id,
                    summary.round_id,
                    summary.summarizer,
                    summary.template,
                    summary.content,
                    summary.ts
                ],
            )?;
            Ok(())
        })
    }

    /// 全选也只删除用户确认过的 ID。若其中任一份已变动，整批回滚。
    pub fn delete_summaries(&self, chat_id: &str, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Err(crate::StoreError::Other("请选择要删除的总结".into()));
        }
        self.store.db().transaction(|tx| {
            let mut delete =
                tx.prepare("DELETE FROM free_multi_summaries WHERE chat_id = ?1 AND id = ?2")?;
            for id in ids {
                if delete.execute(params![chat_id, id])? != 1 {
                    return Err(crate::StoreError::Other(
                        "总结记录已变化，请重新选择".into(),
                    ));
                }
            }
            Ok(())
        })
    }

    pub fn summaries(&self, chat_id: &str) -> Result<Vec<MultiSummary>> {
        self.store.db().read_snapshot(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, chat_id, round_id, summarizer, template, content, ts FROM free_multi_summaries \
                 WHERE chat_id = ?1 ORDER BY ts ASC, rowid ASC",
            )?;
            let rows = stmt.query_map(params![chat_id], |row| {
                Ok(MultiSummary {
                    id: row.get(0)?,
                    chat_id: row.get(1)?,
                    round_id: row.get(2)?,
                    summarizer: row.get(3)?,
                    template: row.get(4)?,
                    content: row.get(5)?,
                    ts: row.get(6)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }
}

/// 在同一事务里按原授权身份 CAS 置 `established`：授权已被替换/清除则什么都不做。
fn mark_established_tx(
    tx: &rusqlite::Transaction<'_>,
    establish: &EgressEstablish<'_>,
) -> Result<()> {
    let Some(text) = tx
        .query_row(
            "SELECT value FROM kv WHERE key = ?1",
            params![establish.key],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Ok(());
    };
    let same = value.get("authorization_id").and_then(|v| v.as_str())
        == Some(establish.authorization_id)
        && value.get("payload_digest").and_then(|v| v.as_str()) == Some(establish.payload_digest)
        && value.get("generation").and_then(|v| v.as_u64()) == Some(establish.generation)
        && value.get("fingerprint").and_then(|v| v.as_str()) == Some(establish.fingerprint)
        && !establish.authorization_id.is_empty()
        && !establish.payload_digest.is_empty();
    if !same {
        return Ok(());
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("established".into(), serde_json::Value::Bool(true));
    }
    tx.execute(
        "UPDATE kv SET value = ?1, updated_at = ?2 WHERE key = ?3",
        params![serde_json::to_string(&value)?, now_ms(), establish.key],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rclaw_core::{Message, Role};
    use tempfile::tempdir;

    fn store() -> (tempfile::TempDir, SessionStore) {
        let dir = tempdir().unwrap();
        let layout = crate::Layout::new(dir.path().join("agent"));
        (dir, SessionStore::new(layout))
    }

    fn claimed_ticket(s: &SessionStore, send_id: &str) -> i64 {
        let msg = Message::plain(Role::User, "hello");
        let record = s
            .create_web_send(
                "desktop",
                "c1",
                &msg,
                &MessageMeta::user_chat(),
                send_id,
                "deepseek-chat",
                1,
                7,
                None,
                true,
                "fp-1",
                "",
                "digest-test",
                "pub-test",
                "sel-test",
                0,
                100,
            )
            .unwrap();
        assert!(s
            .claim_pending_turn_by_id(send_id, "desktop", "c1", 100, 900)
            .unwrap()
            .is_some());
        record
    }

    fn seed_binding(s: &SessionStore) {
        s.journal()
            .kv_set(
                "web_egress/desktop/c1/deepseek",
                &serde_json::json!({
                    "authorization_id": "a1",
                    "payload_digest": "p1",
                    "generation": 7,
                    "fingerprint": "fp-1",
                    "established": false,
                }),
            )
            .unwrap();
    }

    /// A04：建立与「答复 + 票据成功」同一事务；授权身份不符则保持未建立。
    #[test]
    fn establishment_is_transactional_with_answer() {
        let (_dir, s) = store();
        let _record = claimed_ticket(&s, "send-1");
        seed_binding(&s);
        let establish = EgressEstablish {
            key: "web_egress/desktop/c1/deepseek".to_string(),
            authorization_id: "a1",
            payload_digest: "p1",
            generation: 7,
            fingerprint: "fp-1",
        };
        let answer = Message::plain(Role::Assistant, "hi");
        let (sid, reply) = s
            .append_web_answer(
                "desktop",
                "c1",
                &answer,
                &MessageMeta::assistant_chat(),
                "send-1",
                Some(&establish),
                None,
            )
            .unwrap();
        let summary = s.session_summary("desktop", "c1").unwrap().unwrap();
        assert_eq!(sid, summary.row_id);
        assert_eq!(summary.unread_reply_id, Some(reply));
        assert!(s.mark_reply_read("c1", sid, reply).unwrap());
        s.append_web_internal_with_meta(
            "desktop",
            "c1",
            &Message::plain(Role::Assistant, "（已停止当前任务）"),
            &MessageMeta::assistant_internal(),
            None,
        )
        .unwrap();
        let after_cancel = s.session_summary("desktop", "c1").unwrap().unwrap();
        assert_eq!(after_cancel.unread_reply_id, None);
        let value = s
            .journal()
            .kv_get("web_egress/desktop/c1/deepseek")
            .unwrap()
            .unwrap();
        assert_eq!(value["established"], serde_json::json!(true));
    }

    #[test]
    fn mismatched_establishment_is_ignored() {
        let (_dir, s) = store();
        let _record = claimed_ticket(&s, "send-2");
        seed_binding(&s);
        let establish = EgressEstablish {
            key: "web_egress/desktop/c1/deepseek".to_string(),
            authorization_id: "other",
            payload_digest: "p1",
            generation: 7,
            fingerprint: "fp-1",
        };
        let answer = Message::plain(Role::Assistant, "hi");
        s.append_web_answer(
            "desktop",
            "c1",
            &answer,
            &MessageMeta::assistant_chat(),
            "send-2",
            Some(&establish),
            None,
        )
        .unwrap();
        let value = s
            .journal()
            .kv_get("web_egress/desktop/c1/deepseek")
            .unwrap()
            .unwrap();
        assert_eq!(value["established"], serde_json::json!(false));
    }

    /// 2026-12-09 问题 1：对比会话改名只改 title、不动 updated_ts（改名不是
    /// 活动，不把会话顶到列表最上面）；会话不存在时报「会话不存在」。
    #[test]
    fn rename_chat_updates_title_and_rejects_missing() {
        let (_dir, s) = store();
        let multi = FreeMultiStore::new(s);
        let created = multi.create_chat("mc-1", "多模型对比", 100).unwrap();
        multi.rename_chat("mc-1", "新名字").unwrap();
        let row = multi.get_chat("mc-1").unwrap().unwrap();
        assert_eq!(row.title, "新名字");
        assert_eq!(row.updated_ts, created.updated_ts);
        let err = multi.rename_chat("mc-404", "x").unwrap_err();
        assert!(err.to_string().contains("会话不存在"), "{err}");
    }

    #[test]
    fn session_members_survive_sparse_edits_and_reopen() {
        let (dir, sessions) = store();
        let multi = FreeMultiStore::new(sessions.clone());
        let id = "ms-123-abcdef";
        multi.create_session_group(id, "分组", 4, 1).unwrap();
        let original = multi.session_member_ids(id).unwrap();
        let row = sessions.session_row_id("desktop", &original[2]).unwrap();
        for i in [1, 3] {
            assert!(sessions.delete_session("desktop", &original[i]).unwrap());
        }
        let added = multi.add_session_members(id, 3, 1_798_683_687).unwrap();
        let mut expected = vec![original[0].clone(), original[2].clone()];
        expected.extend(added);
        assert_eq!(
            sessions.session_row_id("desktop", &original[2]).unwrap(),
            row
        );
        assert!(multi.add_session_members(id, 4, 2).is_err());
        assert!(multi.add_session_members(id, 0, 2).is_err());
        drop(multi);
        drop(sessions);
        let sessions = SessionStore::new(crate::Layout::new(dir.path().join("agent")));
        let multi = FreeMultiStore::new(sessions.clone());
        let brief = multi.list_chat_briefs().unwrap().pop().unwrap();
        assert_eq!(brief.participants, 5);
        assert_eq!(brief.member_ids, expected);
        assert_eq!(multi.session_member_ids(id).unwrap(), expected);
        for member in &expected {
            assert!(sessions.delete_session("desktop", member).unwrap());
        }
        assert!(multi.session_member_ids(id).unwrap().is_empty());
        let added = multi.add_session_members(id, 8, 1_798_683_687).unwrap();
        assert_eq!(added.len(), 8);
        assert!(added.iter().all(|m| !expected.contains(m)));
        assert_eq!(multi.session_member_ids(id).unwrap(), added);
    }

    #[test]
    fn deleting_a_session_detaches_shared_copies_only_after_checked_delete() {
        let (_dir, sessions) = store();
        let multi = FreeMultiStore::new(sessions.clone());
        let id = "ms-123-abcdef";
        let copy = "ms-123-abcdef_copy_0123456789abcdef0123456789abcdef";
        for group in [id, copy] {
            multi.create_session_group(group, "分组", 2, 1).unwrap();
        }
        let shared = format!("{id}-1");
        assert!(sessions
            .delete_session_with_checked(
                "desktop",
                &shared,
                crate::session::SessionDeleteSync::Propagate,
                Some(-1),
            )
            .is_err());
        assert!(multi.remove_missing_session_member(copy, &shared).is_err());
        assert_eq!(multi.session_member_ids(copy).unwrap().len(), 2);
        assert!(sessions.delete_session("desktop", &shared).unwrap());
        for group in [id, copy] {
            assert_eq!(
                multi.session_member_ids(group).unwrap(),
                [format!("{id}-2")]
            );
        }
        let added = multi.add_session_members(copy, 1, 10).unwrap();
        assert!(added[0].starts_with(&format!("{id}-")));
        assert!(sessions.session_exists("desktop", &added[0]).unwrap());
        assert_eq!(multi.session_member_ids(id).unwrap().len(), 1);
        assert_eq!(multi.session_member_ids(copy).unwrap().len(), 2);
    }

    #[test]
    fn remote_session_removal_does_not_publish_a_membership_deletion() {
        let (_dir, sessions) = store();
        let multi = FreeMultiStore::new(sessions.clone());
        let id = "ms-123-abcdef";
        multi.create_session_group(id, "分组", 2, 1).unwrap();
        let members = multi.session_member_ids(id).unwrap();
        sessions
            .delete_session_with(
                "desktop",
                &members[0],
                crate::session::SessionDeleteSync::Local,
            )
            .unwrap();
        assert_eq!(multi.session_member_ids(id).unwrap(), members);
        multi
            .remove_missing_session_member(id, &members[0])
            .unwrap();
        assert_eq!(multi.session_member_ids(id).unwrap(), members[1..]);
    }

    #[test]
    fn missing_member_removal_checks_the_group_and_absence() {
        let (_dir, sessions) = store();
        let multi = FreeMultiStore::new(sessions);
        let copy = "ms-123-abcdef_copy_0123456789abcdef0123456789abcdef";
        multi.create_session_group(copy, "副本", 2, 1).unwrap();
        assert!(multi.remove_missing_session_member(copy, "other").is_err());
        let missing = "ms-123-abcdef-1";
        multi.remove_missing_session_member(copy, missing).unwrap();
        assert!(multi.remove_missing_session_member(copy, missing).is_err());
        assert_eq!(multi.session_member_ids(copy).unwrap(), ["ms-123-abcdef-2"]);
        multi.create_chat("mc-1", "对比", 1).unwrap();
        assert!(multi.add_session_members("mc-1", 1, 1).is_err());
        assert!(multi.add_session_members("ms-404", 1, 1).is_err());
    }

    #[test]
    fn summary_deletion_is_atomic_and_only_removes_confirmed_group_rows() {
        let (dir, sessions) = store();
        let multi = FreeMultiStore::new(sessions);
        for chat in ["ms-1", "ms-2"] {
            multi.create_session_group(chat, chat, 2, 1).unwrap();
        }
        let summary = |chat: &str, id: &str| MultiSummary {
            id: id.into(),
            chat_id: chat.into(),
            round_id: None,
            summarizer: "test".into(),
            template: "standard".into(),
            content: format!("## {id}"),
            ts: 10,
        };
        let first = summary("ms-1", "a");
        let second = summary("ms-1", "b");
        let other = summary("ms-2", "c");
        for item in [&first, &second, &other] {
            multi.append_summary(item).unwrap();
        }
        drop(multi);
        let multi = FreeMultiStore::new(SessionStore::new(crate::Layout::new(
            dir.path().join("agent"),
        )));
        assert_eq!(
            multi.summaries("ms-1").unwrap(),
            [first.clone(), second.clone()]
        );
        assert!(multi.delete_summaries("ms-1", &[]).is_err());
        for stale in ["missing", "a", "c"] {
            assert!(multi
                .delete_summaries("ms-1", &["a".into(), stale.into()])
                .is_err());
        }
        assert_eq!(multi.summaries("ms-1").unwrap(), [first, second]);
        let later = summary("ms-1", "d");
        multi.append_summary(&later).unwrap();
        multi
            .delete_summaries("ms-1", &["a".into(), "b".into()])
            .unwrap();
        assert_eq!(multi.summaries("ms-1").unwrap(), [later]);
        multi.delete_summaries("ms-1", &["d".into()]).unwrap();
        assert!(multi.summaries("ms-1").unwrap().is_empty());
        assert_eq!(multi.participants("ms-1").unwrap().len(), 2);
        assert_eq!(multi.summaries("ms-2").unwrap(), [other]);
    }
}
