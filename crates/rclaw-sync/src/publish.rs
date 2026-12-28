//! 发布扫描（§7.1、§9.3 第 1 步）：扫描本机变更，排进 `sync_outbox`。
//!
//! 会话写路径不知道同步的存在：扫描器事后发现还没有 `gid` 的消息行、与上次发布时不同的
//! 属性值，各自排成 op。有活动 turn 的会话跳过，等 turn 结束再扫。
//!
//! 标题、归档、目标按**分支**生效（§7.6）：`session.set{sid, at, 字段, 值}` 的 `at` 是设置
//! 时该分支末条消息的 `gid`，它对「链上含有 `at`」的本地会话生效；一个本地会话的属性取
//! 所有对它生效的设置里 HLC 最大的那个。

use rclaw_store::session::raw;
use rclaw_store::session::session_goal_key;
use rclaw_store::session::session_pin_key;
use rclaw_store::session_title_key;
use rclaw_store::sync_db::{self, SEAL_LOCAL};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::config::Scopes;
use crate::db::{self, scope, DeviceInfo};
use crate::error::Result;
use crate::ids;
use crate::map::{self, MapOutcome, SessionMap};
use crate::op::Op;
use crate::portable;
use crate::{ChatKey, Ctx};

/// 一轮同步用到的设置（配置在运行中可以改，每轮取一份）。
#[derive(Debug, Clone)]
pub struct Settings {
    /// 本机当前的设备身份。
    pub device: String,
    /// 本机用过的全部身份（当前的在最前）。
    pub my_ids: Vec<String>,
    pub scopes: Scopes,
    pub gbrain_parts: Vec<String>,
    pub gbrain_libraries: Vec<String>,
    /// 参与同步的会话通道。
    pub channels: Vec<String>,
    pub device_name: String,
    pub trash_days: u64,
    /// 被引用的工作区文件大小上限（字节）。
    pub attachment_max: u64,
}

impl Settings {
    pub fn is_me(&self, device: &str) -> bool {
        self.my_ids.iter().any(|id| id == device)
    }
}

pub const KV_SCAN: &str = "sync/scan";

/// 目标（`/goal`）在线上的大小上限。
pub const GOAL_MAX: usize = 16 * 1024;

/// 这个会话是否参与会话同步：范围开着、通道在名单里、键合规、已授权私聊、不是群聊的内部
/// 会话、没有被标成「仅本机」。
pub fn eligible(conn: &Connection, s: &Settings, channel: &str, chat_id: &str) -> Result<bool> {
    if !s.scopes.sessions
        || !s.channels.iter().any(|c| c == channel)
        || !ids::valid_session_key(channel, chat_id)
        || crate::merge::is_internal_chat(channel, chat_id)
        || (chat_id.starts_with("bot-") && !(s.scopes.bot_chats && s.scopes.bots))
    {
        return Ok(false);
    }
    Ok(sync_db::kv_get(conn, &db::local_only_key(channel, chat_id))?.is_none())
}

/// 扫描一个会话：给新行分配身份并排队，属性有变化就登记。在调用方的写事务里执行。
/// 不参与同步的会话只分配身份（合入时判断「末条」要用），不排队。
///
/// `guard_held`：调用方是否持有这个会话的合入守卫。只有持有守卫才能消费置顶待登记
/// 标记——预读标记之后、写事务开始之前，运行时仍可能在这个会话上启动 turn 并落库
/// 新消息；无守卫时新出现的标记只能留给下一轮（预读会看到它并取守卫）。
pub fn scan_session(
    conn: &Connection,
    s: &Settings,
    session_id: i64,
    guard_held: bool,
) -> Result<MapOutcome> {
    let Some((channel, chat_id)) = raw::session_key(conn, session_id)? else {
        return Ok(MapOutcome::default());
    };
    let queue = eligible(conn, s, &channel, &chat_id)?;
    let mut outcome = map::ensure_mapped(conn, &s.device, session_id, queue)?;
    // 这里是唯一能消费置顶待登记标记的地方：持守卫时调用方已确认会话不忙，上面
    // ensure_mapped 又把新消息映射完——session.tip 是这个分支真正的末条。消息映射
    // 被暂停（出现了这个版本表达不了的行）时 tip 停在暂停点之前，消费标记会登记到
    // 旧锚点、误作用到同线程的其他分支——保留标记，等映射恢复后处理。
    let consume_marker = queue && guard_held && !map::mapping_halted(conn, session_id)?;
    if queue {
        if let Some(session) = map::session_map(conn, session_id)? {
            let (queued, repaired) =
                publish_attrs(conn, &s.device, &session, true, consume_marker)?;
            outcome.queued += queued;
            outcome.repaired_pinned |= repaired;
        }
    }
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// 属性
// ---------------------------------------------------------------------------

/// 一个会话的四个可同步属性。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Attrs {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub goal: Option<serde_json::Value>,
    #[serde(default)]
    pub pinned: bool,
}

pub const FIELDS: [&str; 4] = ["title", "archived", "goal", "pinned"];

impl Attrs {
    fn get(&self, field: &str) -> serde_json::Value {
        match field {
            "title" => self
                .title
                .clone()
                .map_or(serde_json::Value::Null, serde_json::Value::String),
            "archived" => serde_json::Value::Bool(self.archived),
            "pinned" => serde_json::Value::Bool(self.pinned),
            _ => self.goal.clone().unwrap_or(serde_json::Value::Null),
        }
    }

    fn set(&mut self, field: &str, value: &serde_json::Value) {
        match field {
            "title" => self.title = value.as_str().and_then(portable::clean_title),
            "archived" => self.archived = value.as_bool().unwrap_or(false),
            "pinned" => self.pinned = value.as_bool().unwrap_or(false),
            _ => self.goal = clean_goal(value),
        }
    }
}

/// 目标只接受对象（运行时写的就是 `{"objective": …, "created_at": …}`），并限制大小。
fn clean_goal(value: &serde_json::Value) -> Option<serde_json::Value> {
    (value.is_object() && value.to_string().len() <= GOAL_MAX).then(|| value.clone())
}

/// `session.set` 的值是否合规（§11.3）。
pub fn check_attr(field: &str, value: &serde_json::Value) -> bool {
    match field {
        "title" => value.is_null() || value.as_str().is_some_and(|t| t.len() <= 1024),
        "archived" => value.is_boolean(),
        "pinned" => value.is_boolean(),
        "goal" => {
            value.is_null()
                || value.as_object().is_some_and(|object| {
                    // 与运行时目标快照及完整 JSON 条件删除保持一致。
                    object.len() == 2
                        && object
                            .get("created_at")
                            .is_some_and(serde_json::Value::is_i64)
                        && object
                            .get("objective")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|text| {
                                !text.trim().is_empty() && text.chars().count() <= 2000
                            })
                        && value.to_string().len() <= GOAL_MAX
                })
        }
        _ => false,
    }
}

// 只有键确实缺席才表示本地清除。损坏的原值沿用发布基线，不传播为 null。
fn local_goal(
    raw: Option<String>,
    baseline: impl FnOnce() -> Result<Option<serde_json::Value>>,
) -> Result<Option<serde_json::Value>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(value) if !value.is_null() && check_attr("goal", &value) => Ok(Some(value)),
        _ => baseline(),
    }
}

