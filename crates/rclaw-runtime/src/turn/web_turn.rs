//! 免费网页模型的普通问答轮（设计稿 §14.3 / §15.1 / §15.3 / §19.1 / §23–§24）。
//!
//! 在 ReAct 组装与历史压缩**之前**分流：
//! - 只取 `message_meta` 标记为 `User/Assistant + NormalChat` 的本机消息；
//! - 不发 system/tools/skill/动态注入，不跑 review/压缩/工作流；
//! - 当前附件按不可变副本读取并核对 sha256，再交给适配器上传；
//! - 发送票据 `pending → claimed → answered/rejected` 与答复同事务语义；
//! - Z.ai 需要验证码时挂起原发送，等待验证窗口的首个终态。

use std::sync::Arc;

use rclaw_core::{BusMessage, ContentBlock, Message, Role};
use rclaw_llm::web::projection::{WebChatInput, WebMedia};
use rclaw_llm::web::WebErrorKind;
use rclaw_llm::LlmError;
use rclaw_store::web_store::{MessageMeta, PendingTurnState};

use crate::web_models::CaptchaResolution;

use super::TurnManager;

/// C2：带票 Web 轮的收尾责任（RAII）。
///
/// 进入轮次即建立（设计 v20 §4.1）：领取前只收口 **pending**（不改写别人已领取的
/// claimed 票）；领取成功后接管该票，任何 early return（含取消/错误分支）都会在
/// Drop 时收口为 `rejected`，不依赖逐个分支补 `finish`。只有答复成功落库才
/// `armed = false`。
struct PendingTurnScope<'a> {
    session: &'a rclaw_store::SessionStore,
    send_id: String,
    channel: String,
    chat_id: String,
    /// 是否已成功领取：领取前 Drop 只拒绝本会话 pending，领取后 Drop 只收口 claimed。
    owned: bool,
    armed: bool,
}

impl Drop for PendingTurnScope<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // 会话绑定收紧到 channel/chat_id：消息可能携带另一会话的 send_id
        // （领取会因绑定不符失败），作用域不得凭 id 改别人的票。
        if self.owned {
            let _ =
                self.session
                    .reject_claimed_turn_in(&self.send_id, &self.channel, &self.chat_id);
        } else {
            let _ = self.session.reject_pending_turn_if_pending_in(
                &self.send_id,
                &self.channel,
                &self.chat_id,
            );
        }
    }
}

