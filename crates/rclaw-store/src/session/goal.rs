//! 目标原文参与同步，暂停和计时按本地目标代次保存，不改变同步协议。
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    session_goal_checkpoint_key, session_goal_confirm_key, session_goal_generation_key,
    session_goal_key, session_goal_pause_key, session_goal_pending_key,
    session_goal_pending_uncertain_key, session_id,
};
use crate::db::now_ms;
use crate::journal::increment_goal_generation_tx;
use crate::sync_db::{kv_del, kv_get, kv_put};
use crate::{JournalStore, Result, StoreError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGoal {
    pub record_id: Option<i64>,
    pub objective: String,
    pub created_at: i64,
    pub generation: i64,
    pub paused_at: Option<i64>,
    pub paused_ms: i64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", content = "objective", rename_all = "snake_case")]
pub enum GoalAction {
    Pause,
    Resume,
    Edit(String),
    Clear,
}

#[derive(Deserialize)]
struct Objective {
    objective: String,
    created_at: i64,
}

#[derive(Serialize, Deserialize)]
pub struct Pause {
    generation: i64,
    pub(crate) paused_at: Option<i64>,
    paused_ms: i64,
}

fn generation(conn: &Connection, channel: &str, chat_id: &str) -> Result<i64> {
    let generation = kv_get(conn, &session_goal_generation_key(channel, chat_id))?
        .map(|raw| serde_json::from_str::<i64>(&raw))
        .transpose()?
        .unwrap_or(0);
    if generation < 0 {
        return Err(StoreError::Other("目标代次无效".into()));
    }
    Ok(generation)
}

impl Pause {
    /// 本机回收站只保留仍绑定当前目标的计时。
    pub fn current(conn: &Connection, channel: &str, chat_id: &str) -> Result<Option<Self>> {
        Self::read(conn, channel, chat_id, generation(conn, channel, chat_id)?)
    }

    pub(crate) fn read(
        conn: &Connection,
        channel: &str,
        chat_id: &str,
        generation: i64,
    ) -> Result<Option<Self>> {
        Ok(kv_get(conn, &session_goal_pause_key(channel, chat_id))?
            .map(|raw| serde_json::from_str::<Self>(&raw))
            .transpose()?
            .filter(|p| p.generation == generation))
    }
}

impl SessionGoal {
    /// 在导入的新会话中重建目标并重新绑定本机计时，不继承执行授权。
    pub fn restore_local(
        conn: &Connection,
        channel: &str,
        chat_id: &str,
        goal: &str,
        pause: Option<Pause>,
    ) -> Result<()> {
        let generation =
            increment_goal_generation_tx(conn, &session_goal_generation_key(channel, chat_id))?;
        kv_put(conn, &session_goal_key(channel, chat_id), goal)?;
        let key = session_goal_pause_key(channel, chat_id);
        if let Some(mut pause) = pause {
            pause.generation = generation;
            kv_put(conn, &key, &serde_json::to_string(&pause)?)
        } else {
            kv_del(conn, &key)
        }
    }

    /// 远端编辑保留创建时间，只迁移本机已存在的暂停和计时。新建或删除则重置。
    pub fn apply_synced(
        conn: &Connection,
        channel: &str,
        chat_id: &str,
        value: Option<&serde_json::Value>,
    ) -> Result<()> {
        let key = session_goal_key(channel, chat_id);
        let pause_key = session_goal_pause_key(channel, chat_id);
        let generation =
            increment_goal_generation_tx(conn, &session_goal_generation_key(channel, chat_id))?;
        if let Some(mut pause) = Pause::read(conn, channel, chat_id, generation - 1)? {
            let old =
                kv_get(conn, &key)?.and_then(|raw| serde_json::from_str::<Objective>(&raw).ok());
            let edited = old.is_some_and(|goal| {
                value.and_then(|v| v["created_at"].as_i64()) == Some(goal.created_at)
            });
            if edited {
                pause.generation = generation;
                kv_put(conn, &pause_key, &serde_json::to_string(&pause)?)?;
            } else {
                kv_del(conn, &pause_key)?;
            }
        }
        match value {
            Some(goal) => kv_put(conn, &key, &goal.to_string()),
            None => kv_del(conn, &key),
        }
    }

    pub(crate) fn read(conn: &Connection, channel: &str, chat_id: &str) -> Result<Option<Self>> {
        let Some(raw) = kv_get(conn, &session_goal_key(channel, chat_id))? else {
            return Ok(None);
        };
        let goal: Objective = serde_json::from_str(&raw)?;
        let generation = generation(conn, channel, chat_id)?;
        let pause = Pause::read(conn, channel, chat_id, generation)?;
        Ok(Some(Self {
            record_id: session_id(conn, channel, chat_id)?,
            objective: goal.objective,
            created_at: goal.created_at,
            generation,
            paused_at: pause.as_ref().and_then(|p| p.paused_at),
            paused_ms: pause.map_or(0, |p| p.paused_ms),
        }))
    }
}

impl JournalStore {
    pub fn session_goal(&self, channel: &str, chat_id: &str) -> Result<Option<SessionGoal>> {
        self.db()
            .read_snapshot(|conn| SessionGoal::read(conn, channel, chat_id))
    }

    /// 在写事务中复核用户看到的会话行、目标代次和暂停状态，拒绝过期操作。
    pub fn update_session_goal(
        &self,
        channel: &str,
        chat_id: &str,
        expected: &SessionGoal,
        action: GoalAction,
    ) -> Result<Option<SessionGoal>> {
        self.db().transaction(|tx| {
            if SessionGoal::read(tx, channel, chat_id)?.as_ref() != Some(expected) {
                return Err(StoreError::Other("会话目标已变化，请核对后重试".into()));
            }
            let mut goal = expected.clone();
            let pause_key = session_goal_pause_key(channel, chat_id);
            match action {
                GoalAction::Pause => {
                    goal.paused_at.get_or_insert_with(now_ms);
                }
                GoalAction::Resume => {
                    if let Some(start) = goal.paused_at.take() {
                        let elapsed = now_ms().saturating_sub(start).max(0);
                        goal.paused_ms = goal.paused_ms.saturating_add(elapsed);
                    }
                }
                GoalAction::Edit(_) | GoalAction::Clear => {
                    let key = session_goal_key(channel, chat_id);
                    if let GoalAction::Edit(text) = &action {
                        let text = text.trim();
                        if text.is_empty() || text.chars().count() > 2000 {
                            return Err(StoreError::Other("目标需为 1 至 2000 个字符".into()));
                        }
                        if crate::redact::contains_pairing_code_in_chat_text(text) {
                            return Err(StoreError::Other(
                                "目标包含多端同步配对码，请仅在「设置 → 多端同步」中使用".into(),
                            ));
                        }
                        if text == goal.objective {
                            return Ok(Some(goal));
                        }
                        goal.objective = text.to_owned();
                        goal.generation = increment_goal_generation_tx(
                            tx,
                            &session_goal_generation_key(channel, chat_id),
                        )?;
                        let value = json!({"objective": text, "created_at": goal.created_at});
                        kv_put(tx, &key, &value.to_string())?;
                    }
                    // 新目标不能继承旧目标的检查点或执行授权。暂停和恢复保留这些记录。
                    for name in [
                        session_goal_checkpoint_key(channel, chat_id),
                        session_goal_confirm_key(channel, chat_id),
                        session_goal_pending_key(channel, chat_id),
                        session_goal_pending_uncertain_key(channel, chat_id),
                    ] {
                        kv_del(tx, &name)?;
                    }
                    if matches!(action, GoalAction::Clear) {
                        kv_del(tx, &key)?;
                        kv_del(tx, &pause_key)?;
                        return Ok(None);
                    }
                }
            }
            let pause = Pause {
                generation: goal.generation,
                paused_at: goal.paused_at,
                paused_ms: goal.paused_ms,
            };
            kv_put(tx, &pause_key, &serde_json::to_string(&pause)?)?;
            Ok(Some(goal))
        })
    }
}