/// 读出会话当前的属性值。
pub fn local_attrs(conn: &Connection, channel: &str, chat_id: &str) -> Result<Attrs> {
    let title = sync_db::kv_get(conn, &session_title_key(channel, chat_id))?
        .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
        .and_then(|title| portable::clean_title(&title));
    let archived: bool = conn
        .query_row(
            "SELECT archived_at IS NOT NULL FROM session WHERE channel = ?1 AND chat_id = ?2",
            params![channel, chat_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false);
    let goal = local_goal(
        sync_db::kv_get(conn, &session_goal_key(channel, chat_id))?,
        || {
            Ok(map::session_map_by_key(conn, channel, chat_id)?
                .and_then(|session| published_attrs(&session).goal))
        },
    )?;
    let pinned = sync_db::kv_get(conn, &session_pin_key(channel, chat_id))?
        .and_then(|raw| serde_json::from_str::<bool>(&raw).ok())
        .unwrap_or(false);
    Ok(Attrs {
        title,
        archived,
        goal,
        pinned,
    })
}

fn write_local_attr(
    conn: &Connection,
    channel: &str,
    chat_id: &str,
    field: &str,
    attrs: &Attrs,
) -> Result<()> {
    match field {
        "title" => {
            let key = session_title_key(channel, chat_id);
            match &attrs.title {
                Some(title) => sync_db::kv_put(
                    conn,
                    &key,
                    &serde_json::Value::String(title.clone()).to_string(),
                )?,
                None => sync_db::kv_del(conn, &key)?,
            }
        }
        "archived" => {
            // 归档时刻取现在；已经是目标状态时不动（保留原来的归档时刻）。
            conn.execute(
                "UPDATE session SET archived_at = CASE WHEN ?3 THEN COALESCE(archived_at, ?4) \
                 ELSE NULL END WHERE channel = ?1 AND chat_id = ?2",
                params![channel, chat_id, attrs.archived, raw::now_millis()],
            )?;
        }
        "pinned" => {
            let key = session_pin_key(channel, chat_id);
            if attrs.pinned {
                sync_db::kv_put(conn, &key, "true")?;
            } else {
                sync_db::kv_del(conn, &key)?;
            }
        }
        _ => {
            rclaw_store::session::SessionGoal::apply_synced(
                conn,
                channel,
                chat_id,
                attrs.goal.as_ref(),
            )?;
        }
    }
    Ok(())
}

fn published_attrs(session: &SessionMap) -> Attrs {
    session
        .published
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default()
}

fn store_published(conn: &Connection, session_id: i64, attrs: &Attrs) -> Result<()> {
    conn.execute(
        "UPDATE sync_session SET published = ?2 WHERE session_id = ?1",
        params![session_id, serde_json::to_string(attrs)?],
    )?;
    Ok(())
}

/// 分支属性在 `sync_state` 里的键：`<sid>|<at>|<字段>`（`at` 为空 = 对所有分支生效）。
pub fn attr_key(sid: &str, at: Option<&str>, field: &str) -> String {
    format!("{sid}|{}|{field}", at.unwrap_or(""))
}

/// 记下一条属性设置（后写者胜）。返回是否比已有的新。
pub fn record_attr(
    conn: &Connection,
    sid: &str,
    at: Option<&str>,
    field: &str,
    hlc: &str,
    value: &serde_json::Value,
) -> Result<bool> {
    db::state_put_lww(
        conn,
        scope::ATTR,
        &attr_key(sid, at, field),
        hlc,
        None,
        Some(&value.to_string()),
    )
}

/// 同一锚点连续编辑会覆盖上一次的值。仅在排队期间按新 HLC 记下原值，
/// 以便撤回时还原仍对并发分支有效的公开属性。这些记录不进快照。
fn record_local_attr(
    conn: &Connection,
    session: &SessionMap,
    field: &str,
    hlc: &str,
    value: &serde_json::Value,
    queued: bool,
) -> Result<()> {
    let at = session.tip.as_deref();
    if queued {
        conn.execute(
            "INSERT INTO sync_state(scope,key,hlc,hash,value)
             SELECT 'attr-undo',?1,hlc,key,value FROM sync_state
             WHERE scope='attr' AND key=?2 AND hlc<?1",
            params![hlc, attr_key(&session.sid, at, field)],
        )?;
    }
    record_attr(conn, &session.sid, at, field, hlc, value)?;
    Ok(())
}

/// 把本机改过的属性记进分支属性表；`publish` 为真时同时登记成 `session.set` 发出去。
/// 不发布的会话（通道不在同步名单里、`session.open` 还没排队）也要记：合入远端的设置时
/// 按 HLC 比较，本机刚改的值不该被更早的远端值盖掉。返回 (登记发出的条数, 修复基线时
/// 是否改写了本机 pinned)。
///
/// 回退旧版防线：旧版本重写 published 快照时结构体里没有 pinned 字段（JSON 缺该键）。
/// 只修 pinned 一个字段——其它字段（title/archived/goal）必须走正常「先登记本地差异、
/// 再按 HLC 应用」流程，基线修复不能覆盖它们：
/// - 已存分支属性里有 pinned 记录 → 按 HLC 取有效值，纠正本机 kv（旧版在职期间
///   收到、未应用的远端决定），并把基线**无条件**写进快照（缺键不补就会每次扫描
///   重走本修复）；
/// - 没有记录 → 基线取 false，本机 kv 的置顶从未进过同步，视为本地改动照常发布
///   （升级后首次置顶不丢）。
///
/// `consume_marker`：只有消息扫描路径（[`scan_session`]：会话不忙、消息已完成映射，
/// `session.tip` 是这个分支真正的末条）才可以消费置顶待登记标记。属性扫描与合入后的
/// 重算可能发生在会话忙碌、新消息尚未映射的时候——那时的 tip 是与同线程其他分支
/// 共享的祖先，按它登记会让置顶作用到别的分支。这两条路径上标记还在时整体跳过
/// pinned（不登记、不入队、不修基线，快照的 pinned 维持原样），留给消息扫描处理；
/// 会话忙碌被跳过时引擎会在它空下来后重扫，标记不会丢。
pub fn publish_attrs(
    conn: &Connection,
    device: &str,
    session: &SessionMap,
    publish: bool,
    consume_marker: bool,
) -> Result<(usize, bool)> {
    let publish = publish && session.sealed != SEAL_LOCAL;
    let mut current = local_attrs(conn, &session.channel, &session.chat_id)?;
    let published_before = published_attrs(session);
    let published_missing_pinned = session.published.as_deref().is_some_and(|raw| {
        serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .is_some_and(|value| value.get("pinned").is_none())
    });
    let mut repaired_pinned = false;
    // 快照随各步推进后的值（最终落库用）。
    let mut published = published_before.clone();
    let mut count = 0usize;

    // 用户显式置顶（chat_pin 写的待登记标记）：优先于任何已存记录——登记（新 HLC）
    // 并直接入队，基线取该值。没有它，升级基线修复会把扫描前刚写的置顶当旧版残留
    // 纠正掉。
    // 标记还在、但这条路径不能消费：pinned 整体跳过。
    let mut marker_recorded = false;
    let mut marker_consumed = false;
    let skip_pinned = if consume_marker {
        if let Some(pending) = take_pending_pin(conn, &session.channel, &session.chat_id, device)? {
            let pinned = pending.pinned;
            // 标记被本路径取走（含净零丢弃）：消费后要把已存的 pinned 有效值补应用
            // 一次（见下方 recompute）。
            marker_consumed = true;
            let stored = effective_stored_pinned_with_hlc(conn, &session.sid, session.session_id)?;
            // 动作 HLC（完整字符串，含点击时的设备段，由标记原样带出）：与已存
            // 记录的比较、以及后续入队/登记都用它——同步合入的 LWW 比的就是完整
            // 字符串。
            let action_hlc = pending.hlc.clone();
            // 与最新已存记录比先后（HLC 定宽字典序可比）：记录晚于用户动作（远端
            // 决定在动作之后到达）→ 远端胜出：丢弃标记，下方 recompute 把远端值应用
            // 到本机并通知侧栏。动作不晚于记录（或无记录）→ 用户意图胜出：登记并入
            // 队，压过旧记录。
            let remote_newer = match (&action_hlc, &stored) {
                (Some(action_hlc), Some((stored_hlc, _))) => {
                    // 解析不出（损坏/历史异常）视为无法判定，用户动作胜出。
                    sync_db::hlc_parts(stored_hlc).is_some() && stored_hlc > action_hlc
                }
                _ => false,
            };
            // 动作已被体现：丢掉标记即可，不重复登记/入队。判「已体现」不能只看值
            // 是否相同——同值但更旧的记录不算（远端稍后还会发来更晚的相反决定，而
            // 用户的这次点击本应压过它）。有动作时钟时要求「值相同且记录不早于
            // 动作」（完整 HLC 比较）；旧格式标记没有时钟，保持按值比较。无已存记录
            // 时与快照比较；快照也缺失（会话从未发布过）+ 未置顶 → 无事可发。
            let reflected = match (&action_hlc, &stored) {
                (Some(action_hlc), Some((stored_hlc, stored_pinned))) => {
                    pinned == *stored_pinned
                        && sync_db::hlc_parts(stored_hlc).is_some()
                        && stored_hlc >= action_hlc
                }
                (None, Some((_, stored_pinned))) => pinned == *stored_pinned,
                // 有动作时钟但从没有过属性记录（例如会话从未发布过置顶）：即使值
                // 等于快照默认值也要发布这次显式动作——否则更早发生、稍后才到达
                // 的远端相反决定会把用户这次更晚的动作覆盖掉。
                (Some(_), None) => false,
                (None, None) => {
                    pinned == published.pinned && (session.published.is_some() || !pinned)
                }
            };
            if !remote_newer && !reflected {
                marker_recorded = true;
                let value = serde_json::json!(pinned);
                // 本地记录与入队的 op 同一作用域（at = 当前分支末条）：写成全局记录
                // 会让同一线程的其他分支也被置顶。HLC 用 enqueue 返回的那一个——
                // 单独 tick 会让属性记录比发出的 op 旧一拍。
                // 显式操作（带点击 HLC）的标记：线上 op 与本地属性记录都用点击那
                // 一刻的 HLC——若改用入队时新发的值，同一条远端操作在扫描前/后
                // 到达会得到相反的胜负。旧格式标记没有动作时钟，退回新发。
                let mut hlc = action_hlc.clone();
                if publish {
                    count += 1;
                    let op = Op::SessionSet {
                        sid: session.sid.clone(),
                        at: session.tip.clone(),
                        field: "pinned".to_string(),
                        value: value.clone(),
                    };
                    match &action_hlc {
                        Some(action_hlc) => map::enqueue_with_hlc(
                            conn,
                            Some(session.session_id),
                            &serde_json::to_string(&op)?,
                            action_hlc,
                        )?,
                        None => {
                            hlc = Some(map::enqueue(conn, device, Some(session.session_id), &op)?);
                        }
                    }
                }
                let hlc = match hlc {
                    Some(hlc) => hlc,
                    None => sync_db::hlc_tick(conn, device)?,
                };
                record_local_attr(conn, session, "pinned", &hlc, &value, publish)?;
                if current.pinned != pinned {
                    write_local_attr(
                        conn,
                        &session.channel,
                        &session.chat_id,
                        "pinned",
                        &Attrs {
                            title: None,
                            archived: false,
                            goal: None,
                            pinned,
                        },
                    )?;
                    current.pinned = pinned;
                    repaired_pinned = true;
                }
                published.pinned = pinned;
            }
        }
        false
    } else {
        sync_db::kv_get(
            conn,
            &rclaw_store::session::session_pin_pending_key(&session.channel, &session.chat_id),
        )?
        .is_some()
    };

    if published_missing_pinned && !marker_recorded && !skip_pinned {
        let baseline_pinned = match effective_stored_pinned(conn, &session.sid, session.session_id)?
        {
            Some(stored) => {
                // 有已存远端记录：按 HLC 把远端决定落到本机。
                if current.pinned != stored {
                    write_local_attr(
                        conn,
                        &session.channel,
                        &session.chat_id,
                        "pinned",
                        &Attrs {
                            title: None,
                            archived: false,
                            goal: None,
                            pinned: stored,
                        },
                    )?;
                    current.pinned = stored;
                    repaired_pinned = true;
                }
                stored
            }
            // 没有任何已存 pinned 记录：**不动本机 kv**——本机置顶是本地改动，由
            // 下方 FIELDS 循环登记成 session.set 发布出去（升级后首次置顶不丢）；
            // 基线先按 false 占位写进快照。
            None => false,
        };
        // 基线无条件写进快照（缺键不补就会每次扫描重走本修复）。
        published = Attrs {
            title: published.title.clone(),
            archived: published.archived,
            goal: published.goal.clone(),
            pinned: baseline_pinned,
        };
    }

    // 标记已消费（含净零丢弃）：把已存的 pinned 有效值补应用一次。合入远端决定时
    // 标记还在会被暂缓（apply_effective 跳过 pinned），净零丢弃标记后也没有其他路径
    // 重算——都在这里收口。标记刚以本机最新 HLC 登记的场合，重算结果就是标记值本身，
    // 无害；净零的场合，远端更晚的决定按 HLC 落到本机，值变化时随 repaired_pinned
    // 触发侧栏刷新。
    if marker_consumed || marker_recorded {
        if let Some(stored) = effective_stored_pinned(conn, &session.sid, session.session_id)? {
            if current.pinned != stored {
                write_local_attr(
                    conn,
                    &session.channel,
                    &session.chat_id,
                    "pinned",
                    &Attrs {
                        title: None,
                        archived: false,
                        goal: None,
                        pinned: stored,
                    },
                )?;
                current.pinned = stored;
                repaired_pinned = true;
            }
            published.pinned = stored;
        }
    }

    for field in FIELDS {
        if skip_pinned && field == "pinned" {
            continue;
        }
        let value = current.get(field);
        if (field == "goal" && !check_attr(field, &value)) || value == published.get(field) {
            continue;
        }
        let hlc = if publish {
            count += 1;
            map::enqueue(
                conn,
                device,
                Some(session.session_id),
                &Op::SessionSet {
                    sid: session.sid.clone(),
                    at: session.tip.clone(),
                    field: field.to_string(),
                    value: value.clone(),
                },
            )?
        } else {
            sync_db::hlc_tick(conn, device)?
        };
        record_local_attr(conn, session, field, &hlc, &value, publish)?;
        published.set(field, &value);
        if field == "title" {
            // 用户自己起了名字：继承来的「某设备的分支」之类的标注不再显示。
            let key = session.session_id.to_string();
            db::state_del(conn, scope::BRANCH, &key)?;
            db::state_del(conn, scope::LANDED, &key)?;
        }
    }

    // 快照落库：内容没变就不写（消息扫描每个候选会话都会走到这里）；唯一例外是
    // 旧快照缺 pinned 键的修复——哪怕值相等（基线 false），也要把键补上，否则每次
    // 扫描都会重走缺键修复。
    if skip_pinned {
        if published != published_before {
            store_published_except_pinned(conn, session, &published)?;
        }
    } else if published != published_before || published_missing_pinned {
        store_published(conn, session.session_id, &published)?;
    }
    Ok((count, repaired_pinned))
}

/// 快照只推进非 pinned 字段，pinned 维持原样——旧快照缺键时继续缺键（基线还没建立），
/// 留到能消费置顶标记的那次再按 HLC 修。
fn store_published_except_pinned(
    conn: &Connection,
    session: &SessionMap,
    attrs: &Attrs,
) -> Result<()> {
    let mut value = match session.published.as_deref() {
        Some(raw) => {
            serde_json::from_str::<serde_json::Value>(raw).unwrap_or_else(|_| serde_json::json!({}))
        }
        None => serde_json::json!({}),
    };
    if !value.is_object() {
        value = serde_json::json!({});
    }
    let object = value.as_object_mut().expect("上面已保证是对象");
    for field in ["title", "archived", "goal"] {
        object.insert(field.to_string(), attrs.get(field));
    }
    conn.execute(
        "UPDATE sync_session SET published = ?2 WHERE session_id = ?1",
        params![session.session_id, value.to_string()],
    )?;
    Ok(())
}

/// 取走（读出并删除）chat_pin 写下的「显式操作待登记」标记，返回置顶值与动作
/// 逻辑时钟（完整 HLC 字符串）。兼容旧格式：`{"v","w","c","at"}` 用当前设备段
/// 重拼；裸 `true` / `false`、`{"v":bool,"at":ms}` 没有动作 HLC，按「无动作
/// 时钟」处理：与已存记录无法比先后，用户动作胜出，照常登记/入队。
#[derive(Debug, Clone)]
struct PendingPin {
    pinned: bool,
    hlc: Option<String>,
}

fn take_pending_pin(
    conn: &Connection,
    channel: &str,
    chat_id: &str,
    device: &str,
) -> Result<Option<PendingPin>> {
    let key = rclaw_store::session::session_pin_pending_key(channel, chat_id);
    let Some(raw) = sync_db::kv_get(conn, &key)? else {
        return Ok(None);
    };
    sync_db::kv_del(conn, &key)?;
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => serde_json::Value::Bool(raw.trim() == "true"),
    };
    let pinned = match &value {
        serde_json::Value::Bool(pinned) => *pinned,
        _ => value.get("v").and_then(|v| v.as_bool()).unwrap_or(false),
    };
    let hlc = match value.get("h").and_then(|h| h.as_str()) {
        Some(hlc) if sync_db::hlc_parts(hlc).is_some() => Some(hlc.to_string()),
        _ => match (
            value.get("w").and_then(|w| w.as_i64()),
            value.get("c").and_then(|c| c.as_u64()),
        ) {
            // 旧格式只有两段：用当前设备段重拼（设备轮换的并列风险只存在于旧标记）。
            (Some(wall), Some(counter)) => {
                Some(format!("{wall:013}-{:04x}-{device}", counter as u32))
            }
            _ => None,
        },
    };
    Ok(Some(PendingPin { pinned, hlc }))
}

/// 已存分支属性里 pinned 的有效值（对这个分支生效的设置里 HLC 最大的一条；
/// `at` 指向的消息不存在时跳过）。没有记录返回 `None`。
fn effective_stored_pinned(conn: &Connection, sid: &str, session_id: i64) -> Result<Option<bool>> {
    Ok(effective_stored_pinned_with_hlc(conn, sid, session_id)?.map(|(_, value)| value))
}

/// 同 [`effective_stored_pinned`]，但连有效记录的 HLC 一起返回（供用户动作时间
/// 与远端决定时间的先后判定）。
fn effective_stored_pinned_with_hlc(
    conn: &Connection,
    sid: &str,
    session_id: i64,
) -> Result<Option<(String, bool)>> {
    let prefix = format!("{sid}|");
    let mut best: Option<(String, bool)> = None;
    for (key, row) in db::state_scan(conn, scope::ATTR, &prefix)? {
        let Some((at, field)) = key[prefix.len()..].split_once('|') else {
            continue;
        };
        if field != "pinned" {
            continue;
        }
        if !at.is_empty() && map::message_of(conn, session_id, at)?.is_none() {
            continue;
        }
        // 与 apply_effective 的 target.set 语义一致：非布尔记录参与 HLC 竞争，
        // 布尔化取 false。
        let value = row
            .value
            .as_deref()
            .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok())
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if best.as_ref().is_none_or(|(hlc, _)| row.hlc > *hlc) {
            best = Some((row.hlc.clone(), value));
        }
    }
    Ok(best)
}