impl TurnManager {
    /// Web 普通问答主路径。返回未被安全点处理的插队消息（交给上层重新路由）。
    pub(super) async fn run_web_turn(
        self: Arc<Self>,
        msg: BusMessage,
        model: rclaw_llm::web::WebModel,
        effort: Option<String>,
        search: bool,
        cancel: tokio_util::sync::CancellationToken,
        mut event_rx: tokio::sync::mpsc::Receiver<super::Interjection>,
    ) -> Vec<BusMessage> {
        // C2：进入 Web 轮就建立带票收尾责任（设计 v20 §4.1）。判据来自本轮消息的
        // `web_send_id`；此后任何 early return（路由/凭据/领取失败）都会由 Drop 收口。
        let mut pending_scope = msg.web_send_id().map(|send_id| PendingTurnScope {
            session: &self.session,
            send_id: send_id.to_string(),
            channel: msg.channel.clone(),
            chat_id: msg.chat_id.clone(),
            owned: false,
            armed: true,
        });
        let Some(slash) = self.slash.clone() else {
            return super::drain_leftovers(&mut event_rx);
        };
        if !crate::slash::SlashRegistry::web_scope_allowed(&msg.channel, &msg.chat_id) {
            self.reply_web_error(&msg, "当前会话不允许使用免费网页模型（仅限普通用户会话）")
                .await;
            return super::drain_leftovers(&mut event_rx);
        }
        let Some(web) = slash.web_models() else {
            self.reply_web_error(&msg, "免费网页模型未启用").await;
            return super::drain_leftovers(&mut event_rx);
        };

        let selection_revision = slash.session_revision_of(&msg.channel, &msg.chat_id);
        // 普通会话游客/账号分流（r1-P0-2/3/7）：desktop 通道的清言按聊天身份
        // 取快照（游客=空凭据，可签票可发送）；其余厂商/通道保持原账号语义。
        let chat_scope = crate::web_models::chat_scope(model.vendor(), &msg.channel);
        // 轮次开始处一次读「凭据 + 代际」：auto 签票用它冻结见证，路由复核用它比对。
        let live_send_fingerprint = |web: &crate::web_models::WebModels| {
            if chat_scope {
                web.chat_send_fingerprint(model.vendor())
            } else {
                web.account_fingerprint(model.vendor())
            }
            .unwrap_or_default()
        };
        let Some((snapshot_credential, credential_generation)) = (if chat_scope {
            web.chat_credential_snapshot(model.vendor())
        } else {
            web.credential_snapshot(model.vendor())
        }) else {
            self.reply_web_error(
                &msg,
                &format!("{} 尚未登录，请先完成登录", model.vendor().label()),
            )
            .await;
            return super::drain_leftovers(&mut event_rx);
        };

        // 发送票据：桌面 send_message 已把「用户消息 + 来源元数据 + 票据」同事务落库；
        // 这里按 send_id 原子领取并复核冻结的路由。没有票据（CLI/群聊直发）时，
        // 在本轮开始处原子创建并立即领取，绝不在未冻结路由的情况下外发。
        let ticket = match msg.web_send_id() {
            Some(send_id) => {
                // C2（§8.16）：启动重投票在**领取前**复核宿主是否仍就绪（Activity
                // 代次/入口关闭/配置异常）。未领取只收口本会话仍 pending 的票。
                if msg.replayed() && !crate::replay_entry_open(msg.entry_generation()) {
                    let _ = self.session.reject_pending_turn_if_pending_in(
                        send_id,
                        &msg.channel,
                        &msg.chat_id,
                    );
                    self.reply_web_error(
                        &msg,
                        "免费网页模型入口尚未就绪，消息未发送；请重新打开应用后再试",
                    )
                    .await;
                    return super::drain_leftovers(&mut event_rx);
                }
                // 领取前先核对票据冻结的跨进程身份：代际/revision 在重启后会重置，
                // 只有账号指纹能证明「仍是同一账号」（R14-02）。附件摘要与消息行
                // 的重算值不一致同样拒绝。
                let stored = self
                    .session
                    .pending_turn_identity(send_id, &msg.channel, &msg.chat_id)
                    .ok()
                    .flatten();
                if let Some((fingerprint, attachments)) = stored {
                    let live_fingerprint = live_send_fingerprint(web.as_ref());
                    let live_attachments =
                        crate::web_models::attachments_digest(msg.attachment_refs());
                    // 旧票（缺指纹/摘要）一律拒绝：`None` 与「明确的零附件」必须分开
                    // （R15-03）；只有两者都记录过的票才能证明身份未变。
                    let identity_ok = fingerprint
                        .as_deref()
                        .map(|value| !value.is_empty() && value == live_fingerprint)
                        .unwrap_or(false);
                    let attachments_ok = attachments
                        .as_deref()
                        .map(|value| value == live_attachments)
                        .unwrap_or(false);
                    if !identity_ok || !attachments_ok {
                        // 尚未领取：只收口本会话仍 pending 的票（R2 P1-04）。
                        let _ = self.session.reject_pending_turn_if_pending_in(
                            send_id,
                            &msg.channel,
                            &msg.chat_id,
                        );
                        self.reply_web_error(
                            &msg,
                            "提交时的账号或附件已变化，消息未发送；请重新发送",
                        )
                        .await;
                        return super::drain_leftovers(&mut event_rx);
                    }
                }
                let claimed = self.session.claim_pending_turn_by_id(
                    send_id,
                    &msg.channel,
                    &msg.chat_id,
                    now_secs(),
                    15 * 60,
                );
                match claimed {
                    Ok(Some(ticket)) => {
                        // 领取时刻再按票面冻结值复核一次（预检与领取之间可能换号）。
                        let live_fingerprint = live_send_fingerprint(web.as_ref());
                        let live_attachments =
                            crate::web_models::attachments_digest(msg.attachment_refs());
                        let claimed_ok = ticket
                            .account_fingerprint
                            .as_deref()
                            .map(|value| !value.is_empty() && value == live_fingerprint)
                            .unwrap_or(false)
                            && ticket
                                .attachments_digest
                                .as_deref()
                                .map(|value| value == live_attachments)
                                .unwrap_or(false);
                        if !claimed_ok {
                            // 这张票已由本作用域领取：只收口本会话的 claimed
                            //（R3 P1-04），之后再交给 Scope Drop 兜底。
                            let _ = self.session.reject_claimed_turn_in(
                                send_id,
                                &msg.channel,
                                &msg.chat_id,
                            );
                            self.reply_web_error(
                                &msg,
                                "提交时的账号或附件已变化，消息未发送；请重新发送",
                            )
                            .await;
                            return super::drain_leftovers(&mut event_rx);
                        }
                        ticket
                    }
                    Ok(None) => {
                        self.reply_web_error(
                            &msg,
                            "发送票据已失效（可能已发送或已拒绝），请重新发送",
                        )
                        .await;
                        return super::drain_leftovers(&mut event_rx);
                    }
                    Err(error) => {
                        self.reply_web_error(&msg, &format!("领取发送票据失败: {error}"))
                            .await;
                        return super::drain_leftovers(&mut event_rx);
                    }
                }
            }
            None => {
                let send_id = format!("auto-{}-{}-{}", msg.channel, msg.chat_id, now_secs());
                // C2（R2 P1-04）：CLI/群聊直发在本轮自建票据——创建即建立同一
                let persisted = Message::plain(Role::User, msg.display_content().to_string());
                let account_fingerprint = if chat_scope {
                    live_send_fingerprint(web.as_ref())
                } else {
                    rclaw_llm::web::catalog::account_fingerprint(
                        model.vendor(),
                        &snapshot_credential,
                    )
                };
                // 提交代次（P0-1）：准入后即时读取（CLI/群聊自动发送无票面可
                // 冻结；删除插窗由准入闸与删除登记拦截，这里记录写入时点的代次）。
                let commit_epoch = self
                    .session
                    .web_commit_epoch(&msg.channel, &msg.chat_id)
                    .unwrap_or(0);
                let created = self.session.create_web_send(
                    &msg.channel,
                    &msg.chat_id,
                    &persisted,
                    &MessageMeta::user_chat(),
                    &send_id,
                    &model.canonical,
                    selection_revision,
                    credential_generation,
                    None,
                    false,
                    &account_fingerprint,
                    // 这个入口没有附件（正文由总线写入）。
                    "",
                    // 跨重启见证（A02）。
                    &crate::web_models::content_digest(&persisted),
                    &crate::web_models::credential_publish_id(model.vendor(), &snapshot_credential),
                    // 选择身份（v11，R18-06）：canonical 已在 model_id 列，这里补
                    // effort/search——重投时据此辨识同模型换档位/搜索的漂移。
                    &serde_json::json!({
                        "effort": effort,
                        "search": search,
                    })
                    .to_string(),
                    commit_epoch,
                    now_secs(),
                );
                if let Err(error) = created {
                    self.reply_web_error(&msg, &format!("保存消息失败: {error}"))
                        .await;
                    return super::drain_leftovers(&mut event_rx);
                }
                // C2（R3 P1-04）：票据**创建成功**后才建立 RAII 收尾责任——ID 只精确
                // 到秒，创建冲突时不能在 Drop 里拒绝同会话已存在的 pending。
                pending_scope = Some(PendingTurnScope {
                    session: &self.session,
                    send_id: send_id.clone(),
                    channel: msg.channel.clone(),
                    chat_id: msg.chat_id.clone(),
                    owned: false,
                    armed: true,
                });
                match self.session.claim_pending_turn_by_id(
                    &send_id,
                    &msg.channel,
                    &msg.chat_id,
                    now_secs(),
                    15 * 60,
                ) {
                    Ok(Some(ticket)) => ticket,
                    Ok(None) => {
                        self.reply_web_error(&msg, "发送票据创建后不可领取，请重试")
                            .await;
                        return super::drain_leftovers(&mut event_rx);
                    }
                    Err(error) => {
                        self.reply_web_error(&msg, &format!("领取发送票据失败: {error}"))
                            .await;
                        return super::drain_leftovers(&mut event_rx);
                    }
                }
            }
        };

        // C2：领取成功即接管该票——之后任何 early return 都由 Scope 的 Drop
        // 收口为 Rejected；答复成功落库才 disarm。（未领取前 Scope 只拒绝 pending，
        // 不会改写别人已 claimed 的票。）
        if let Some(scope) = pending_scope.as_mut() {
            scope.owned = true;
        }

        // 冻结路由复核：模型/会话行必须一致。进程本地的选择版本与凭据代际数字
        // **只在同一次运行里**有意义——启动重投的消息带着旧进程的数字，重启后必然
        // 不等，改核持久化见证（账号指纹在领取前已核、正文/凭据摘要见下）（A02）。
        // 重投（R18-06）：用 v11 选择身份 JSON 比对档位/搜索——同 canonical 换
        // 档位/搜索的漂移在数字 revision 之外也能被辨识。
        let replayed_selection_ok = if msg.replayed() {
            let current = serde_json::json!({
                "effort": effort,
                "search": search,
            })
            .to_string();
            ticket
                .selection_json
                .as_deref()
                .map(|frozen| frozen == current)
                .unwrap_or(false)
        } else {
            true
        };
        if !replayed_selection_ok
            || ticket.model_id != model.canonical
            || ticket.record_id <= 0
            || (!msg.replayed()
                && (ticket.selection_revision != selection_revision
                    || ticket.credential_generation != credential_generation))
        {
            let _ = self
                .session
                .finish_pending_turn(&ticket.send_id, PendingTurnState::Rejected);
            self.reply_web_error(
                &msg,
                "发送前模型或登录态已变化，已取消本次发送；请确认后重新发送",
            )
            .await;
            return super::drain_leftovers(&mut event_rx);
        }

        // 绑定的用户消息必须仍然存在、属于本会话且来源获准。
        let bound = match self
            .session
            .message_by_id(&msg.channel, &msg.chat_id, ticket.record_id)
        {
            Ok(Some(message)) => message,
            Ok(None) => {
                let _ = self
                    .session
                    .finish_pending_turn(&ticket.send_id, PendingTurnState::Rejected);
                self.reply_web_error(&msg, "本次发送的用户消息已被删除，请重新发送")
                    .await;
                return super::drain_leftovers(&mut event_rx);
            }
            Err(error) => {
                let _ = self
                    .session
                    .finish_pending_turn(&ticket.send_id, PendingTurnState::Rejected);
                self.reply_web_error(&msg, &format!("读取发送消息失败: {error}"))
                    .await;
                return super::drain_leftovers(&mut event_rx);
            }
        };
        if bound.role != Role::User {
            let _ = self
                .session
                .finish_pending_turn(&ticket.send_id, PendingTurnState::Rejected);
            self.reply_web_error(&msg, "发送票据未绑定到用户消息，已取消")
                .await;
            return super::drain_leftovers(&mut event_rx);
        }

        // 来源元数据（R18-06）：绑定行必须是本机写入的 NormalChat 用户行；
        // 无 meta（同步/导入/后台轮写入）的行不得作为 Web 外发的正文来源。
        match self.session.message_meta(ticket.record_id) {
            Ok(Some(meta))
                if meta.source == rclaw_store::web_store::MessageSourceKind::User
                    && matches!(meta.turn_kind, rclaw_store::web_store::TurnKind::NormalChat) => {}
            _ => {
                let _ = self
                    .session
                    .finish_pending_turn(&ticket.send_id, PendingTurnState::Rejected);
                self.reply_web_error(&msg, "发送内容来源不可信，消息未发送；请重新发送")
                    .await;
                return super::drain_leftovers(&mut event_rx);
            }
        }
        // 实际用于投影的是这条数据库行：冻结的附件摘要必须与**它**逐项相等
        // （此前只比了总线消息，行内容被改写时仍会放行，R16 P0）。
        let bound_digest = crate::web_models::attachments_digest(&bound.content);
        if ticket.attachments_digest.as_deref() != Some(bound_digest.as_str()) {
            let _ = self
                .session
                .finish_pending_turn(&ticket.send_id, PendingTurnState::Rejected);
            self.reply_web_error(&msg, "发送内容与提交时不一致，消息未发送；请重新发送")
                .await;
            return super::drain_leftovers(&mut event_rx);
        }
        // 正文与来源的完整见证（v10，A02）：行内容（含正文文本）与签发时一致；
        // 凭据发布身份与当前凭据一致（轮换/换号即拒绝）。旧票（None）一律拒绝。
        let bound_content_digest = crate::web_models::content_digest(&bound);
        if ticket.content_digest.as_deref() != Some(bound_content_digest.as_str()) {
            let _ = self
                .session
                .finish_pending_turn(&ticket.send_id, PendingTurnState::Rejected);
            self.reply_web_error(&msg, "发送内容与提交时不一致，消息未发送；请重新发送")
                .await;
            return super::drain_leftovers(&mut event_rx);
        }
        let live_publish_id =
            crate::web_models::credential_publish_id(model.vendor(), &snapshot_credential);
        if ticket.credential_publish_id.as_deref() != Some(live_publish_id.as_str()) {
            let _ = self
                .session
                .finish_pending_turn(&ticket.send_id, PendingTurnState::Rejected);
            self.reply_web_error(&msg, "登录凭据已轮换，消息未发送；请重新发送")
                .await;
            return super::drain_leftovers(&mut event_rx);
        }

        // 历史：只含本机写入、来源获准、且票据已 answered 的正文（排除被拒绝/在途发送）。
        let history = match self.session.web_history(&msg.channel, &msg.chat_id) {
            Ok(history) => history,
            Err(error) => {
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(&msg, &format!("加载会话历史失败: {error}"))
                    .await;
                return super::drain_leftovers(&mut event_rx);
            }
        };
        let prefix_len = history
            .iter()
            .position(|message| message.id == bound.id)
            .unwrap_or(history.len());
        let history_prefix = &history[..prefix_len];
        // R3 P1-05：`/goal Set` 的持久行原文只用于分类/绑定；Web 轮问题改用确定性
        // 展开（与预览/确认投影同一份字节），历史与 UI 仍保留原文。
        let mut current = bound;
        {
            let bound_text: String = current
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if super::classify_command(&bound_text) == super::CommandClass::StartsTurn {
                // 用**持久原文**经同一纯函数生成展开文（R4 P1-01）：不信总线上的
                // 展开副本，预览/确认/派发三处因此逐字节一致。
                if let Some(expanded) = super::goal_expansion_of_text(&bound_text) {
                    if expanded != bound_text {
                        current
                            .content
                            .retain(|block| !matches!(block, ContentBlock::Text { .. }));
                        current
                            .content
                            .insert(0, ContentBlock::Text { text: expanded });
                    }
                }
            }
        }

        // 当前附件：不可变副本 + sha256 核对。
        let media = match read_media(&self.layout.base, &current, model.vendor(), &ticket.send_id) {
            Ok(media) => media,
            Err(error) => {
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(&msg, &error.to_string()).await;
                return super::drain_leftovers(&mut event_rx);
            }
        };

        // 唯一的最终投影：预览/确认/请求共用这一份（A04/A06）。
        let max_input = model
            .context_length
            .saturating_sub(model.max_tokens as usize)
            .saturating_sub(512);
        let projection = match rclaw_llm::web::projection::project(WebChatInput {
            reference: &[],
            history: history_prefix,
            current: &current,
            max_prompt_chars: rclaw_llm::web::projection::vendor_prompt_char_cap(model.vendor()),
            media: &media,
            max_input_tokens: max_input,
        }) {
            Ok(prompt) => prompt,
            Err(error) => {
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(&msg, &error.to_string()).await;
                return super::drain_leftovers(&mut event_rx);
            }
        };
        // 「实发历史」= 投影后仍然保留的历史；全被裁掉时不需要历史授权（§15.3）。
        let outbound_chars: usize = projection
            .history
            .iter()
            .map(|turn| turn.content.chars().count())
            .sum();
        let _ = history_prefix;
        let _ = outbound_chars;
        let mut used_authorization: Option<rclaw_llm::web::EgressAuthorization> = None;
        // 本轮所用授权是否已经「建立」（首轮确认后置位）。已建立轮次不再受首轮
        // 投影摘要约束，否则每条新问题都会被拒（R15 A04）。
        let mut turn_authorization_established = false;
        if outbound_chars > 0 {
            let vendor = model.vendor();
            let current_text: String = current
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let media_sha: Vec<String> = media
                .iter()
                .map(|item| item.attachment_id.clone())
                .collect();
            // 指纹/代际/发布身份全部来自**轮首同一份凭据快照**（R20-02）：
            // 独立读可能跨代，导致「指纹来自旧代、代际来自新代」的拼接。
            // 指纹按发送身份语义（方案 B）：清言游客快照是空凭据占位，
            // `account_fingerprint` 为空串，必须与票面/租约/外发预览同用
            // `glm-guest:<id>`；其余厂商与账号身份仍是账号指纹。
            let fingerprint = crate::web_models::WebModels::send_identity_fingerprint(
                vendor,
                &snapshot_credential,
            );
            let generation = credential_generation;
            let mut binding_snapshot = slash.web_egress_binding(&msg.channel, &msg.chat_id, vendor);
            // R19-03：凭据代际是**进程本地**计数，重启后从启动值重新登记，而历史授权里
            // 冻结的是上一个进程的数字。这里在凭据闸门内条件接管：授权 ID、账号指纹与
            // 持久凭据发布身份三者都一致才把绑定改写为当前代际；换号/轮换/授权替换都
            // 拒绝（保持「未确认」，让用户重新确认）。
            if let Some(binding) = binding_snapshot.clone() {
                // R3/R4：与桌面 preview/status 共用同一资格判定——同一持久账号、
                // 完整授权 ID、已建立；再按绑定原代际核对历史前缀。不满足就保持
                // 「未确认」让用户重新确认。
                if let Some((authorization_id, bound_generation)) =
                    rclaw_llm::web::web_egress_takeover_candidate(
                        &binding,
                        &fingerprint,
                        &live_publish_id,
                    )
                {
                    if bound_generation != generation
                        && rclaw_llm::web::web_egress_prefix_ok(
                            &binding,
                            &fingerprint,
                            bound_generation,
                            history_prefix,
                        )
                    {
                        let taken = web
                            .commit_with(model.vendor(), credential_generation, || {
                                slash.takeover_egress_generation(
                                    &msg.channel,
                                    &msg.chat_id,
                                    model.vendor(),
                                    &authorization_id,
                                    bound_generation,
                                    generation,
                                    &fingerprint,
                                    &live_publish_id,
                                )
                            })
                            .unwrap_or(false);
                        if taken {
                            binding_snapshot =
                                slash.web_egress_binding(&msg.channel, &msg.chat_id, vendor);
                            // 复读必须仍是同一份授权（R3 P1-07）。
                            let reread_ok = binding_snapshot
                                .as_ref()
                                .map(|binding| {
                                    binding
                                        .get("authorization_id")
                                        .and_then(|value| value.as_str())
                                        == Some(authorization_id.as_str())
                                        && binding
                                            .get("generation")
                                            .and_then(|value| value.as_u64())
                                            == Some(generation)
                                })
                                .unwrap_or(false);
                            if !reread_ok {
                                binding_snapshot = None;
                            }
                        }
                    }
                }
            }
            turn_authorization_established = binding_snapshot
                .as_ref()
                .and_then(|binding| binding.get("established"))
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let confirmed = binding_snapshot
                .as_ref()
                .map(|binding| {
                    // 首轮：确认时冻结的投影摘要必须与本次实际投影逐字一致（A04）。
                    // 已建立后的后续轮：内容本来就变了，只认「已批准的历史前缀 + 账号/代际」，
                    // 否则每轮新问题都会撞摘要而永远发不出去。
                    let established = binding
                        .get("established")
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    // B06：未建立的首发绑定带签票 send_id；「内容相同的另一张票」
                    // 不得借用未建立授权。已建立后不再限制（后续轮是新票）。
                    let send_id_ok = established
                        || binding
                            .get("send_id")
                            .and_then(|value| value.as_str())
                            .map(|bound| !bound.is_empty() && bound == ticket.send_id)
                            .unwrap_or(false);
                    let projection_ok = if established {
                        true
                    } else {
                        binding
                            .get("projection_digest")
                            .and_then(|value| value.as_str())
                            .map(|digest| {
                                digest.is_empty()
                                    || digest == rclaw_llm::web::web_projection_digest(&projection)
                            })
                            .unwrap_or(false)
                    };
                    // 持久绑定始终核**凭据发布身份**（R20-02）：数字代际相等
                    // 也不足以证明「同一份持久凭据」（同账号重登会重用启动代）。
                    let publish_ok = binding
                        .get("credential_publish_id")
                        .and_then(|value| value.as_str())
                        == Some(live_publish_id.as_str())
                        && !live_publish_id.is_empty();
                    publish_ok
                        && send_id_ok
                        && projection_ok
                        && rclaw_llm::web::web_egress_allows_send(
                            binding,
                            &fingerprint,
                            generation,
                            history_prefix,
                            &current_text,
                            &media_sha,
                        )
                })
                .unwrap_or(false);
            if !confirmed {
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(
                    &msg,
                    &format!(
                        "首次向 {} 发送本会话历史需要确认（约 {} 字）；请确认后重新发送",
                        vendor.label(),
                        outbound_chars
                    ),
                )
                .await;
                return super::drain_leftovers(&mut event_rx);
            }
            // 授权身份必须存在：成功回执按授权 ID 条件置位，缺身份无法安全建立。
            used_authorization = binding_snapshot.as_ref().and_then(|binding| {
                let id = binding
                    .get("authorization_id")
                    .and_then(|value| value.as_str())?;
                let payload = binding
                    .get("payload_digest")
                    .and_then(|value| value.as_str())?;
                let binding_generation =
                    binding.get("generation").and_then(|value| value.as_u64())?;
                let projection = binding
                    .get("projection_digest")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string();
                Some(rclaw_llm::web::EgressAuthorization {
                    id: id.to_string(),
                    generation: binding_generation,
                    fingerprint: fingerprint.clone(),
                    payload_digest: payload.to_string(),
                    projection_digest: projection,
                })
            });
            if used_authorization.is_none() {
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(&msg, "外发确认缺少授权身份，请重新确认")
                    .await;
                return super::drain_leftovers(&mut event_rx);
            }
        }

        // C2（§8.16）：领取后、首次 provider 动作（含凭据续期）前再复核一次当前
        // 宿主代次——等待总线容量/领取期间 Activity 可能已销毁或入口已关闭。
        if msg.replayed() && !crate::replay_entry_open(msg.entry_generation()) {
            self.reject_ticket(Some(&ticket)).await;
            self.reply_web_error(
                &msg,
                "免费网页模型入口已关闭，消息未发送；请重新打开应用后再试",
            )
            .await;
            return super::drain_leftovers(&mut event_rx);
        }

        // 实际派发代际：票据冻结代际；到期续期只接管同账号的同代际授予。
        // 重投（replayed）例外（R18-06/A02）：跨重启见证（发布身份/指纹/正文摘要）
        // 已证明「同一账号、同一凭据」，但代际数字在本进程从启动值重新登记，
        // 旧票数字必然对不上——以**本进程当前代际**派发。
        let mut dispatch_generation = if msg.replayed() {
            credential_generation
        } else {
            ticket.credential_generation
        };
        if let Err(error) = web.ensure_ready(model.vendor()) {
            let expired = web
                .credential(model.vendor())
                .map(|credential| credential.expired(now_secs()))
                .unwrap_or(false);
            if !expired {
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(&msg, &error.to_string()).await;
                return super::drain_leftovers(&mut event_rx);
            }
            // 无 refresh 接口的厂商（MiniMax/MiMo/DeepSeek/元宝）：已知到期就
            // 直接报告「登录已过期」，不进续期——2026-12-05 真机事故与发送后
            // 分支同源（refresh 无实现会覆盖原始语义）。
            if !model.vendor().refreshable() {
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(&msg, &error.to_string()).await;
                return super::drain_leftovers(&mut event_rx);
            }
            // 重投：旧票代际在本进程无意义（启动代重新登记），续期按**当前
            // 快照**的身份走；同账号续期成功后按新代派发（R18-06/A02）。
            let (fingerprint_at_ticket, refresh_generation) = if msg.replayed() {
                (
                    rclaw_llm::web::catalog::account_fingerprint(
                        model.vendor(),
                        &snapshot_credential,
                    ),
                    credential_generation,
                )
            } else {
                match web.credential_at_generation(model.vendor(), ticket.credential_generation) {
                    Some(credential) => (
                        rclaw_llm::web::catalog::account_fingerprint(model.vendor(), &credential),
                        ticket.credential_generation,
                    ),
                    None => {
                        self.reject_ticket(Some(&ticket)).await;
                        self.reply_web_error(&msg, "登录态已变化，本次发送已取消；请重新发送")
                            .await;
                        return super::drain_leftovers(&mut event_rx);
                    }
                }
            };
            match web
                .refresh_for(
                    model.vendor(),
                    refresh_generation,
                    &fingerprint_at_ticket,
                    Some(&cancel),
                )
                .await
            {
                Ok(generation) => {
                    dispatch_generation = generation;
                    // 续期刚发布的凭据（同代）：发布身份随代际一起推进（R20-02）。
                    let refreshed_publish = web
                        .credential_snapshot(model.vendor())
                        .filter(|(_, snapshot_generation)| *snapshot_generation == generation)
                        .map(|(credential, _)| {
                            crate::web_models::credential_publish_id(model.vendor(), &credential)
                        });
                    if let Some(authorization) = used_authorization.as_mut() {
                        // 授权推进必须在**刚发布的新代**闸门内：`refresh_for` 成功时
                        // 已经换到新代，拿旧代进闸门必然被拒（R17 P0）。
                        let advanced = web
                            .commit_with(model.vendor(), generation, || {
                                slash.advance_egress_generation(
                                    &msg.channel,
                                    &msg.chat_id,
                                    model.vendor(),
                                    &authorization.id,
                                    authorization.generation,
                                    generation,
                                    refreshed_publish.as_deref(),
                                )
                            })
                            .unwrap_or(false);
                        if !advanced {
                            self.reject_ticket(Some(&ticket)).await;
                            self.reply_web_error(&msg, "外发授权已变化，请重新确认后发送")
                                .await;
                            return super::drain_leftovers(&mut event_rx);
                        }
                        authorization.generation = generation;
                    }
                }
                Err(error) => {
                    self.reject_ticket(Some(&ticket)).await;
                    self.reply_web_error(&msg, &error.to_string()).await;
                    return super::drain_leftovers(&mut event_rx);
                }
            }
        }
        // C2（§8.16）：凭据续期等 await 已经结束，首次 provider 派发前用**同一代**
        // 再做最后一次复核（R16 P1-02）。
        if msg.replayed() && !crate::replay_entry_open(msg.entry_generation()) {
            self.reject_ticket(Some(&ticket)).await;
            self.reply_web_error(
                &msg,
                "免费网页模型入口已关闭，消息未发送；请重新打开应用后再试",
            )
            .await;
            return super::drain_leftovers(&mut event_rx);
        }
        let provider = match if chat_scope {
            web.chat_provider_at_generation(
                &model,
                dispatch_generation,
                effort.clone(),
                search,
                None,
            )
        } else {
            web.provider_at_generation(&model, dispatch_generation, effort.clone(), search, None)
        } {
            Ok(provider) => provider,
            Err(error) => {
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(&msg, &error.to_string()).await;
                return super::drain_leftovers(&mut event_rx);
            }
        };
        let (provider, lease) = provider;
        // 票据冻结/续期接管的就是实际发送代际（空历史同样适用）。
        if lease.generation() != dispatch_generation {
            drop(lease);
            self.reject_ticket(Some(&ticket)).await;
            self.reply_web_error(&msg, "登录态已变化，本次发送已取消；请重新发送")
                .await;
            return super::drain_leftovers(&mut event_rx);
        }
        // 确认绑定的授权与代际就是实际发送的授权与代际。
        if let Some(authorization) = used_authorization.as_ref() {
            if authorization.generation != lease.generation()
                || authorization.fingerprint != lease.fingerprint()
            {
                drop(lease);
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(&msg, "登录态已变化，本次确认已失效；请重新发送并确认")
                    .await;
                return super::drain_leftovers(&mut event_rx);
            }
        }
        let mut commit_lease = lease;
        // 在**实际租约**上复核冻结账号：票据签出后换号/重登时，即使数字代际
        // 巧合相等也不得继续（R16 P0）。
        if ticket.account_fingerprint.as_deref() != Some(commit_lease.fingerprint()) {
            self.reject_ticket(Some(&ticket)).await;
            self.reply_web_error(&msg, "登录账号已变化，消息未发送；请重新发送")
                .await;
            return super::drain_leftovers(&mut event_rx);
        }

        let stream_reasoning = self
            .channels
            .caps(&msg.channel)
            .is_some_and(|caps| caps.reasoning_stream);
        // 首轮：确认时冻结的投影摘要必须与实际请求逐字一致。
        // 已建立的后续轮：内容本来就不同，这里**必须**给 None，否则 call_web 的
        // 摘要比较会把每一条新问题都拒掉（R15 A04）。
        let expected_projection = if turn_authorization_established {
            None
        } else {
            used_authorization
                .as_ref()
                .map(|authorization| authorization.projection_digest.clone())
                .filter(|digest| !digest.is_empty())
        };
        let lease_token = commit_lease.cancellation();
        // 增量是否真的到达总线（try_send 成功计数）：轮末据此决定要不要发「清空」
        // 快照——只有直播思考块确实建过，收口才有意义（见下方 Ok 分支）。
        let reasoning_streamed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // 推理增量回调按**当前租约**构造：401 续期后必须换成新租约的令牌，
        // 否则新代际的增量会被已撤销的旧令牌全部丢弃（A04/A06）。
        let make_on_reasoning =
            |gate: &tokio_util::sync::CancellationToken| -> rclaw_llm::OnReasoning {
                let outbound_tx = self.outbound_tx.clone();
                let msg = msg.clone();
                let lease_gate = gate.clone();
                let streamed = reasoning_streamed.clone();
                Arc::new(move |delta: &str| {
                    // 代际撤销后不再外发任何增量（清除/换号后的迟到回调）。
                    if !stream_reasoning || delta.is_empty() || lease_gate.is_cancelled() {
                        return;
                    }
                    if outbound_tx
                        .try_send(
                            BusMessage::new(
                                msg.channel.clone(),
                                msg.chat_id.clone(),
                                format!("💭\n{delta}"),
                            )
                            .with_intermediate(),
                        )
                        .is_ok()
                    {
                        streamed.store(true, std::sync::atomic::Ordering::Release);
                    }
                })
            };
        let on_reasoning = make_on_reasoning(&lease_token);
        let on_text: rclaw_llm::OnText = Arc::new(|_| {});

        let mut outcome = self
            .call_web(
                &msg,
                provider.as_ref(),
                &projection,
                expected_projection.as_deref(),
                on_text.clone(),
                on_reasoning.clone(),
                &cancel,
                &lease_token,
            )
            .await;

        // 登录过期：HTTP 明确 401 时按原代际/原账号续期一次后重试；仍失败引导重登。
        // 续期只接管同一稳定身份：换号或授权被替换都拒绝原发送。
        // 没有 refresh 接口的厂商（MiniMax/MiMo/DeepSeek/元宝）不做续期尝试：
        // 2026-12-05 真机事故——请求形状被拒（401）也被推进 refresh，被「没有
        // 刷新接口」覆盖原始错误并把凭据清掉，把一个协议问题变成「重登死循环」。
        // 这里直接保留适配器的原始错误（含 401 语义），由终态路径统一清理。
        if matches!(
            outcome.as_ref().err(),
            Some(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                ..
            })
        ) && model.vendor().refreshable()
            && commit_lease.check()
            // 游客发送身份（glm-guest: 前缀）没有 refresh：401 直接按原错误
            // 返回（glm.rs 已在发送侧重铸一次；二次失效罕见），不进账号续期
            //（r1-P0-3）。
            && !commit_lease.fingerprint().starts_with("glm-guest:")
            // r2-P1-b / r3-P1-b：清言 access-only 手机凭据（无 refresh）不进
            // 续期——refresh_for 会拿「本地缺 refresh_token」配置错误覆盖原始
            // AuthExpired，终态既不清凭据也不发草稿恢复通知。判据只对清言
            // 成立：其余可续期厂商（Z.ai）用现有 token 续期、无 refresh 字段，
            // 加同条件会把它们的续期机会截断（r3 实证回归）。快照按租约
            // 代际取，避免续期判定读到换代后的材料。
            && (model.vendor() != rclaw_llm::web::WebVendor::Glm
                || web
                    .credential_snapshot(model.vendor())
                    .filter(|(_, generation)| *generation == commit_lease.generation())
                    .is_some_and(|(credential, _)| {
                        credential.get("refresh_token").is_some()
                    }))
        {
            let expected_generation = commit_lease.generation();
            let expected_fingerprint = commit_lease.fingerprint().to_string();
            // 续期要等 active==0：先释放本次请求占用的名额，否则会等自己到超时。
            commit_lease.release_active();
            match web
                .refresh_for(
                    model.vendor(),
                    expected_generation,
                    &expected_fingerprint,
                    Some(&cancel),
                )
                .await
            {
                Ok(new_generation) => {
                    // 续期结果就是当前代：连同发布身份一起推进绑定（R20-02）。
                    let refreshed_publish = web
                        .credential_snapshot(model.vendor())
                        .filter(|(_, snapshot_generation)| *snapshot_generation == new_generation)
                        .map(|(credential, _)| {
                            crate::web_models::credential_publish_id(model.vendor(), &credential)
                        });
                    let mut authorization_ok = true;
                    if let Some(authorization) = used_authorization.as_mut() {
                        // 授权推进必须在**新代**的厂商闸门内：期间换号/清除/重登时
                        // 不得把旧授权迁到已经不属于它的代际上（R16 P0）。
                        let advanced = web
                            .commit_with(model.vendor(), new_generation, || {
                                slash.advance_egress_generation(
                                    &msg.channel,
                                    &msg.chat_id,
                                    model.vendor(),
                                    &authorization.id,
                                    authorization.generation,
                                    new_generation,
                                    refreshed_publish.as_deref(),
                                )
                            })
                            .unwrap_or(false);
                        if !advanced {
                            authorization_ok = false;
                        } else {
                            authorization.generation = new_generation;
                        }
                    }
                    if !authorization_ok {
                        self.reject_ticket(Some(&ticket)).await;
                        self.reply_web_error(
                            &msg,
                            "外发授权已变化，本次发送已取消；请重新确认后发送",
                        )
                        .await;
                        return super::drain_leftovers(&mut event_rx);
                    }
                    match web.provider_at_generation(
                        &model,
                        new_generation,
                        effort.clone(),
                        search,
                        None,
                    ) {
                        Ok((retry, retry_lease)) => {
                            if retry_lease.fingerprint() != expected_fingerprint {
                                drop(retry_lease);
                                self.reject_ticket(Some(&ticket)).await;
                                self.reply_web_error(
                                    &msg,
                                    "登录态已变化，本次发送已取消；请重新发送",
                                )
                                .await;
                                return super::drain_leftovers(&mut event_rx);
                            }
                            let retry_token = retry_lease.cancellation();
                            let retry_reasoning = make_on_reasoning(&retry_token);
                            commit_lease = retry_lease;
                            outcome = self
                                .call_web(
                                    &msg,
                                    retry.as_ref(),
                                    &projection,
                                    expected_projection.as_deref(),
                                    on_text.clone(),
                                    retry_reasoning,
                                    &cancel,
                                    &retry_token,
                                )
                                .await;
                        }
                        Err(error) => {
                            outcome = Err(error);
                        }
                    }
                }
                Err(error) => {
                    outcome = Err(error);
                }
            }
        }

        // Z.ai 验证码：挂起原发送，等待首个终态；Completed 只恢复一次。
        if matches!(
            outcome.as_ref().err(),
            Some(LlmError::Web {
                kind: WebErrorKind::Captcha,
                ..
            })
        ) {
            if !commit_lease.check() {
                self.reject_ticket(Some(&ticket)).await;
                self.reply_web_error(&msg, "登录态已变化，本次发送已取消；请重新发送")
                    .await;
                return super::drain_leftovers(&mut event_rx);
            }
            let send_id = ticket.send_id.clone();
            let parked_generation = commit_lease.generation();
            // 绑定被拦截请求的那个代际（而不是 park 时的实时凭据）。
            let parked_fingerprint = web
                .credential_at_generation(model.vendor(), parked_generation)
                .map(|credential| {
                    rclaw_llm::web::catalog::account_fingerprint(model.vendor(), &credential)
                })
                .unwrap_or_default();
            let (prompt_id, parked_generation, receiver) = web.park_captcha(
                &send_id,
                model.vendor(),
                parked_fingerprint,
                parked_generation,
            );
            let epoch = commit_lease.cancellation();
            let resolution = tokio::select! {
                biased;
                _ = cancel.cancelled() => CaptchaResolution::Cancelled,
                // 清除/换号：挂起等待立即结束，避免屏障等满 10s 超时。
                _ = epoch.cancelled() => CaptchaResolution::Failed,
                result = tokio::time::timeout(std::time::Duration::from_secs(300), receiver) => {
                    match result {
                        Ok(Ok(resolution)) => resolution,
                        Ok(Err(_)) => CaptchaResolution::Cancelled,
                        Err(_) => CaptchaResolution::TimedOut,
                    }
                }
            };
            // §23.1：本地取消/超时也要终结登记表里的 prompt（否则窗口永远可被轮询，
            // 且下一次 park 会覆盖旧 prompt 而不通知等待方）。
            if matches!(
                resolution,
                CaptchaResolution::Cancelled | CaptchaResolution::TimedOut
            ) {
                let _ = web.resolve_captcha(&prompt_id, resolution.clone());
            }
            match resolution {
                CaptchaResolution::Completed(token) => {
                    // §23.1/§24.1：恢复只发生一次，且必须仍是**原代际**
                    //（验证期间换号/清除/刷新都不得用新凭据发送原文）。
                    if web.generation(model.vendor()) != parked_generation {
                        outcome = Err(LlmError::Web {
                            kind: WebErrorKind::Captcha,
                            message: format!(
                                "{} 验证期间登录态已变化，请重新发送",
                                model.vendor().label()
                            ),
                        });
                    } else if let Ok((retry, retry_lease)) =
                        web.provider(&model, effort.clone(), search, Some(token))
                    {
                        if retry_lease.generation() != parked_generation {
                            drop(retry_lease);
                            outcome = Err(LlmError::Web {
                                kind: WebErrorKind::Captcha,
                                message: format!(
                                    "{} 验证期间登录态已变化，请重新发送",
                                    model.vendor().label()
                                ),
                            });
                            if let Err(error) = outcome.as_ref() {
                                let text = error.to_string();
                                self.reply_web_error(&msg, &text).await;
                            }
                            self.reject_ticket(Some(&ticket)).await;
                            return super::drain_leftovers(&mut event_rx);
                        }
                        let retry_token = retry_lease.cancellation();
                        let retry_reasoning = make_on_reasoning(&retry_token);
                        outcome = self
                            .call_web(
                                &msg,
                                retry.as_ref(),
                                &projection,
                                expected_projection.as_deref(),
                                on_text.clone(),
                                retry_reasoning,
                                &cancel,
                                &retry_token,
                            )
                            .await;
                        commit_lease = retry_lease;
                    }
                }
                CaptchaResolution::Failed => {
                    // 本地合成的失败（如代际撤销）不在登记表里收口：显式终结 prompt，
                    // 宿主下次轮询会按终态关闭窗口。
                    let _ = web.resolve_captcha(&prompt_id, CaptchaResolution::Failed);
                    outcome = Err(LlmError::Web {
                        kind: WebErrorKind::Captcha,
                        message: format!(
                            "{} 验证结果已失效（登录态或账号变化），请重新发送",
                            model.vendor().label()
                        ),
                    });
                }
                CaptchaResolution::Cancelled | CaptchaResolution::TimedOut => {
                    outcome = Err(LlmError::Web {
                        kind: WebErrorKind::Captcha,
                        message: format!("{} 验证未完成，本次发送已取消", model.vendor().label()),
                    });
                }
            }
        }