/// 合入远端内容之后重算一个会话的属性：先把本机没登记过的改动记下（参与同步的会话
/// 同时发出去），再按各设置的 HLC 取值写回。返回会话的属性是否有变化。
pub fn refresh_attrs(conn: &Connection, s: &Settings, session_id: i64) -> Result<bool> {
    let Some(session) = map::session_map(conn, session_id)? else {
        return Ok(false);
    };
    let publish = eligible(conn, s, &session.channel, &session.chat_id)?;
    // 合入后的重算不消费置顶标记（会话此时可能正忙、新消息未映射）：标记还在时
    // pinned 整体跳过，留给消息扫描。基线修复改写了本机 pinned 时也算可见变化
    // （返回给调用方驱动侧栏刷新）。
    let (_queued, repaired_from_baseline) =
        publish_attrs(conn, &s.device, &session, publish, false)?;
    let Some(session) = map::session_map(conn, session_id)? else {
        return Ok(false);
    };
    let changed = apply_effective(conn, &session)?;
    Ok(changed || repaired_from_baseline)
}

/// 按「对这个分支生效的设置里 HLC 最大的」重算会话的属性并写回本机。返回是否有变化。
/// 调用前应先为这个会话登记本机的改动（[`publish_attrs`]），否则它们会被当成旧值盖掉。
pub fn apply_effective(conn: &Connection, session: &SessionMap) -> Result<bool> {
    let mut best: [Option<(String, serde_json::Value)>; FIELDS.len()] = [None, None, None, None];
    let prefix = format!("{}|", session.sid);
    for (key, row) in db::state_scan(conn, scope::ATTR, &prefix)? {
        let mut parts = key[prefix.len()..].splitn(2, '|');
        let (Some(at), Some(field)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(slot) = FIELDS.iter().position(|f| *f == field) else {
            continue;
        };
        if !at.is_empty() && map::message_of(conn, session.session_id, at)?.is_none() {
            continue;
        }
        let Some(value) = row
            .value
            .as_deref()
            .and_then(|v| serde_json::from_str(v).ok())
        else {
            continue;
        };
        // 升级前已登记的非法对象也不能胜出，更不能被折叠为显式清除。
        if field == "goal" && !check_attr(field, &value) {
            continue;
        }
        if best[slot].as_ref().is_none_or(|(hlc, _)| row.hlc > *hlc) {
            best[slot] = Some((row.hlc, value));
        }
    }
    // 置顶待登记标记还在（消息扫描尚未消费）：pinned 不按已存记录重算——那会把用户
    // 刚置顶的本机状态改回去，再把快照写成「已发布」而其实从未发出。本机值与快照的
    // pinned 都维持原样，留给消息扫描按这个分支真正的末条登记。
    let pin_marker_pending = sync_db::kv_get(
        conn,
        &rclaw_store::session::session_pin_pending_key(&session.channel, &session.chat_id),
    )?
    .is_some();
    let current = local_attrs(conn, &session.channel, &session.chat_id)?;
    let mut target = current.clone();
    for (slot, field) in FIELDS.iter().enumerate() {
        if *field == "pinned" && pin_marker_pending {
            continue;
        }
        if let Some((_, value)) = &best[slot] {
            target.set(field, value);
        }
    }
    let changed = target != current;
    if changed {
        for field in FIELDS {
            if target.get(field) != current.get(field) {
                write_local_attr(conn, &session.channel, &session.chat_id, field, &target)?;
            }
        }
    }
    let published = published_attrs(session);
    let snapshot_changed = if pin_marker_pending {
        // 快照的 pinned 维持原样，只看其余三个字段有没有推进。
        ["title", "archived", "goal"]
            .iter()
            .any(|field| target.get(field) != published.get(field))
    } else {
        published != target
    };
    if snapshot_changed {
        // 写回的值记成「已发布」：它来自别的设备，不再回声。
        if pin_marker_pending {
            store_published_except_pinned(conn, session, &target)?;
        } else {
            store_published(conn, session.session_id, &target)?;
        }
    }
    Ok(changed)
}

// ---------------------------------------------------------------------------
// 引擎一轮的发布扫描
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct ScanReport {
    /// 排进待发队列的 op 数。
    pub queued: usize,
    /// 有会话因为正忙被跳过：turn 结束后要再扫一次。
    pub skipped_busy: bool,
    /// 属性重算（[`reconcile_stored_attrs`]）改写了本机会话的可见状态（如把旧客户端
    /// 存下的 pinned 补应用上）：会话列表要刷新，引擎要发 `SyncEvent::Sessions`。
    pub list_changed: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ScanCursor {
    /// 消息行 id 不大于它的都扫过了。
    #[serde(default)]
    max_id: i64,
}

/// 让下一次扫描从头来（范围、通道名单、「仅本机」标记变了之后）。
pub fn reset_cursor(conn: &Connection) -> Result<()> {
    Ok(sync_db::kv_del(conn, KV_SCAN)?)
}

fn max_message_id(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(id), 0) FROM message", [], |row| {
            row.get(0)
        })?,
    )
}

/// 扫描新增消息、还没有身份的空会话及待处理的置顶变更。
fn candidates(conn: &Connection, s: &Settings, from: i64) -> Result<Vec<(i64, String, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT s.id, s.channel, s.chat_id FROM session s WHERE EXISTS \
         (SELECT 1 FROM message m WHERE m.session_id = s.id AND m.id > ?1) \
         OR (NOT EXISTS (SELECT 1 FROM message m WHERE m.session_id=s.id) AND \
             NOT EXISTS (SELECT 1 FROM sync_session ss WHERE ss.session_id=s.id AND ss.sealed<>2)) \
         OR EXISTS (SELECT 1 FROM kv WHERE key = 'session-pin-pending/' || s.channel || '/' || s.chat_id) \
         ORDER BY s.id",
    )?;
    let rows = stmt.query_map(params![from], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (session_id, channel, chat_id) = row?;
        if eligible(conn, s, &channel, &chat_id)? {
            out.push((session_id, channel, chat_id));
        }
    }
    Ok(out)
}

/// 两轮之间那次本机变更检查的结果。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LocalCheck {
    /// 消息表现在的最大行 id（下次检查时传回来）。
    pub max_id: i64,
    /// 有新消息行等着发布，它所在的会话现在不忙：该来一轮了。
    pub ready: bool,
    /// 有新消息行所在的会话正忙（turn 还没结束）：下次检查要再看一遍。
    pub busy: bool,
}

/// 这个会话有没有发布扫描还没碰过的消息行。因为出现了不认识的形态而暂停发布的会话
/// 不算：它的尾巴要等升级之后才发得出去。
fn has_unscanned(conn: &Connection, session_id: i64) -> Result<bool> {
    let unmapped: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM message WHERE session_id = ?1 AND id > COALESCE( \
           (SELECT MAX(message_id) FROM sync_msg WHERE session_id = ?1), 0))",
        params![session_id],
        |row| row.get(0),
    )?;
    Ok(unmapped && db::state_get(conn, map::SCOPE_PUB_HALT, &session_id.to_string())?.is_none())
}