        if cancel.is_cancelled() {
            self.reject_ticket(Some(&ticket)).await;
            let confirm = Message::plain(Role::Assistant, "（已停止当前任务）");
            // Web 轮内的取消确认：可证明的 Web 来源，走专用事务置 1 并推进版本；
            // 模型元数据与确认行**同一事务**落库（与付费路径同口径）。
            let model_meta = rclaw_store::ModelMetaRecord {
                usage: None,
                provider: model.vendor().id().to_string(),
                model: model.label.clone(),
                effort: effort.clone(),
                web_search: search,
            };
            let confirm_appended = self.session.append_web_internal_with_meta(
                &msg.channel,
                &msg.chat_id,
                &confirm,
                &MessageMeta::assistant_internal(),
                Some(&model_meta),
            );
            if let Err(e) = confirm_appended {
                tracing::warn!("Web 取消确认持久化失败: {e}");
            }
            return super::drain_leftovers(&mut event_rx);
        }

        match outcome {
            Ok(outcome) => {
                // 轮末整段权威快照（与付费路径的「💭 思考中...」收口同一机制）：
                // 流式增量是直播视图，厂商改写/重放（deepseek 快照重放、只含
                // RESPONSE 的清空帧）会让它偏离落库的权威 reasoning；落库前先把
                // 整段思考按快照格式覆盖直播块，落库行才能按同文盖章——否则盖
                // 不上就追加成第二个思考块（「思考块输出两次」）。门禁与增量同
                // 一把尺（reasoning_stream）；内容与已流出的增量同源，无新增暴露。
                // 权威快照用 send().await 而非 try_send：桌面 outbound 队列容量
                // 有限、思考增量按 token 逐条入队，突发时可能占满——快照被丢
                // 弃则收敛失效且无日志（dsh R1 P1）。
                if stream_reasoning {
                    let reasoning = outcome
                        .reasoning
                        .as_ref()
                        .map(|reasoning| reasoning.trim())
                        .filter(|reasoning| !reasoning.is_empty());
                    match reasoning {
                        Some(reasoning) => {
                            let _ = self
                                .outbound_tx
                                .send(
                                    BusMessage::new(
                                        msg.channel.clone(),
                                        msg.chat_id.clone(),
                                        format!("💭 思考中...\n{reasoning}"),
                                    )
                                    .with_intermediate(),
                                )
                                .await;
                        }
                        // 权威值为空但直播增量已经建过思考块（服务端中途清空思考，
                        // 如只含 RESPONSE 的收尾快照）：发一条空正文快照作为「清空」
                        // 信号，前端据此删掉未盖章的直播块——库里没有 thinking 条目
                        // 可与它对位，不删会残留一个只在本次会话可见的孤儿思考块
                        //（dsh R1 P2）。没流出过增量就不发（否则会凭空新建块）。
                        None if reasoning_streamed.load(std::sync::atomic::Ordering::Acquire) => {
                            let _ = self
                                .outbound_tx
                                .send(
                                    BusMessage::new(
                                        msg.channel.clone(),
                                        msg.chat_id.clone(),
                                        "💭 思考中...".to_string(),
                                    )
                                    .with_intermediate(),
                                )
                                .await;
                        }
                        None => {}
                    }
                }
                let usage = rclaw_store::usage::TurnUsage {
                    web: true,
                    ..super::usage::InputEstimate::web(&projection).finish(&outcome)
                };
                let reply = outcome.text;
                let mut blocks = vec![ContentBlock::text(reply.clone())];
                if let Some(reasoning) = outcome.reasoning.as_ref() {
                    if !reasoning.trim().is_empty() {
                        blocks.push(ContentBlock::reasoning(reasoning.clone()));
                    }
                }
                let final_msg = Message {
                    id: 0,
                    role: Role::Assistant,
                    content: blocks,
                    tool_call_id: None,
                    ts: 0,
                };
                // §19.1：提交在厂商锁内复核代际（未清除/未换号）后写答复并收口票据；
                // 锁序 vendor → chat，清除屏障要么等这次提交结束，要么让提交丢弃结果。
                let commit_gate = self.commit_gate_for(&msg.channel, &msg.chat_id);
                // A04：首次外发建立与「答复 + 票据成功」同一事务条件置位。
                let establish_key = used_authorization.as_ref().map(|_| {
                    format!(
                        "web_egress/{}/{}/{}",
                        msg.channel,
                        msg.chat_id,
                        model.vendor().id()
                    )
                });
                let establish = used_authorization.as_ref().and_then(|authorization| {
                    establish_key
                        .as_ref()
                        .map(|key| rclaw_store::web_store::EgressEstablish {
                            key: key.clone(),
                            authorization_id: authorization.id.as_str(),
                            payload_digest: authorization.payload_digest.as_str(),
                            generation: authorization.generation,
                            fingerprint: authorization.fingerprint.as_str(),
                        })
                });
                // 模型元数据与答复**同一事务**落库：免费网页模型的档位/搜索是会话
                // 选择的直接事实，display 用目录里的 label。
                let model_meta = rclaw_store::ModelMetaRecord {
                    usage: Some(usage),
                    provider: model.vendor().id().to_string(),
                    model: model.label.clone(),
                    effort: effort.clone(),
                    web_search: search,
                };
                let committed = web.commit_with(model.vendor(), commit_lease.generation(), || {
                    // 锁序：vendor → 本次执行锁 → 存储；取消在置令牌前先取同一把锁。
                    let _gate = commit_gate.as_ref().and_then(|gate| gate.lock().ok());
                    if cancel.is_cancelled() {
                        return Err(rclaw_store::StoreError::Other(
                            "已取消：答复未保存".to_string(),
                        ));
                    }
                    self.session.append_web_answer(
                        &msg.channel,
                        &msg.chat_id,
                        &final_msg,
                        &MessageMeta::assistant_chat(),
                        &ticket.send_id,
                        establish.as_ref(),
                        Some(&model_meta),
                    )
                });
                let saved = match committed {
                    Some(Ok(ids)) => {
                        // 答复与票据收尾同事务成功：解除 Drop 的拒绝责任。
                        if let Some(scope) = pending_scope.as_mut() {
                            scope.armed = false;
                        }
                        ids
                    }
                    Some(Err(error)) => {
                        self.reject_ticket(Some(&ticket)).await;
                        self.reply_web_error(&msg, &format!("保存回复失败: {error}"))
                            .await;
                        return super::drain_leftovers(&mut event_rx);
                    }
                    None => {
                        self.reject_ticket(Some(&ticket)).await;
                        self.reply_web_error(&msg, "登录态已变化，本次回复未保存；请重新发送")
                            .await;
                        return super::drain_leftovers(&mut event_rx);
                    }
                };
                self.observe_result(&msg, &reply, true, Some(saved));
                let mut reply_msg =
                    BusMessage::new(msg.channel.clone(), msg.chat_id.clone(), reply);
                // 终态回执带原提交的 client_ref（r7 P1，同 turn.rs 终局口径）。
                if let Some(client_ref) = msg.client_ref() {
                    reply_msg = reply_msg.with_client_ref(client_ref.to_string());
                }
                let _ = self.outbound_tx.send(reply_msg).await;
                // 建立已在答复落库的同一事务里条件置位（A04）：外发通知只是提示，
                // 结果是持久化的答复；推送失败也由 UI 重新加载时看到。
            }
            Err(error) => {
                self.reject_ticket(Some(&ticket)).await;
                // 明确登录失效（刷新后仍 401）：按原代际清除凭据并通知前端
                // 重新登录（草稿由前端保留）。代际已变说明是换号/清除，不重复处理。
                // 执行取消不是「上游判定失效」：取消期间不得据此清除凭据（B5）。
                // r2-P0-1：游客租约（glm-guest: 前缀）**不得进入清除**——本次
                // 发送根本没用到槽里的凭据（旧网页凭据/过期无 refresh 手机凭据
                // 属于账号身份），按游客 401 清掉等于把失败归到账号清除流程；
                // 空槽还可能推进代际并误弹「清言登录已失效」。游客 401 保留
                // 原错误结束本轮。
                if !cancel.is_cancelled()
                    && matches!(
                        error,
                        LlmError::Web {
                            kind: WebErrorKind::AuthExpired,
                            ..
                        }
                    )
                    && commit_lease.check()
                    && !commit_lease.fingerprint().starts_with("glm-guest:")
                {
                    let vendor = model.vendor();
                    let generation = commit_lease.generation();
                    let send_id = ticket.send_id.clone();
                    // 先释放本轮回执占用：清除屏障要等 active==0，否则空转 10s。
                    drop(commit_lease);
                    // 只有「确实清掉了这一代」才通知：换号/已被清除时不误弹登录。
                    match web
                        .clear_credential_if_with(vendor, Some(generation), Some(&cancel))
                        .await
                    {
                        Ok(true) => web.mark_login_needed(vendor, &msg.chat_id, &send_id),
                        // r12-P2：Ok(false) = 无厂商槽/预期代际失配（换代/已被接管）。
                        Ok(false) => tracing::info!(
                            vendor = vendor.id(),
                            "401 清除未生效（登录态已换代或无槽位），保留现场"
                        ),
                        Err(clear_error) => {
                            // 主动取消是正常退出（r13-P2）：只按**错误类型**识别——
                            // 清除函数在等待/删除前观察到取消才返回 StreamAborted；
                            // 外部取消令牌并发为真时仍可能是真删除故障，不能吞告警。
                            if matches!(clear_error, LlmError::StreamAborted(_)) {
                                tracing::info!(
                                    vendor = vendor.id(),
                                    "401 清除随发送取消而中止，凭据保留待下次判定"
                                );
                            } else {
                                // r11-P2：真正的清除故障（屏障等待超时/存储删除失败）
                                // 会让失效凭据继续留在发送路径上——必须可见。
                                tracing::warn!(
                                    vendor = vendor.id(),
                                    %clear_error,
                                    "401 后清除失效凭据失败，后续发送可能继续 401"
                                );
                            }
                        }
                    }
                }
                self.reply_web_error(&msg, &error.to_string()).await;
            }
        }
        super::drain_leftovers(&mut event_rx)
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_web(
        &self,
        _msg: &BusMessage,
        provider: &rclaw_llm::web::WebProvider,
        prompt: &rclaw_llm::web::projection::WebPrompt,
        expected_projection: Option<&str>,
        on_text: rclaw_llm::OnText,
        on_reasoning: rclaw_llm::OnReasoning,
        cancel: &tokio_util::sync::CancellationToken,
        lease: &tokio_util::sync::CancellationToken,
    ) -> rclaw_llm::Result<rclaw_core::ChatOutcome> {
        // 直接发送**已冻结**的投影：不再二次裁剪，确认的就是发出的（A04）。
        if let Some(expected) = expected_projection {
            if rclaw_llm::web::web_projection_digest(prompt) != expected {
                return Err(LlmError::Web {
                    kind: WebErrorKind::Unavailable,
                    message: "确认的发送范围与实际内容不一致，请重新确认后再发送".to_string(),
                });
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(LlmError::StreamAborted("已取消".to_string())),
            _ = lease.cancelled() => Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                message: "登录态已变更，本次请求已中止".to_string(),
            }),
            result = provider.chat_with_prompt(prompt, on_text, on_reasoning) => result,
        }
    }

    async fn reject_ticket(&self, ticket: Option<&rclaw_store::web_store::PendingTurn>) {
        if let Some(ticket) = ticket {
            let _ = self
                .session
                .finish_pending_turn(&ticket.send_id, PendingTurnState::Rejected);
        }
    }

    pub(super) async fn reply_web_error(&self, msg: &BusMessage, text: &str) {
        self.observe_terminal(msg, text);
        let mut reply = BusMessage::new(
            msg.channel.clone(),
            msg.chat_id.clone(),
            format!("免费模型调用失败：{text}"),
        );
        // 终态回执带原提交的 client_ref（r6 P1）：同键换代后送达的旧轮次错误，
        // 前端按代次过滤丢弃，不再被误当当前提交解除忙碌/结算工具。
        if let Some(client_ref) = msg.client_ref() {
            reply = reply.with_client_ref(client_ref.to_string());
        }
        let _ = self.outbound_tx.send(reply).await;
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// 读取当前消息里的附件副本，构造上传媒体（数量/大小上限 + sha256 核对）。
fn read_media(
    base: &std::path::Path,
    current: &rclaw_core::Message,
    vendor: rclaw_llm::web::WebVendor,
    send_id: &str,
) -> rclaw_llm::Result<Vec<WebMedia>> {
    const MAX_FILES: usize = 4;
    const MAX_FILE: usize = 10 * 1024 * 1024;
    const MAX_TOTAL: usize = 20 * 1024 * 1024;
    let mut out = Vec::new();
    let mut total = 0usize;
    for block in &current.content {
        let ContentBlock::AttachmentRef {
            path,
            name,
            mime,
            size,
            sha256,
            send_id: ref_send_id,
            vendor: ref_vendor,
        } = block
        else {
            continue;
        };
        // §16.5/§17.4：引用必须由本次发送创建并绑定当前厂商；跨发送/跨厂商复用一律拒绝。
        if ref_send_id != send_id || ref_vendor != vendor.id() {
            return Err(LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: format!("附件「{name}」不属于本次发送或绑定到其它厂商，请重新附加"),
            });
        }
        // 只接受本发送目录下的不可变副本 + 强制的 size/sha256 身份。
        if sha256.is_empty() || !path.starts_with(&format!(".attachments/{send_id}/")) {
            return Err(LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: format!("附件「{name}」缺少身份信息，请重新附加"),
            });
        }
        if out.len() >= MAX_FILES {
            return Err(LlmError::BadResponse(format!(
                "单轮最多 {MAX_FILES} 个附件"
            )));
        }
        let relative = std::path::Path::new(path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Err(LlmError::BadResponse("附件路径非法".to_string()));
        }
        let full = base.join(relative);
        // 逐级句柄下钻：Unix 用 openat(O_NOFOLLOW|O_DIRECTORY) 走到父目录，
        // Windows 逐级打开并拒绝重解析点；末端也只从该父目录打开（C3）。
        // 从工作区根逐级下钻（`.attachments` 也是受检组件，R15-06）。
        let parent_relative = relative.parent().ok_or_else(|| LlmError::Web {
            kind: WebErrorKind::UploadFailed,
            message: format!("附件「{name}」路径非法，请重新附加"),
        })?;
        let file_name = relative
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: format!("附件「{name}」路径非法，请重新附加"),
            })?;
        let chain = rclaw_tools::files::trusted_dir::DirChain::open(base, parent_relative)
            .map_err(|_| LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: format!("附件「{name}」目录不可用，请重新附加"),
            })?;
        let mut file = chain.open_read(file_name).map_err(|_| LlmError::Web {
            kind: WebErrorKind::UploadFailed,
            message: format!("附件「{name}」不可读，请重新附加"),
        })?;
        let metadata = file.metadata().map_err(|_| LlmError::Web {
            kind: WebErrorKind::UploadFailed,
            message: format!("附件「{name}」不可读，请重新附加"),
        })?;
        let _ = &full;
        if !metadata.file_type().is_file() {
            return Err(LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: format!("附件「{name}」不是普通文件，请重新附加"),
            });
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(LlmError::Web {
                    kind: WebErrorKind::UploadFailed,
                    message: format!("附件「{name}」是重解析点，请重新附加"),
                });
            }
        }
        if metadata.len() != *size || metadata.len() as usize > MAX_FILE {
            return Err(LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: format!("附件「{name}」大小与选择时不一致，请重新附加"),
            });
        }
        use std::io::Read;
        let mut bytes = Vec::with_capacity((*size).min(MAX_FILE as u64) as usize);
        file.by_ref()
            .take(*size + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: format!("附件「{name}」不可读，请重新附加"),
            })?;
        if bytes.len() as u64 != *size {
            return Err(LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: format!("附件「{name}」大小与选择时不一致，请重新附加"),
            });
        }
        total = total.saturating_add(bytes.len());
        if total > MAX_TOTAL {
            return Err(LlmError::BadResponse("附件总大小超过 20 MiB".to_string()));
        }
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(&bytes);
        let actual: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        if !actual.eq_ignore_ascii_case(sha256) {
            return Err(LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: format!("附件「{name}」已被修改，请重新附加"),
            });
        }
        let upload_id = format!("{send_id}:{}", out.len());
        out.push(WebMedia {
            send_id: send_id.to_string(),
            upload_id,
            // 完整 SHA-256 作为授权摘要里的附件身份：截断值会让「前缀相同的不同
            // 内容」复用同一条授权（R14-08）。
            attachment_id: actual,
            name: name.clone(),
            mime: mime.clone(),
            bytes,
        });
    }
    Ok(out)
}