/// 带置顶待登记标记、且参与同步的会话（`(会话行 id, 通道, 会话键)`）。先按索引
/// 范围读出标记键（通常为空或极少），再按会话联合唯一键点查定位——空闲轮询不
/// 遍历 session 表（写成 JOIN 会让 SQLite 选 `SCAN s` 作驱动表）。
fn marker_candidates(conn: &Connection, s: &Settings) -> Result<Vec<(i64, String, String)>> {
    let mut upper = PIN_MARKER_PREFIX.to_string();
    upper.pop();
    upper.push('0');
    let mut stmt =
        conn.prepare_cached("SELECT key FROM kv WHERE key >= ?1 AND key < ?2 ORDER BY key")?;
    let rows = stmt.query_map(params![PIN_MARKER_PREFIX, upper], |row| {
        row.get::<_, String>(0)
    })?;
    let keys: Vec<String> = rows.collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for key in keys {
        // `<前缀><channel>/<chat_id>`：channel 不含 `/`，首个分隔符即边界
        // （chat_id 自身可以含 `/`）。
        let Some((channel, chat_id)) = key
            .strip_prefix(PIN_MARKER_PREFIX)
            .and_then(|rest| rest.split_once('/'))
        else {
            continue;
        };
        let session_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                params![channel, chat_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(session_id) = session_id else {
            continue;
        };
        if eligible(conn, s, channel, chat_id)? {
            out.push((session_id, channel.to_string(), chat_id.to_string()));
        }
    }
    Ok(out)
}

/// 两轮之间的本机变更检查（§7.1）：有没有等着发布的新消息行。`seen` 是上次检查时消息表
/// 的最大行 id，`recheck` 是上次有没有会话因为正忙被搁下——都没变的时候，成本就是一条
/// `SELECT MAX(id)` 加一条「有没有置顶待登记标记」。属性的变化不在这里看（宿主改属性
/// 时会直接通知引擎）。
pub fn check_local(ctx: &Ctx, s: &Settings, seen: i64, recheck: bool) -> Result<LocalCheck> {
    let (max_id, pending) = db::read(ctx.db(), |conn| {
        let max_now = max_message_id(conn)?;
        if !s.scopes.sessions {
            return Ok((max_now, Vec::new()));
        }
        // 消息游标没动、也没有忙碌会话要复查：只剩置顶待登记标记可能带来待办。
        // 直接按标记键定位（标记通常为空或极少），不枚举会话表——不可同步会话的
        // 标记按设计保留，不能让它把空闲轮询变成每 5 秒一次全表扫描。
        if max_now == seen && !recheck {
            let mut pending = Vec::new();
            for (session_id, channel, chat_id) in marker_candidates(conn, s)? {
                // 映射暂停的会话：tip 停在暂停点之前，标记消费不了：不因标记轮询
                // 它（暂停恢复走完整扫描的恢复路径）。
                if !map::mapping_halted(conn, session_id)? {
                    pending.push((session_id, channel, chat_id));
                }
            }
            return Ok((max_now, pending));
        }
        // 游标之后有新行的会话里，只有真的还有行没扫过的才算：游标会因为别的会话正忙而
        // 停在原地，已经扫过的会话不该每次检查都再触发一轮。带置顶待登记标记的会话
        // 同样算待办——忙碌期间标记被保留，会话空下来后要主动重扫来消费它。
        let cursor: ScanCursor = db::kv_json(conn, KV_SCAN)?.unwrap_or_default();
        let mut pending = Vec::new();
        // candidates 已按 eligible 过滤（结构性 / 暂时不可同步的会话都不在列）：
        // 带标记的暂时不可同步会话不会进入这里的轮询。
        for (session_id, channel, chat_id) in candidates(conn, s, cursor.max_id)? {
            // 映射暂停的会话：tip 停在暂停点之前，标记消费不了：不因标记轮询它（暂停
            // 恢复走完整扫描的恢复路径）；有未映射行时仍算待办（既有行为）。
            let pin_pending = sync_db::kv_get(
                conn,
                &rclaw_store::session::session_pin_pending_key(&channel, &chat_id),
            )?
            .is_some()
                && !map::mapping_halted(conn, session_id)?;
            if has_unscanned(conn, session_id)? || pin_pending {
                pending.push((session_id, channel, chat_id));
            }
        }
        Ok((max_now, pending))
    })?;
    let mut check = LocalCheck {
        max_id,
        ..LocalCheck::default()
    };
    for (_, channel, chat_id) in pending {
        if ctx.gate.is_busy(&channel, &chat_id) {
            check.busy = true;
        } else {
            check.ready = true;
        }
    }
    Ok(check)
}

/// 置顶待登记标记的键前缀（与 `rclaw_store::session::session_pin_pending_key` 同一规则）。
const PIN_MARKER_PREFIX: &str = "session-pin-pending/";

/// 清掉不参与同步的内部会话上的置顶待登记标记（群成员会话等）。这些
/// 会话永远不会发布。其余不合格（会话或私聊同步范围关闭、通道移出名单、
/// 「仅本机」）都是**暂时**状态——标记必须保留：属性扫描会因它跳过 pinned，重开
/// 范围后由受守卫保护的消息扫描按真正的末条消费；删掉它反而会把置顶当普通本地
/// 改动登记到旧 tip、误作用到同线程的其他分支。先读后写：没有标记时不开写事务。
fn drop_ineligible_pin_markers(ctx: &Ctx) -> Result<()> {
    let mut upper = PIN_MARKER_PREFIX.to_string();
    upper.pop();
    upper.push('0');
    // 读阶段就筛出内部会话的待删键；没有待删键就不开写事务
    // （暂时不合格的标记会长期保留，不能让清理每轮都去争写锁）。
    let keys: Vec<String> = db::read(ctx.db(), |conn| {
        let mut stmt = conn.prepare_cached("SELECT key FROM kv WHERE key >= ?1 AND key < ?2")?;
        let rows = stmt.query_map(params![PIN_MARKER_PREFIX, upper], |row| row.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            let key: String = row?;
            let Some((channel, chat_id)) = key[PIN_MARKER_PREFIX.len()..].split_once('/') else {
                continue;
            };
            if crate::merge::is_internal_chat(channel, chat_id) {
                out.push(key);
            }
        }
        Ok(out)
    })?;
    if keys.is_empty() {
        return Ok(());
    }
    db::write(ctx.db(), |conn| {
        for key in &keys {
            sync_db::kv_del(conn, key)?;
        }
        Ok(())
    })
}

/// 扫描会话：新消息行与属性变化。`full` 为真时所有会话都过一遍（启动、范围变化、导入过
/// 会话包之后）：此前只分配了身份的会话也排进队列。
pub fn scan_sessions(ctx: &Ctx, s: &Settings, full: bool) -> Result<ScanReport> {
    let mut report = ScanReport::default();
    drop_ineligible_pin_markers(ctx)?;
    if !s.scopes.sessions {
        return Ok(report);
    }
    let (cursor, max_now, candidates, marker_chats, halted_ids) = db::read(ctx.db(), |conn| {
        let cursor: ScanCursor = db::kv_json(conn, KV_SCAN)?.unwrap_or_default();
        let max_now = max_message_id(conn)?;
        // 增量扫描只看游标之后有新行的会话。
        let from = if full { 0 } else { cursor.max_id };
        // 带置顶待登记标记的会话（完整会话键集合）：消费它需要占住会话（见循环内）。
        let mut upper = PIN_MARKER_PREFIX.to_string();
        upper.pop();
        upper.push('0');
        let mut stmt = conn.prepare_cached("SELECT key FROM kv WHERE key >= ?1 AND key < ?2")?;
        let rows = stmt.query_map(params![PIN_MARKER_PREFIX, upper], |row| {
            row.get::<_, String>(0)
        })?;
        let mut marker_chats = std::collections::HashSet::new();
        for row in rows {
            let key = row?;
            // 完整会话键（channel/chat_id）：不同通道的同 ID 会话互不影响。
            if let Some(rest) = key.strip_prefix(PIN_MARKER_PREFIX) {
                marker_chats.insert(rest.to_string());
            }
        }
        // 映射被暂停的会话：tip 停在暂停点之前，标记消费不了；增量扫描跳过（免得
        // 每轮重复占守卫、开写事务重写同一条 pub-halt），由全量扫描重试映射。
        let mut halted_stmt =
            conn.prepare_cached("SELECT key FROM sync_state WHERE scope = 'pub-halt'")?;
        let halt_rows = halted_stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut halted_ids = std::collections::HashSet::new();
        for row in halt_rows {
            // 键是会话行 id 的十进制文本（写入侧 to_string）；坏键跳过。
            if let Ok(session_id) = row?.parse::<i64>() {
                halted_ids.insert(session_id);
            }
        }
        Ok((
            cursor,
            max_now,
            candidates(conn, s, from)?,
            marker_chats,
            halted_ids,
        ))
    })?;
    for (session_id, channel, chat_id) in candidates {
        if !full && halted_ids.contains(&session_id) {
            // 只有标记把暂停会话选进候选（has_unscanned 对暂停会话恒 false）：增量
            // 跳过，全量扫描重试映射并消费。
            continue;
        }
        if ctx.gate.is_busy(&channel, &chat_id) {
            report.skipped_busy = true;
            continue;
        }
        // 会话有置顶待登记标记时占住它（合入同一道互斥）：映射与标记消费期间，运行时
        // 不能在这个会话上启动会改历史的 turn——否则新消息会在消费之后落库，标记被发
        // 到旧 tip、误作用到共享那条旧末条的其他分支。取不到守卫（turn 正在跑 / 运行时
        // 维护中）视为正忙：保留标记，本会话空下来后重扫。没有标记的会话没有分支作用
        // 域的操作要消费，与 v2.8.46 一致不加守卫（守卫横跨写锁等待会拖长 turn 的重投）。
        let _merge_guard = if marker_chats.contains(&format!("{channel}/{chat_id}")) {
            match ctx.gate.begin_merge(&channel, &chat_id) {
                Some(guard) => Some(guard),
                None => {
                    report.skipped_busy = true;
                    continue;
                }
            }
        } else {
            None
        };
        let outcome = db::write(ctx.db(), |tx| {
            scan_session(tx, s, session_id, _merge_guard.is_some())
        })?;
        report.queued += outcome.queued;
        report.list_changed |= outcome.repaired_pinned;
    }
    if !report.skipped_busy && (full || max_now != cursor.max_id) {
        db::write(ctx.db(), |tx| {
            db::kv_put_json(tx, KV_SCAN, &ScanCursor { max_id: max_now })
        })?;
    }
    let (queued, repaired) = scan_attrs(ctx, s)?;
    report.queued += queued;
    report.list_changed |= repaired;
    if full {
        report.list_changed |= reconcile_stored_attrs(ctx, s)?;
    }
    Ok(report)
}

/// 启动 / 全量扫描时的一次性属性重算：旧版本会把「升级后才认识」的字段（例如新增
/// 的 `pinned`）按未知字段原样记进 sync_state 并确认掉，升级后没有任何新事件时这些
/// 值一直悬着不生效。这里对存有任何分支属性的已映射会话按现有 HLC 规则重算一次
/// （[`refresh_attrs`]：先发布本地差异、再按 HLC 应用已存值），旧客户端接收、本机
/// 升级后即可生效，且应用结果记为「已发布」不会回声。本地差异的发布已由
/// [`scan_attrs`] 处理过。返回是否有会话的可见属性被改写。
/// 单个会话的属性重算（范围检查 + 按 HLC 应用）。批次失败时逐会话隔离重试用。
fn reconcile_one_session(tx: &Connection, s: &Settings, session_id: i64) -> Result<bool> {
    let Some(session) = map::session_map(tx, session_id)? else {
        return Ok(false);
    };
    // 已移出同步范围（会话同步关了 / 通道被移出名单）的会话不再应用旧属性：
    // 与合入路径的 thread_out_of_scope 同一规则——本地映射直接知道通道，
    // 不必经远端开头信息（open_info）绕一圈。
    if !s.scopes.sessions || !s.channels.contains(&session.channel) {
        return Ok(false);
    }
    refresh_attrs(tx, s, session.session_id)
}

fn reconcile_stored_attrs(ctx: &Ctx, s: &Settings) -> Result<bool> {
    let session_ids: Vec<i64> = db::read(ctx.db(), |conn| {
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT y.session_id FROM sync_state st JOIN sync_session y \
             ON y.sid = substr(st.key, 1, instr(st.key, '|') - 1) \
             WHERE st.scope = ?1 AND y.sealed != ?2",
        )?;
        let rows = stmt.query_map(params![scope::ATTR, SEAL_LOCAL], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    })?;
    // 分批提交（每批一个短事务）：写锁时间不随会话量增长，与 turn 写入的互斥
    // 有界。某批失败时逐会话隔离重试（坏会话只影响自己），后续健康批次照常处理；
    // 仍失败的会话记日志留给下一次全量扫描（按同一 HLC 规则重试），已提交的变更
    // 始终累计进返回值——侧栏刷新不漏发。
    const RECONCILE_BATCH: usize = 200;
    let mut changed = false;
    for batch in session_ids.chunks(RECONCILE_BATCH) {
        let batch_result = db::write(ctx.db(), |tx| {
            let mut changed = false;
            for session_id in batch {
                changed |= reconcile_one_session(tx, s, *session_id)?;
            }
            Ok(changed)
        });
        match batch_result {
            Ok(batch_changed) => changed |= batch_changed,
            Err(batch_error) => {
                tracing::warn!(%batch_error, "属性重算批次失败，改为逐会话隔离重试");
                for session_id in batch {
                    match db::write(ctx.db(), |tx| reconcile_one_session(tx, s, *session_id)) {
                        Ok(session_changed) => changed |= session_changed,
                        Err(error) => {
                            tracing::warn!(
                                session_id,
                                %error,
                                "属性重算跳过该会话（下次全量扫描按同一 HLC 规则重试）"
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(changed)
}

/// 属性扫描的读阶段：返回「当前值与上次发布不同」的会话行 id 列表（单条查询，
/// 不开写事务）。带「置顶待登记标记 + 映射暂停」的会话也在列——pinned 差异在行内
/// 屏蔽（暂缓到映射恢复后的消息扫描），title / goal / archived 照常比较。
fn scan_attrs_pending(ctx: &Ctx, s: &Settings) -> Result<Vec<i64>> {
    db::read(ctx.db(), |conn| {
        let mut stmt = conn.prepare_cached(
            "SELECT y.session_id, s.channel, s.chat_id, y.published, s.archived_at IS NOT NULL, \
               (SELECT value FROM kv WHERE key = 'session-title/' || s.channel || '/' || s.chat_id), \
               (SELECT value FROM kv WHERE key = 'session-goal/' || s.channel || '/' || s.chat_id), \
               (SELECT value FROM kv WHERE key = 'session-pin/' || s.channel || '/' || s.chat_id), \
               EXISTS (SELECT 1 FROM kv WHERE key = 'session-pin-pending/' || s.channel || '/' || s.chat_id), \
               EXISTS (SELECT 1 FROM sync_state WHERE scope = 'pub-halt' \
                       AND key = CAST(y.session_id AS TEXT)) \
             FROM sync_session y JOIN session s ON s.id = y.session_id WHERE y.sealed != ?1",
        )?;
        let rows = stmt.query_map(params![SEAL_LOCAL], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, bool>(8)?,
                row.get::<_, bool>(9)?,
            ))
        })?;
        let mut changed = Vec::new();
        for row in rows {
            let (
                session_id,
                channel,
                chat_id,
                published,
                archived,
                title,
                goal,
                pin,
                pin_marker,
                halted,
            ) = row?;
            let published: Attrs = published
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();
            let mut current = Attrs {
                title: title
                    .and_then(|raw| serde_json::from_str::<String>(&raw).ok())
                    .and_then(|title| portable::clean_title(&title)),
                archived,
                goal: local_goal(goal, || Ok(published.goal.clone()))?,
                pinned: pin
                    .and_then(|raw| serde_json::from_str::<bool>(&raw).ok())
                    .unwrap_or(false),
            };
            // 「置顶待登记标记 + 映射暂停」：pinned 差异本轮暂缓（消息扫描恢复后按
            // 真正的末条登记），title / goal / archived 照常比较发布。
            if pin_marker && halted {
                current.pinned = published.pinned;
            }
            if current != published && eligible(conn, s, &channel, &chat_id)? {
                changed.push(session_id);
            }
        }
        Ok(changed)
    })
}

/// 属性扫描：一条查询读出所有已发布会话的当前值，只有与上次发布不同的才开事务登记。
/// 带「置顶待登记标记 + 映射暂停」的会话也在列——pinned 差异在行内屏蔽（暂缓到映射
/// 恢复后的消息扫描），title / goal / archived 照常比较发布。
fn scan_attrs(ctx: &Ctx, s: &Settings) -> Result<(usize, bool)> {
    let changed = scan_attrs_pending(ctx, s)?;
    let mut queued = 0usize;
    let mut repaired = false;
    for session_id in changed {
        // 属性扫描不消费置顶标记（会话可能正忙、新消息未映射）：标记还在时 pinned
        // 整体跳过，留给同一轮或下一轮的消息扫描。
        let (enqueued, repaired_session) =
            db::write(ctx.db(), |tx| match map::session_map(tx, session_id)? {
                Some(session) => publish_attrs(tx, &s.device, &session, true, false),
                None => Ok((0, false)),
            })?;
        queued += enqueued;
        repaired |= repaired_session;
    }
    Ok((queued, repaired))
}

/// 本机的 `device.hello`：名字、平台、版本与上次发出的不同就再发一条。
pub fn publish_hello(
    ctx: &Ctx,
    s: &Settings,
    platform: &str,
    version: &str,
    replaces: Option<&str>,
) -> Result<bool> {
    db::write(ctx.db(), |tx| put_hello(tx, s, platform, version, replaces))
}

/// [`publish_hello`] 在调用方的写事务里执行的那一半。
pub fn put_hello(
    conn: &Connection,
    s: &Settings,
    platform: &str,
    version: &str,
    replaces: Option<&str>,
) -> Result<bool> {
    let wanted = DeviceInfo {
        name: s.device_name.clone(),
        platform: platform.to_string(),
        version: version.to_string(),
        replaces: replaces.map(str::to_string),
    };
    let current = db::device_info(conn, &s.device)?;
    if current.as_ref().is_some_and(|current| {
        current.name == wanted.name
            && current.platform == wanted.platform
            && current.version == wanted.version
            && (wanted.replaces.is_none() || current.replaces == wanted.replaces)
    }) {
        return Ok(false);
    }
    let replaces = wanted
        .replaces
        .clone()
        .or_else(|| current.and_then(|current| current.replaces));
    let hlc = map::enqueue(
        conn,
        &s.device,
        None,
        &Op::DeviceHello {
            name: wanted.name.clone(),
            platform: wanted.platform.clone(),
            version: wanted.version.clone(),
            replaces: replaces.clone(),
        },
    )?;
    db::state_put_json(
        conn,
        scope::DEVICE,
        &s.device,
        &hlc,
        &DeviceInfo { replaces, ..wanted },
    )?;
    Ok(true)
}

/// 会话被同步改动后通知宿主用的键。
pub fn chat_key(channel: &str, chat_id: &str) -> ChatKey {
    ChatKey {
        channel: channel.to_string(),
        chat_id: chat_id.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rclaw_core::{Message, Role};

    fn setup() -> (tempfile::TempDir, Ctx, Settings) {
        let (guard, ctx) = crate::testing::ctx();
        let settings = crate::testing::settings(&ctx);
        (guard, ctx, settings)
    }

    fn ops(ctx: &Ctx) -> Vec<serde_json::Value> {
        db::read(ctx.db(), |conn| {
            let mut stmt = conn.prepare("SELECT op FROM sync_outbox ORDER BY id")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(serde_json::from_str(&row?).unwrap());
            }
            Ok(out)
        })
        .unwrap()
    }

    #[test]
    fn synced_goal_edit_preserves_local_pause_until_replacement() {
        let (_guard, ctx, _) = setup();
        let journal = ctx.env.sessions.journal();
        let sync = |created_at: i64, objective: &str| {
            db::write(ctx.db(), |tx| {
                let goal = serde_json::json!({ "objective": objective, "created_at": created_at });
                let attrs = Attrs {
                    goal: Some(goal),
                    ..Attrs::default()
                };
                write_local_attr(tx, "desktop", "c1", "goal", &attrs)
            })
            .unwrap();
            journal.session_goal("desktop", "c1").unwrap().unwrap()
        };
        let first = sync(42, "原目标");
        let paused = journal
            .update_session_goal(
                "desktop",
                "c1",
                &first,
                rclaw_store::session::GoalAction::Pause,
            )
            .unwrap()
            .unwrap();
        let edited = sync(42, "远端修改");
        assert_eq!(edited.objective, "远端修改");
        assert_eq!(edited.paused_at, paused.paused_at);
        assert!(edited.generation > paused.generation);
        assert!(sync(43, "替换目标").paused_at.is_none());
    }

    #[test]
    fn scans_only_eligible_sessions_and_is_idle_when_nothing_changed() {
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        sessions
            .append("desktop", "bot-x", &Message::plain(Role::User, "内部"))
            .unwrap();
        sessions
            .append("weixin", "u1", &Message::plain(Role::User, "别的通道"))
            .unwrap();
        let report = scan_sessions(&ctx, &s, false).unwrap();
        assert_eq!(report.queued, 2, "session.open + msg");
        assert!(!report.skipped_busy);
        // 没有新内容：不再排队。
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 0);
        // 新消息只扫到它所在的会话。
        sessions
            .append("desktop", "c1", &Message::plain(Role::Assistant, "二"))
            .unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        let kinds: Vec<String> = ops(&ctx)
            .iter()
            .map(|op| op["t"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["session.open", "msg", "msg"]);
    }

    #[test]
    fn local_only_sessions_are_not_published() {
        let (_g, ctx, s) = setup();
        ctx.env
            .sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        db::write(ctx.db(), |tx| {
            Ok(sync_db::kv_put(
                tx,
                &db::local_only_key("desktop", "c1"),
                "true",
            )?)
        })
        .unwrap();
        assert_eq!(scan_sessions(&ctx, &s, true).unwrap().queued, 0);
    }

    #[test]
    fn attribute_changes_become_session_set_once() {
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        sessions
            .set_session_title("desktop", "c1", "行程规划")
            .unwrap();
        sessions.set_archived("desktop", "c1", true).unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 2);
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 0);
        let sets: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set")
            .collect();
        assert_eq!(sets.len(), 2);
        assert_eq!(sets[0]["field"], "title");
        assert_eq!(sets[0]["value"], "行程规划");
        assert!(sets[0]["at"].is_string(), "at 是设置时的分支末条");
        assert_eq!(sets[1]["field"], "archived");
        assert_eq!(sets[1]["value"], true);
    }

    #[test]
    fn reconcile_skips_sessions_out_of_sync_scope() {
        // 旧客户端在通道还参与同步时记下的 pinned；之后通道被移出名单。升级重算
        // 不得把旧属性应用到范围外的会话（与合入路径同一资格判定）。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let later = "9999999999999-0000-ffffffffffffffff";
        db::write(ctx.db(), |tx| {
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                later,
                &serde_json::json!(true),
            )?;
            Ok(())
        })
        .unwrap();
        let mut out_of_scope = s.clone();
        out_of_scope.channels.clear();
        scan_sessions(&ctx, &out_of_scope, true).unwrap();
        assert!(
            !sessions.session_pin("desktop", "c1").unwrap(),
            "范围外会话不应用旧属性"
        );
        // 名单恢复后（升级后的下一次全量扫描）才应用。
        scan_sessions(&ctx, &s, true).unwrap();
        assert!(sessions.session_pin("desktop", "c1").unwrap());
    }

    #[test]
    fn reconcile_applies_attrs_recorded_by_older_clients() {
        // 旧版本把不认识的字段（升级后新增的 pinned）按未知字段记进 sync_state 但
        // 从不应用；升级后的第一次全量扫描把它按 HLC 规则应用上，且不回声。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let later = "9999999999999-0000-ffffffffffffffff";
        db::write(ctx.db(), |tx| {
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                later,
                &serde_json::json!(true),
            )?;
            Ok(())
        })
        .unwrap();
        assert!(!sessions.session_pin("desktop", "c1").unwrap());
        scan_sessions(&ctx, &s, true).unwrap();
        assert!(
            sessions.session_pin("desktop", "c1").unwrap(),
            "全量扫描应应用旧客户端存下的 pinned"
        );
        // 应用的值已记为「已发布」：后续扫描不再当本地改动发出去。
        let before = ops(&ctx).len();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 0);
        assert_eq!(ops(&ctx).len(), before);
    }

    #[test]
    fn baseline_repair_applies_remote_pin_without_echo() {
        // 旧版快照缺 pinned 键 + 已存远端置顶（旧版在职期间收到、未应用）：升级
        // 基线修复把本机 kv 纠正为 true（远端决定）、无条件补齐快照基线（缺键不
        // 补会每次扫描重走修复）；它是远端决定不是本机改动——不发任何
        // session.set，但作为可见变化发列表刷新。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        // 模拟降级窗口：远端置顶（HLC 更新）+ 旧版重写快照（JSON 缺 pinned 键，
        // 只剩 title/archived/goal）。
        let later = "9999999999999-0000-ffffffffffffffff";
        db::write(ctx.db(), |tx| {
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                later,
                &serde_json::json!(true),
            )?;
            tx.execute(
                "UPDATE sync_session SET published = ?2 WHERE session_id = ?1",
                params![
                    session.session_id,
                    r#"{"title":null,"archived":false,"goal":null}"#
                ],
            )?;
            Ok(())
        })
        .unwrap();
        let before = ops(&ctx).len();
        let report = scan_sessions(&ctx, &s, true).unwrap();
        assert!(
            sessions.session_pin("desktop", "c1").unwrap(),
            "远端置顶应纠正到本机"
        );
        assert_eq!(ops(&ctx).len(), before, "纠正不发任何 session.set");
        assert!(report.list_changed, "纠正是可见变化，发列表刷新");
        // 本机无标记、快照已补基线：重复扫描零入队（不回声）。
        assert_eq!(scan_sessions(&ctx, &s, true).unwrap().queued, 0);
    }

    #[test]
    fn explicit_pin_records_branch_scoped_and_enqueues_once() {
        // r10：显式置顶的本地记录与入队 op 同一作用域（at = 当前分支末条，不写
        // 全局——否则同线程的其他分支也会被置顶）；普通快照下一次显式置顶恰好
        // 入队一条，快照立即落库（重复扫描/全量扫描不重复发）。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        // 本地记录的作用域 = 分支（at 非空），key 形如 `{sid}|{tip}|pinned`。
        let tip = session.tip.clone().unwrap();
        let scoped = db::read(ctx.db(), |conn| {
            Ok(
                db::state_scan(conn, scope::ATTR, &format!("{}|", session.sid))?
                    .into_iter()
                    .any(|(key, _)| key.ends_with(&format!("|{tip}|pinned"))),
            )
        })
        .unwrap();
        assert!(scoped, "本地记录应挂在当前分支上（at = tip）");
        // 快照已落库：重复扫描与全量扫描都不重复发。
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 0);
        assert_eq!(scan_sessions(&ctx, &s, true).unwrap().queued, 0);
    }

    #[test]
    fn net_zero_pin_fluctuation_drops_marker_without_stale_op() {
        // r10：两次扫描之间置顶又取消（净零）——标记丢弃、不入队；随后远端发来
        // 新置顶，refresh_attrs 不会被残留标记的新 HLC 覆盖。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", false, Some(row_id))
            .unwrap();
        // 显式动作（带 HLC）即便净零也要发布：否则更早发生、稍后到达的远端
        // 相反决定会盖掉用户这次更晚的动作。发布的是最后状态（取消）。
        assert_eq!(
            scan_sessions(&ctx, &s, false).unwrap().queued,
            1,
            "最后一次显式动作照常发布"
        );
        // 远端新置顶：正常应用（不被残留标记覆盖）。
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let later = "9999999999999-0000-ffffffffffffffff";
        db::write(ctx.db(), |tx| {
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                later,
                &serde_json::json!(true),
            )
        })
        .unwrap();
        db::write(ctx.db(), |tx| {
            refresh_attrs(tx, &s, session.session_id).map(|_| ())
        })
        .unwrap();
        assert!(
            sessions.session_pin("desktop", "c1").unwrap(),
            "远端新置顶应生效（不被残留标记覆盖）"
        );
        // 扫描入队的「最后一次显式动作（取消）」仍在队列里；应用远端决定本身不再
        // 新增任何 pinned 操作。
        let sets: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(sets.len(), 1, "只有扫描那一条显式取消: {sets:?}");
        assert_eq!(sets[0]["value"], false);
    }

    #[test]
    fn pin_without_new_messages_is_still_scanned() {
        // r10：置顶本身不产生新消息——有标记的会话也要进扫描候选（否则标记要等
        // 下一条消息才被消费）。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        // 无新消息的增量扫描也要消费标记并入队。
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        let sets: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0]["value"], true);
    }

    /// 会话的置顶待登记标记是否还在（只读）。
    fn pin_marker_exists(ctx: &Ctx, channel: &str, chat_id: &str) -> bool {
        let key = rclaw_store::session::session_pin_pending_key(channel, chat_id);
        db::read(ctx.db(), |conn| Ok(sync_db::kv_get(conn, &key)?.is_some())).unwrap()
    }

    #[test]
    fn halted_marker_session_is_skipped_on_incremental_scan() {
        // 映射长期暂停的会话：增量扫描不重复占守卫、开写事务重写同一条 pub-halt
        // （每轮都来一次会与运行时争写锁）；全量扫描保留恢复路径。标记保留、本机
        // 置顶保留、零新增操作。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 追加未知 meta 行（写入 pub-halt）+ 置顶标记。
        db::write(ctx.db(), |tx| {
            raw::insert_raw_message(
                tx,
                session.session_id,
                "user",
                1,
                r#"{"role":"user","content":[]}"#,
                Some(r#"{"future":{}}"#),
                &[],
            )?;
            Ok(())
        })
        .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        // 增量：候选来自标记，但会话暂停 → 跳过。
        let report = scan_sessions(&ctx, &s, false).unwrap();
        assert_eq!(report.queued, 0);
        assert!(!report.skipped_busy);
        assert!(pin_marker_exists(&ctx, "desktop", "c1"));
        assert!(db::read(ctx.db(), |conn| {
            map::mapping_halted(conn, session.session_id)
        })
        .unwrap());
        // 全量：重试映射（仍是未知 meta，重新暂停），标记保留、不消费。
        scan_sessions(&ctx, &s, true).unwrap();
        assert!(pin_marker_exists(&ctx, "desktop", "c1"));
        assert!(sessions.session_pin("desktop", "c1").unwrap());
    }

    #[test]
    fn mapping_halt_defers_pin_marker_to_the_real_tip() {
        // 消息映射被暂停（新行带这个版本表达不了的 meta）时 tip 停在暂停点之前：
        // 按它登记置顶会误作用到共享那条旧末条的其他分支——标记保留；映射恢复后
        // 按真正的末条登记。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 追加两行：一行带未知 meta（暂停发布），一行正常（被暂停挡在后面）。
        db::write(ctx.db(), |tx| {
            raw::insert_raw_message(
                tx,
                session.session_id,
                "user",
                1,
                r#"{"role":"user","content":[]}"#,
                Some(r#"{"future":{}}"#),
                &[],
            )?;
            raw::insert_raw_message(
                tx,
                session.session_id,
                "user",
                2,
                r#"{"role":"user","content":[]}"#,
                None,
                &[],
            )?;
            Ok(())
        })
        .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        let before = ops(&ctx).len();
        scan_sessions(&ctx, &s, false).unwrap();
        assert!(
            pin_marker_exists(&ctx, "desktop", "c1"),
            "映射暂停期间标记保留"
        );
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .skip(before)
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert!(pin_ops.is_empty(), "暂停期间不登记置顶: {pin_ops:?}");
        // 暂停的行变得表达得了（现实里是升级到认得这种形态的版本后重启，首轮全量
        // 扫描重试映射）：标记按真正的末条消费。
        db::write(ctx.db(), |tx| {
            tx.execute(
                "UPDATE message SET meta = NULL WHERE session_id = ?1 AND meta IS NOT NULL",
                params![session.session_id],
            )?;
            Ok(())
        })
        .unwrap();
        // 增量扫描跳过暂停会话（r20-P2）：恢复走全量。
        let report = scan_sessions(&ctx, &s, false).unwrap();
        assert_eq!(report.queued, 0, "暂停会话增量跳过");
        assert!(pin_marker_exists(&ctx, "desktop", "c1"));
        scan_sessions(&ctx, &s, true).unwrap();
        let tip = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap()
            .tip
            .expect("映射恢复后应有末条");
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
        assert_eq!(
            pin_ops[0]["at"],
            serde_json::json!(tip),
            "登记在恢复后的真正末条上"
        );
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
    }

    #[test]
    fn halted_marker_session_still_publishes_title() {
        // 「置顶待登记标记 + 映射暂停」的会话：pinned 差异暂缓，但 title 等其他属性
        // 差异照常经属性扫描发布（不能整会话排除）。先确立暂停状态，再改属性——
        // 属性变化只能由属性扫描（而非消息扫描的 publish_attrs）处理。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        // 追加未知 meta 行并扫描：写入 pub-halt、确认会话已暂停。
        db::write(ctx.db(), |tx| {
            raw::insert_raw_message(
                tx,
                session.session_id,
                "user",
                1,
                r#"{"role":"user","content":[]}"#,
                Some(r#"{"future":{}}"#),
                &[],
            )?;
            Ok(())
        })
        .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        assert!(
            db::read(ctx.db(), |conn| map::mapping_halted(
                conn,
                session.session_id
            ))
            .unwrap(),
            "用例应先确立暂停状态"
        );
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 暂停确立后才改属性：重命名 + 置顶标记。
        sessions
            .set_session_title("desktop", "c1", "改名照发")
            .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        let before = ops(&ctx).len();
        // 消息扫描会因 pub-halt 跳过本会话（halted 候选在增量扫描中被跳过）：属性
        // 变化只能走属性扫描的行内屏蔽路径——这条扫描同时验证「跳过后属性扫描仍
        // 能发布 title、暂缓 pinned」。
        scan_sessions(&ctx, &s, false).unwrap();
        let sets: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .skip(before)
            .filter(|op| op["t"] == "session.set")
            .collect();
        let title_ops: Vec<_> = sets.iter().filter(|op| op["field"] == "title").collect();
        assert_eq!(title_ops.len(), 1, "title 差异照常发布: {sets:?}");
        assert_eq!(title_ops[0]["value"], "改名照发");
        let pin_ops: Vec<_> = sets.iter().filter(|op| op["field"] == "pinned").collect();
        assert!(pin_ops.is_empty(), "pinned 暂缓: {sets:?}");
        assert!(pin_marker_exists(&ctx, "desktop", "c1"));
    }

    #[test]
    fn net_zero_marker_lets_deferred_remote_unpin_apply() {
        // 已发布的置顶在两次扫描之间取消又置顶（净零标记），远端发来取消置顶：
        // 合入路径因标记暂缓；净零消费后同一事务里按 HLC 重算——远端决定落到本机，
        // 值变化触发侧栏刷新，且不发出本机的 pinned 操作。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 先置顶并发布（published.pinned = true）。
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        // 两次扫描之间取消又置顶：标记 true == 快照 true → 净零。
        sessions
            .set_session_pin_checked("desktop", "c1", false, Some(row_id))
            .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        // 远端取消置顶（合入路径会 observe 远端 HLC，本机后续 tick 一定更新）。
        db::write(ctx.db(), |tx| {
            let base = sync_db::hlc_tick(tx, &s.device)?;
            let (wall, rest) = base.split_once('-').expect("HLC 形如 wall-counter-id");
            let later = format!("{}-{}", wall.parse::<i64>().unwrap() + 1000, rest);
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &later,
                &serde_json::json!(false),
            )?;
            sync_db::hlc_observe(tx, &later)?;
            Ok(())
        })
        .unwrap();
        let before = ops(&ctx).len();
        let report = scan_sessions(&ctx, &s, false).unwrap();
        assert!(
            !sessions.session_pin("desktop", "c1").unwrap(),
            "远端取消应落到本机"
        );
        assert!(report.list_changed, "置顶值变了要刷新侧栏");
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .skip(before)
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert!(pin_ops.is_empty(), "远端决定不回声: {pin_ops:?}");
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 0);
    }

    #[test]
    fn scope_closed_pin_marker_is_preserved_for_reopen() {
        // 会话同步范围关闭期间置顶：标记不能被当残留删掉——重开范围后若会话正忙、
        // 新消息未映射，消息扫描会跳过它，标记被删就会让属性扫描把置顶登记到旧
        // tip、误作用到同线程的其他分支。保留标记，重开后由受守卫保护的消息扫描
        // 按真正的末条消费。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        // 范围关闭：扫描只清结构性不同步的标记，本会话标记保留，也不发出置顶。
        let mut closed = s.clone();
        closed.scopes.sessions = false;
        scan_sessions(&ctx, &closed, true).unwrap();
        assert!(pin_marker_exists(&ctx, "desktop", "c1"));
        assert!(sessions.session_pin("desktop", "c1").unwrap());
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert!(pin_ops.is_empty(), "范围关闭期间不发布置顶: {pin_ops:?}");
        // 重开范围：受守卫保护的消息扫描消费标记，登记在真正的末条上。
        scan_sessions(&ctx, &s, true).unwrap();
        let tip = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap()
            .tip
            .expect("映射完成后应有末条");
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
        assert_eq!(pin_ops[0]["at"], serde_json::json!(tip));
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
    }

    /// 预检空闲、但取合入守卫会失败（如运行时维护中）的闸：用于直接覆盖
    /// 「is_busy 通过、begin_merge 拒绝」的扫描路径。
    struct DenyMerge;

    impl crate::SessionGate for DenyMerge {
        fn begin_merge(&self, _channel: &str, _chat_id: &str) -> Option<Box<dyn Send>> {
            None
        }
        fn is_busy(&self, _channel: &str, _chat_id: &str) -> bool {
            false
        }
        fn running_sessions(&self) -> Vec<(String, String)> {
            Vec::new()
        }
        fn session_changed(&self, _channel: &str, _chat_id: &str, _deleted: bool) {}
        fn when_quiet(&self, f: &mut dyn FnMut()) -> bool {
            f();
            true
        }
    }

    #[test]
    fn scan_without_guard_defers_marker_that_appeared_mid_round() {
        // 预读标记时没有、写事务开始前 chat_pin 才提交的标记（竞态窗口）：无守卫的
        // 扫描不得消费它——否则登记在旧 tip、误作用到同线程的其他分支。pinned 字段
        // 本轮跳过，下一轮预读看到标记、取守卫后消费。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 预读之后、写事务之前：chat_pin 提交标记（kv + 待登记标记同一事务）。
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        let before = ops(&ctx).len();
        // 直接以 guard_held=false 扫描（等价于「预读时无标记、未取守卫」的会话）。
        db::write(ctx.db(), |tx| {
            scan_session(tx, &s, session.session_id, false)?;
            Ok(())
        })
        .unwrap();
        assert!(pin_marker_exists(&ctx, "desktop", "c1"), "标记保留");
        assert!(
            sessions.session_pin("desktop", "c1").unwrap(),
            "本机置顶不变"
        );
        assert_eq!(ops(&ctx).len(), before, "无守卫不登记置顶");
        // 下一轮预读看到标记：scan_sessions 取守卫并消费。
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
    }

    #[test]
    fn legacy_marker_format_is_consumed_like_new_format() {
        // 旧格式（裸 "true"/"false" 裸布尔）的待登记标记与新格式一样被消费。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let _row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 旧格式裸 "true"。
        db::write(ctx.db(), |tx| {
            sync_db::kv_put(
                tx,
                &rclaw_store::session::session_pin_pending_key("desktop", "c1"),
                "true",
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
        // 旧格式裸 "false"：显式取消与快照 (true) 不同 → 照常登记一条 pinned=false。
        db::write(ctx.db(), |tx| {
            sync_db::kv_put(
                tx,
                &rclaw_store::session::session_pin_pending_key("desktop", "c1"),
                "false",
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        let unpin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(unpin_ops.len(), 2, "置顶 true + 取消 false 各一条");
        assert_eq!(unpin_ops[1]["value"], false);
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
        assert!(!sessions.session_pin("desktop", "c1").unwrap());
    }

    #[test]
    fn legacy_json_marker_keeps_user_action_semantics() {
        // 旧版本实际写过的 JSON 形式 {"v":bool,"at":ms} 没有动作 HLC：与已存记录
        // 无法比先后，按「用户动作胜出」消费（即使已存记录更晚也照常登记/入队）。
        // 同一格式也是 store 在「从未发过 HLC 的库」里显式置顶时写的
        // （见 rclaw-store 用例 pending_pin_marker_without_any_hlc_omits_the_action_clock）。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        // 已存一条**更新**的远端取消记录（HLC 晚于动作）。
        db::write(ctx.db(), |tx| {
            let later = sync_db::hlc_tick(tx, &s.device)?;
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &later,
                &serde_json::json!(false),
            )?;
            Ok(())
        })
        .unwrap();
        // 旧 JSON 形式标记：显式置顶。
        db::write(ctx.db(), |tx| {
            sync_db::kv_put(
                tx,
                &rclaw_store::session::session_pin_pending_key("desktop", "c1"),
                r#"{"v":true,"at":1700000000000}"#,
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
        assert!(
            sessions.session_pin("desktop", "c1").unwrap(),
            "旧格式标记按用户动作胜出"
        );
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
    }

    /// 与动作相邻的 HLC：同 wall 优先，counter 到头时进位/退位到相邻毫秒。返回的
    /// 值必须能被 `hlc_parts` 接受（四位十六进制计数）。
    fn neighbor_hlc(wall: i64, counter: u32, later: bool) -> (i64, u32) {
        if later {
            if counter < 0xffff {
                (wall, counter + 1)
            } else {
                (wall + 1, 0)
            }
        } else if counter > 0 {
            (wall, counter - 1)
        } else {
            (wall - 1, 0xffff)
        }
    }

    #[test]
    fn neighbor_hlc_covers_the_counter_boundaries() {
        // 0 不能减、0xffff 不能加：退到相邻毫秒，且结果仍是合法 HLC、方向正确。
        for (wall, counter) in [
            (9_000_000_000_i64, 0u32),
            (9_000_000_000, 0x1234),
            (9_000_000_000, 0xffff),
        ] {
            for later in [true, false] {
                let (w, c) = neighbor_hlc(wall, counter, later);
                assert_eq!(
                    sync_db::hlc_parts(&format!("{w:013}-{c:04x}-x")),
                    Some((w, c)),
                    "邻居 HLC 必须合法: wall={wall} counter={counter} later={later}"
                );
                if later {
                    assert!((w, c) > (wall, counter), "更晚方向");
                } else {
                    assert!((w, c) < (wall, counter), "更早方向");
                }
            }
        }
    }

    /// 造一个「用户显式置顶 + 已存一条 counter 相对动作 +delta 的远端取消记录」的
    /// 会话，返回动作 (wall, counter)。delta = +1 → 远端更晚；-1 → 用户更晚。
    fn staged_pin_tie(delta: i64) -> (tempfile::TempDir, Ctx, Settings, i64, u32) {
        let (g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 固定动作时钟到中间计数值：两个方向用例都确定在「同 wall、counter 决胜负」
        // 上比较，不依赖扫描产生的随机 counter（0/0xffff 的边界另有用例）。
        db::write(ctx.db(), |tx| {
            let fixed = format!("{:013}-1234-dev", crate::attach::now_ms() + 1_000);
            sync_db::hlc_observe(tx, &fixed)?;
            Ok(())
        })
        .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        // 标记里必须是动作发生时的 HLC：点击这一事务新发一个 tick（固定值 +1），
        // 不是读上一个已知值——上一个值可能早于刚合入的远端决定。
        let raw = db::read(ctx.db(), |c| {
            Ok(sync_db::kv_get(
                c,
                &rclaw_store::session::session_pin_pending_key("desktop", "c1"),
            )?)
        })
        .unwrap()
        .expect("标记存在");
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let action_hlc = value
            .get("h")
            .and_then(|h| h.as_str())
            .expect("标记必须带完整动作 HLC");
        let (action_wall, action_counter) = sync_db::hlc_parts(action_hlc).expect("动作 HLC 合法");
        assert_eq!(
            action_counter, 0x1235,
            "点击在固定时钟（0x1234）上再发一个 HLC"
        );
        assert!(
            action_hlc.ends_with(&format!("-{}", s.device)),
            "动作 HLC 带点击时的设备段: {raw}"
        );
        // 已存远端取消记录：与动作同 wall 时由 counter 定先后。counter 边界
        // （0 不能减、0xffff 不能加）退到相邻 wall，保证生成的 HLC 合法且方向
        // 正确——否则会格式化成 8 位 counter，被 hlc_parts 判为 malformed，
        // 用例靠「无法判定→用户胜出」而非比较分支通过。
        let stored = neighbor_hlc(action_wall, action_counter, delta > 0);
        assert_eq!(
            sync_db::hlc_parts(&format!("{:013}-{:04x}-x", stored.0, stored.1)),
            Some(stored),
            "构造的已存 HLC 必须合法"
        );
        let stored_hlc = format!("{:013}-{:04x}-{}", stored.0, stored.1, s.device);
        db::write(ctx.db(), |tx| {
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &stored_hlc,
                &serde_json::json!(false),
            )?;
            Ok(())
        })
        .unwrap();
        (g, ctx, s, action_wall, action_counter)
    }

    #[test]
    fn pinned_op_and_local_record_use_the_click_hlc() {
        // 线上 session.set 与本地属性记录必须用点击那一刻的 HLC：否则同一条远端
        // 操作在扫描前/后到达会得出相反的胜负（胜负有到达时序依赖）。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        let fixed_wall = crate::attach::now_ms() + 1_000;
        db::write(ctx.db(), |tx| {
            let fixed = format!("{fixed_wall:013}-1234-dev");
            sync_db::hlc_observe(tx, &fixed)?;
            Ok(())
        })
        .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        let marker = db::read(ctx.db(), |c| {
            Ok(sync_db::kv_get(
                c,
                &rclaw_store::session::session_pin_pending_key("desktop", "c1"),
            )?)
        })
        .unwrap()
        .expect("标记存在");
        let marker: serde_json::Value = serde_json::from_str(&marker).unwrap();
        let click_hlc = marker["h"]
            .as_str()
            .expect("标记带完整动作 HLC")
            .to_string();
        let click = sync_db::hlc_parts(&click_hlc).expect("合法 HLC");
        assert_eq!(click, (fixed_wall, 0x1235), "点击时钟 = 固定值+1");
        assert!(
            click_hlc.ends_with(&format!("-{}", s.device)),
            "设备段是点击时的"
        );
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        // outbox 里的 pinned op 用的是同一个 HLC。
        let op_hlc: String = db::read(ctx.db(), |conn| {
            Ok(conn.query_row(
                "SELECT hlc FROM sync_outbox WHERE op LIKE '%\"field\":\"pinned\"%'                  ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
        assert_eq!(op_hlc, click_hlc, "outbox op 用标记里的完整 HLC");
        // 本地属性记录同一个 HLC。
        let (stored_hlc, stored_value) = db::read(ctx.db(), |c| {
            effective_stored_pinned_with_hlc(c, &session.sid, session.session_id)
        })
        .unwrap()
        .expect("分支属性记录存在");
        assert_eq!(stored_hlc, click_hlc);
        assert!(stored_value);
    }

    #[test]
    fn same_value_older_record_does_not_swallow_a_new_click() {
        // B 端置顶 T1 → 取消 T2；A 端 T3 点击置顶。A 在收到 T1 后、收到 T2 前扫描：
        // 已存记录值相同但**更旧**，点击不能被当作「已体现」丢弃——否则稍后到达的
        // T2 会把用户的 T3 点击覆盖掉。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 已存一条更旧的「置顶」记录（T1）。
        db::write(ctx.db(), |tx| {
            let base = sync_db::hlc_tick(tx, &s.device)?;
            let (wall, rest) = base.split_once('-').expect("HLC 形如 wall-counter-id");
            let older = format!("{}-{}", wall.parse::<i64>().unwrap() - 5_000, rest);
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &older,
                &serde_json::json!(true),
            )?;
            Ok(())
        })
        .unwrap();
        // 用户点击置顶（T3 > T1，值相同）。
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        assert_eq!(
            scan_sessions(&ctx, &s, false).unwrap().queued,
            1,
            "同值但更旧的记录不能把新点击当已体现"
        );
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
        assert!(sessions.session_pin("desktop", "c1").unwrap());
    }

    #[test]
    fn remote_unpin_after_scan_still_beats_the_click() {
        // 点击 HLC = T；扫描已按 T 发布之后再收到远端 T+1 的取消：合入后本机应
        // 变为未置顶（远端动作确实更晚），与它何时到达无关。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        db::write(ctx.db(), |tx| {
            let fixed = format!("{:013}-1234-dev", crate::attach::now_ms() + 1_000);
            sync_db::hlc_observe(tx, &fixed)?;
            Ok(())
        })
        .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        let marker = db::read(ctx.db(), |c| {
            Ok(sync_db::kv_get(
                c,
                &rclaw_store::session::session_pin_pending_key("desktop", "c1"),
            )?)
        })
        .unwrap()
        .expect("标记存在");
        let marker: serde_json::Value = serde_json::from_str(&marker).unwrap();
        let (click_wall, click_counter) =
            sync_db::hlc_parts(marker["h"].as_str().unwrap()).unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        assert!(sessions.session_pin("desktop", "c1").unwrap());
        // 远端取消：同一 wall、counter = 点击 +1（确实更晚）。
        let remote = format!("{click_wall:013}-{:04x}-dev", click_counter + 1);
        db::write(ctx.db(), |tx| {
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &remote,
                &serde_json::json!(false),
            )?;
            sync_db::hlc_observe(tx, &remote)?;
            refresh_attrs(tx, &s, session.session_id)?;
            Ok(())
        })
        .unwrap();
        assert!(
            !sessions.session_pin("desktop", "c1").unwrap(),
            "更晚的远端取消应落到本机"
        );
    }

    #[test]
    fn click_after_a_merged_remote_unpin_keeps_the_new_pin() {
        // 远端取消（比本机上一个已知 HLC 更新）在点击之前合入：点击时新发一个
        // HLC（不是沿用上一个已知值），用户的置顶仍然胜出、登记发出。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 远端取消合入（比本机已知 HLC 晚 1 秒，observe 让本机时钟跟上）。
        db::write(ctx.db(), |tx| {
            let base = sync_db::hlc_tick(tx, &s.device)?;
            let (wall, rest) = base.split_once('-').expect("HLC 形如 wall-counter-id");
            let later = format!("{}-{}", wall.parse::<i64>().unwrap() + 1_000, rest);
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &later,
                &serde_json::json!(false),
            )?;
            sync_db::hlc_observe(tx, &later)?;
            Ok(())
        })
        .unwrap();
        // 用户在合入之后点击置顶：标记的动作 HLC 必须晚于那条远端记录。
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
        assert!(sessions.session_pin("desktop", "c1").unwrap());
    }

    #[test]
    fn new_marker_counter_larger_means_remote_wins() {
        // 同一 wall、已存记录 counter 更大（比动作晚）→ 远端胜出，用户动作被丢弃。
        let (_g, ctx, s, _, _) = staged_pin_tie(1);
        let sessions = &ctx.env.sessions;
        assert_eq!(
            scan_sessions(&ctx, &s, false).unwrap().queued,
            0,
            "counter 更大的记录更晚:远端胜出,不回声"
        );
        assert!(
            !sessions.session_pin("desktop", "c1").unwrap(),
            "远端取消应落到本机"
        );
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
    }

    #[test]
    fn new_marker_counter_smaller_means_user_wins() {
        // 同一 wall、已存记录 counter 更小（比动作早）→ 用户动作胜出、登记发出。
        let (_g, ctx, s, _, _) = staged_pin_tie(-1);
        let sessions = &ctx.env.sessions;
        assert_eq!(
            scan_sessions(&ctx, &s, false).unwrap().queued,
            1,
            "counter 更小的记录更早:用户动作胜出"
        );
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
        assert!(sessions.session_pin("desktop", "c1").unwrap());
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
    }

    #[test]
    fn halted_marker_pin_only_diff_defers_without_write() {
        // 「标记 + 映射暂停」且差异只有置顶：属性扫描的行内屏蔽让 current == published，
        // 不为该会话开写事务——置顶暂缓到映射恢复后的消息扫描；标记保留、本机置顶保留。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        // 追加未知 meta 行并扫描：写入 pub-halt、确认会话已暂停。
        db::write(ctx.db(), |tx| {
            raw::insert_raw_message(
                tx,
                session.session_id,
                "user",
                1,
                r#"{"role":"user","content":[]}"#,
                Some(r#"{"future":{}}"#),
                &[],
            )?;
            Ok(())
        })
        .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        assert!(
            db::read(ctx.db(), |conn| map::mapping_halted(
                conn,
                session.session_id
            ))
            .unwrap(),
            "用例应先确立暂停状态"
        );
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        // 读阶段（scan_attrs_pending）：屏蔽生效 → 该会话不在 changed 列表。
        let pending = scan_attrs_pending(&ctx, &s).unwrap();
        assert!(
            !pending.contains(&session.session_id),
            "仅置顶差异被屏蔽，不应进入属性写阶段: {pending:?}"
        );
        let before = ops(&ctx).len();
        let report = scan_sessions(&ctx, &s, false).unwrap();
        assert_eq!(report.queued, 0);
        assert!(!report.list_changed, "置顶差异被屏蔽，不触发侧栏刷新");
        assert_eq!(ops(&ctx).len(), before, "属性扫描未为该会话开启写事务");
        assert!(pin_marker_exists(&ctx, "desktop", "c1"));
        assert!(sessions.session_pin("desktop", "c1").unwrap());
    }

    #[test]
    fn merge_guard_denial_keeps_pin_marker() {
        // 预检空闲但取守卫失败：标记保留、零操作，待取到守卫的那次扫描消费。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        let mut denied = ctx.clone();
        denied.gate = std::sync::Arc::new(DenyMerge);
        let before = ops(&ctx).len();
        let report = scan_sessions(&denied, &s, false).unwrap();
        assert!(report.skipped_busy);
        assert!(pin_marker_exists(&ctx, "desktop", "c1"));
        assert_eq!(ops(&ctx).len(), before, "取不到守卫不发出任何操作");
        // 正常闸：消费（恰好一条 pinned；会话没有新消息）。
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
    }

    #[test]
    fn private_pin_marker_survives_scope_pause_and_is_sent_on_resume() {
        let (_g, ctx, mut s) = setup();
        let sessions = &ctx.env.sessions;
        let chat = "bot-x";
        s.scopes.bot_chats = true;
        sessions
            .append("desktop", chat, &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, true).unwrap();
        s.scopes.bot_chats = false;
        let id = sessions.session_row_id("desktop", chat).unwrap();
        sessions
            .set_session_pin_checked("desktop", chat, true, id)
            .unwrap();
        let before = ops(&ctx).len();
        scan_sessions(&ctx, &s, false).unwrap();
        assert!(pin_marker_exists(&ctx, "desktop", chat));
        assert_eq!(ops(&ctx).len(), before);
        s.scopes.bot_chats = true;
        scan_sessions(&ctx, &s, true).unwrap();
        assert!(!pin_marker_exists(&ctx, "desktop", chat));
        assert!(ops(&ctx)[before..]
            .iter()
            .any(|op| op["field"] == "pinned" && op["value"] == true));
    }

    #[test]
    fn pin_marker_on_ineligible_session_is_swept() {
        // 群聊内部会话结构性不参与同步：标记是死残留，扫描时清掉；本机置顶
        // 状态不受影响，也不会发出任何 pinned 操作。「仅本机」是暂时状态（用户可
        // 取消）：标记保留，取消仅本机后由消息扫描按真正的末条消费。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append(
                "desktop",
                "grp-deadbeef-x",
                &Message::plain(Role::User, "一"),
            )
            .unwrap();
        let row_id = sessions
            .list_sessions(Some("desktop"))
            .unwrap()
            .into_iter()
            .find(|summary| summary.chat_id == "grp-deadbeef-x")
            .unwrap()
            .row_id;
        sessions
            .set_session_pin_checked("desktop", "grp-deadbeef-x", true, Some(row_id))
            .unwrap();
        assert!(pin_marker_exists(&ctx, "desktop", "grp-deadbeef-x"));
        let before = ops(&ctx).len();
        scan_sessions(&ctx, &s, false).unwrap();
        assert!(
            !pin_marker_exists(&ctx, "desktop", "grp-deadbeef-x"),
            "不可同步会话的待登记标记应被清掉"
        );
        assert!(
            sessions.session_pin("desktop", "grp-deadbeef-x").unwrap(),
            "本机置顶保留"
        );
        assert_eq!(ops(&ctx).len(), before, "群聊内部会话的置顶不发布");
        // 「仅本机」是暂时状态：标记保留（删掉会把置顶当普通本地改动登记到旧 tip）。
        sessions
            .append("desktop", "c9", &Message::plain(Role::User, "一"))
            .unwrap();
        db::write(ctx.db(), |tx| {
            sync_db::kv_put(tx, &db::local_only_key("desktop", "c9"), "true")?;
            Ok(())
        })
        .unwrap();
        let row_id = sessions
            .list_sessions(Some("desktop"))
            .unwrap()
            .into_iter()
            .find(|summary| summary.chat_id == "c9")
            .unwrap()
            .row_id;
        sessions
            .set_session_pin_checked("desktop", "c9", true, Some(row_id))
            .unwrap();
        assert!(pin_marker_exists(&ctx, "desktop", "c9"));
        scan_sessions(&ctx, &s, false).unwrap();
        assert!(
            pin_marker_exists(&ctx, "desktop", "c9"),
            "仅本机是暂时状态，标记保留"
        );
        assert!(sessions.session_pin("desktop", "c9").unwrap());
        // 用户取消「仅本机」：会话重新可同步，消息扫描消费标记（这轮同时排入
        // session.open 与首条消息，所以只看置顶操作）。
        db::write(ctx.db(), |tx| {
            sync_db::kv_del(tx, &db::local_only_key("desktop", "c9"))?;
            Ok(())
        })
        .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
        assert!(!pin_marker_exists(&ctx, "desktop", "c9"));
        assert!(sessions.session_pin("desktop", "c9").unwrap());
    }

    #[test]
    fn first_pin_on_legacy_snapshot_publishes_normally() {
        // 旧版快照缺 pinned 键且没有任何已存 pinned 记录（旧版只发布过
        // title/archived/goal）：升级后用户的首次置顶必须照常发出，不能被基线
        // 修复标记成已发布。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        db::write(ctx.db(), |tx| {
            // 旧版只记了三个字段：删掉本版初始发布记下的 pinned 记录，重写快照。
            tx.execute(
                "DELETE FROM sync_state WHERE scope = 'attr' AND key LIKE ?1 || '%|pinned'",
                params![format!("{}|", session.sid)],
            )?;
            tx.execute(
                "UPDATE sync_session SET published = ?2 WHERE session_id = ?1",
                params![
                    session.session_id,
                    r#"{"title":null,"archived":false,"goal":null}"#
                ],
            )?;
            Ok(())
        })
        .unwrap();
        sessions.set_session_pin("desktop", "c1", true).unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        let sets: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0]["value"], true);
    }

    #[test]
    fn explicit_pin_survives_refresh_attrs_on_merge_path() {
        // 普通快照下用户显式置顶 + 重命名都还没被登记,远端 session.set 先到
        // (refresh_attrs 合入路径,没有后续属性扫描兜底):合入路径不消费置顶标记,
        // 但本机置顶不能被已存的取消记录改回;同轮 title 差异也照常入队(不从函数
        // 提前返回跳过它们)。随后的消息扫描才消费标记、登记并入队 pinned。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 本地差异:置顶 + 重命名(都在扫描/合入之前)。
        sessions
            .set_session_title("desktop", "c1", "新名字")
            .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        // 已存远端取消置顶记录(旧版在职期间收到,未应用)。合入路径会 observe
        // 远端 HLC(合法的稍晚值),本机后续 tick 一定更新——模拟同一事实。
        db::write(ctx.db(), |tx| {
            let base = sync_db::hlc_tick(tx, &s.device)?;
            let (wall, rest) = base.split_once('-').expect("HLC 形如 wall-counter-id");
            let later = format!("{}-{}", wall.parse::<i64>().unwrap() + 1000, rest);
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &later,
                &serde_json::json!(false),
            )?;
            sync_db::hlc_observe(tx, &later)?;
            Ok(())
        })
        .unwrap();
        // 远端 session.set(archived=true)先到:走 refresh_attrs(合入路径)。
        db::write(ctx.db(), |tx| {
            let hlc = sync_db::hlc_tick(tx, &s.device)?;
            record_attr(
                tx,
                &session.sid,
                None,
                "archived",
                &hlc,
                &serde_json::json!(true),
            )?;
            refresh_attrs(tx, &s, session.session_id)?;
            Ok(())
        })
        .unwrap();
        // 合入路径不消费置顶标记(会话可能正忙、新消息未映射):apply_effective 也暂缓
        // pinned——本机置顶保持、标记仍在;同轮 title 差异照常入队,不从函数提前返回
        // 跳过它们。
        assert!(
            sessions.session_pin("desktop", "c1").unwrap(),
            "标记待登记期间本机置顶保持"
        );
        assert!(pin_marker_exists(&ctx, "desktop", "c1"), "标记留给消息扫描");
        let sets: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set")
            .collect();
        assert!(
            sets.iter().all(|op| op["field"] != "pinned"),
            "合入路径不消费置顶标记: {sets:?}"
        );
        let title_ops: Vec<_> = sets.iter().filter(|op| op["field"] == "title").collect();
        assert_eq!(title_ops.len(), 1, "同轮 title 差异也要入队");
        assert_eq!(title_ops[0]["value"], "新名字");
        assert!(
            sets.iter().all(|op| op["field"] != "archived"),
            "archived 是远端决定,不回声"
        );
        // 随后的消息扫描消费标记:远端取消(HLC 晚于动作)胜出——本机置顶被改回
        // false,不发出 pinned 操作(远端决定不回声);title 已在合入路径入队。
        scan_sessions(&ctx, &s, false).unwrap();
        assert!(
            !sessions.session_pin("desktop", "c1").unwrap(),
            "远端取消(更晚)应落到本机"
        );
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
        let pin_ops: Vec<_> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert!(pin_ops.is_empty(), "远端更新,用户旧动作不回声: {pin_ops:?}");
    }

    /// 测试用宿主闸:指定的会话永远「正忙」。
    struct BusyFor(std::sync::Mutex<Option<(String, String)>>);

    impl crate::SessionGate for BusyFor {
        fn begin_merge(&self, _channel: &str, _chat_id: &str) -> Option<Box<dyn Send>> {
            Some(Box::new(()))
        }
        fn is_busy(&self, channel: &str, chat_id: &str) -> bool {
            self.0
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(c, i)| c == channel && i == chat_id)
        }
        fn running_sessions(&self) -> Vec<(String, String)> {
            Vec::new()
        }
        fn session_changed(&self, _channel: &str, _chat_id: &str, _deleted: bool) {}
        fn when_quiet(&self, f: &mut dyn FnMut()) -> bool {
            f();
            true
        }
    }

    #[test]
    fn busy_session_pin_marker_waits_for_the_message_scan() {
        // 会话正忙、新消息还没映射时,session.tip 是早先的消息——按它登记置顶会让
        // 置顶作用到包含那条消息的其他分支。标记必须等会话空下来、消息扫描把它
        // 映射完再按真正的分支末条登记;期间属性扫描不碰 pinned。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let first_tip = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap()
            .tip
            .clone();
        // 会话又追加了消息(尚未映射)、用户置顶,然后会话开始忙碌。
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "二"))
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        let mut busy = ctx.clone();
        let busy_chat = Some(("desktop".to_string(), "c1".to_string()));
        busy.gate = std::sync::Arc::new(BusyFor(std::sync::Mutex::new(busy_chat)));
        let before = ops(&ctx).len();
        let report = scan_sessions(&busy, &s, false).unwrap();
        assert!(report.skipped_busy, "忙碌会话被消息扫描跳过");
        assert!(
            pin_marker_exists(&ctx, "desktop", "c1"),
            "标记不能在忙碌时被消费"
        );
        assert_eq!(ops(&ctx).len(), before, "忙碌期间不发出任何置顶操作");
        assert!(sessions.session_pin("desktop", "c1").unwrap());
        // 会话空下来:消息扫描映射新消息并消费标记,登记在真正的分支末条上(这一轮
        // 同时排入新消息本身,所以只看置顶操作)。
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let tip = session.tip.clone().expect("映射后应有末条");
        assert_ne!(Some(&tip), first_tip.as_ref(), "末条应推进到新消息");
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], true);
        assert_eq!(
            pin_ops[0]["at"],
            serde_json::json!(tip),
            "登记在这个分支真正的末条上"
        );
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
    }

    #[test]
    fn cancelling_ops_on_legacy_snapshot_do_not_override_remote_pin() {
        // 旧快照缺 pinned 键;用户在扫描前先置顶又取消(净零),随后远端置顶到达——
        // 净零同样成立(缺键读成 false,等于标记值),不发出本机的 pinned=false,远端
        // 的置顶按 HLC 应用到本机。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", false, Some(row_id))
            .unwrap();
        // 旧版重写的快照(JSON 缺 pinned 键)。
        db::write(ctx.db(), |tx| {
            tx.execute(
                "UPDATE sync_session SET published = ?2 WHERE session_id = ?1",
                params![
                    session.session_id,
                    r#"{"title":null,"archived":false,"goal":null}"#
                ],
            )?;
            Ok(())
        })
        .unwrap();
        // 远端置顶(合法的稍晚值,合入路径会 observe)。
        db::write(ctx.db(), |tx| {
            let base = sync_db::hlc_tick(tx, &s.device)?;
            let (wall, rest) = base.split_once('-').expect("HLC 形如 wall-counter-id");
            let later = format!("{}-{}", wall.parse::<i64>().unwrap() + 1000, rest);
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &later,
                &serde_json::json!(true),
            )?;
            sync_db::hlc_observe(tx, &later)?;
            Ok(())
        })
        .unwrap();
        let before = ops(&ctx).len();
        scan_sessions(&ctx, &s, true).unwrap();
        assert!(
            sessions.session_pin("desktop", "c1").unwrap(),
            "远端置顶应生效,不被净零的本机取消覆盖"
        );
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .skip(before)
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert!(pin_ops.is_empty(), "净零操作不发出任何 pinned: {pin_ops:?}");
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
        // 快照已补齐基线（缺键修复即使值相等也要写回，否则每次扫描重走修复）：
        // published JSON 里必须有 pinned 键，重复扫描不回声。
        let published_raw: String = db::read(ctx.db(), |conn| {
            Ok(conn.query_row(
                "SELECT published FROM sync_session WHERE session_id = ?1",
                params![session.session_id],
                |row| row.get(0),
            )?)
        })
        .unwrap();
        assert!(
            published_raw.contains("\"pinned\""),
            "缺键基线应写回: {published_raw}"
        );
        assert_eq!(scan_sessions(&ctx, &s, true).unwrap().queued, 0);
    }

    #[test]
    fn first_publish_user_unpin_beats_older_stored_pin() {
        // sync_state 里有更早的远端置顶记录 + 快照缺失 + 用户随后取消：取消动作必须
        // 登记出去（新 HLC 压过旧记录），不能被旧记录吞掉。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        // 更早的远端置顶记录（旧版在职期间收到、未应用，HLC 早于用户动作）+ 快照缺失。
        db::write(ctx.db(), |tx| {
            let base = sync_db::hlc_tick(tx, &s.device)?;
            let (wall, rest) = base.split_once('-').expect("HLC 形如 wall-counter-id");
            let earlier = format!("{}-{}", wall.parse::<i64>().unwrap() - 5_000, rest);
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &earlier,
                &serde_json::json!(true),
            )?;
            Ok(())
        })
        .unwrap();
        // 用户先置顶再取消（都在首次发布之前）：最终动作 = 取消。
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        sessions
            .set_session_pin_checked("desktop", "c1", false, Some(row_id))
            .unwrap();
        let report = scan_sessions(&ctx, &s, false).unwrap();
        assert!(
            !sessions.session_pin("desktop", "c1").unwrap(),
            "用户的取消应保留"
        );
        assert_eq!(report.queued, 1, "取消动作登记发出");
        let pin_ops: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(pin_ops.len(), 1);
        assert_eq!(pin_ops[0]["value"], false);
        assert!(!pin_marker_exists(&ctx, "desktop", "c1"));
    }

    #[test]
    fn pin_before_first_scan_survives_baseline_repair() {
        // 旧版快照缺 pinned 键 + 已存远端取消置顶；用户在扫描前显式置顶（chat_pin
        // 的 kv + 待登记标记）→ 基线修复不吞掉：标记路径登记（新 HLC）并直接入队。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let row_id = sessions.list_sessions(Some("desktop")).unwrap()[0].row_id;
        db::write(ctx.db(), |tx| {
            // 远端取消置顶：HLC 用真实 tick（合入路径也会推进本地 HLC，之后的
            // 显式置顶标记取到更新的 HLC）。
            let hlc = sync_db::hlc_tick(tx, &s.device)?;
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                &hlc,
                &serde_json::json!(false),
            )?;
            tx.execute(
                "UPDATE sync_session SET published = ?2 WHERE session_id = ?1",
                params![
                    session.session_id,
                    r#"{"title":null,"archived":false,"goal":null}"#
                ],
            )?;
            Ok(())
        })
        .unwrap();
        // 用户显式置顶（chat_pin 的存储路径：kv + 待登记标记 + 行身份校验）。
        sessions
            .set_session_pin_checked("desktop", "c1", true, Some(row_id))
            .unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        let sets: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set" && op["field"] == "pinned")
            .collect();
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0]["value"], true);
        assert!(sessions.session_pin("desktop", "c1").unwrap());
        // 标记已消费：重复扫描不再重复发。
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 0);
    }

    #[test]
    fn baseline_repair_reports_visible_change() {
        // 基线纠正改写了本机 pinned（可见变化）但入队为 0：全量扫描仍要发列表
        // 刷新（ScanReport.list_changed）。
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        sessions.set_session_pin("desktop", "c1", true).unwrap();
        let later = "9999999999999-0000-ffffffffffffffff";
        db::write(ctx.db(), |tx| {
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                later,
                &serde_json::json!(false),
            )?;
            tx.execute(
                "UPDATE sync_session SET published = ?2 WHERE session_id = ?1",
                params![
                    session.session_id,
                    r#"{"title":null,"archived":false,"goal":null}"#
                ],
            )?;
            Ok(())
        })
        .unwrap();
        let report = scan_sessions(&ctx, &s, true).unwrap();
        assert!(report.list_changed, "基线纠正是可见变化，必须发列表刷新");
    }

    #[test]
    fn pinned_change_becomes_session_set_once_and_applies_from_remote() {
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        // 本机置顶 → 一条 session.set(pinned)；再次扫描不重复发。
        sessions.set_session_pin("desktop", "c1", true).unwrap();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 1);
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 0);
        let sets: Vec<serde_json::Value> = ops(&ctx)
            .into_iter()
            .filter(|op| op["t"] == "session.set")
            .collect();
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[0]["field"], "pinned");
        assert_eq!(sets[0]["value"], true);
        // 远端取消置顶（HLC 更新）→ 本机 kv 删除，且不会回声。
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let later = "9999999999999-0000-ffffffffffffffff";
        db::write(ctx.db(), |tx| {
            record_attr(
                tx,
                &session.sid,
                None,
                "pinned",
                later,
                &serde_json::json!(false),
            )?;
            assert!(refresh_attrs(tx, &s, session.session_id)?);
            Ok(())
        })
        .unwrap();
        assert!(!sessions.session_pin("desktop", "c1").unwrap());
        let before = ops(&ctx).len();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 0);
        assert_eq!(ops(&ctx).len(), before);
    }

    #[test]
    fn effective_attributes_follow_the_branch_and_do_not_echo() {
        let (_g, ctx, s) = setup();
        let sessions = &ctx.env.sessions;
        sessions
            .append("desktop", "c1", &Message::plain(Role::User, "一"))
            .unwrap();
        scan_sessions(&ctx, &s, false).unwrap();
        let session = db::read(ctx.db(), |c| map::session_map_by_key(c, "desktop", "c1"))
            .unwrap()
            .unwrap();
        let tip = session.tip.clone().unwrap();
        let later = "9999999999999-0000-ffffffffffffffff";
        db::write(ctx.db(), |tx| {
            // 对这条分支生效的设置。
            record_attr(
                tx,
                &session.sid,
                Some(&tip),
                "title",
                later,
                &serde_json::json!("远端起的名字"),
            )?;
            // 设在本机没有的消息上：不生效。
            record_attr(
                tx,
                &session.sid,
                Some("0123456789abcdef.0123456789abcdef"),
                "archived",
                later,
                &serde_json::json!(true),
            )?;
            assert!(apply_effective(tx, &session)?);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            sessions.session_title("desktop", "c1").unwrap().as_deref(),
            Some("远端起的名字")
        );
        let list = sessions.list_sessions(Some("desktop")).unwrap();
        assert!(!list[0].archived);
        // 写回的值不会被当成本机改动再发出去。
        let before = ops(&ctx).len();
        assert_eq!(scan_sessions(&ctx, &s, false).unwrap().queued, 0);
        assert_eq!(ops(&ctx).len(), before);
    }
}
