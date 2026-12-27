use super::{records, FilesReport};
use crate::{
    db, map,
    publish::{eligible, Settings},
    Ctx, Reload, Result, SyncError,
};
use rclaw_store::{session::session_model_key, sync_db};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) fn selection(value: &Value) -> Option<Value> {
    let text = |key: &str| {
        value[key].as_str().filter(|s| {
            !s.is_empty()
                && s.len() <= 256
                && !s.chars().any(char::is_control)
                && !s.contains("://")
                && records::clean_text(s) == *s
        })
    };
    let model = text("model")?;
    let effort = if value["effort"].is_null() {
        None
    } else {
        Some(text("effort")?)
    };
    Some(match value["kind"].as_str()? {
        "web" => {
            json!({"kind":"web","model":model,"effort":effort,"search":value["search"].as_bool()?})
        }
        "paid" => {
            json!({"kind":"paid","model":model,"provider":text("provider")?,"effort":effort,"profile":value["profile"].as_bool()?})
        }
        _ => return None,
    })
}

pub(super) fn reconcile(ctx: &Ctx, s: &Settings, report: &mut FilesReport) -> Result<()> {
    if !s.scopes.sessions {
        return Ok(());
    }
    let sessions = db::read(ctx.db(), map::all_sessions)?;
    for session in sessions {
        let (channel, chat) = (&session.channel, &session.chat_id);
        if !db::read(ctx.db(), |conn| eligible(conn, s, channel, chat))? {
            continue;
        }
        let Some(_guard) = ctx.gate.begin_merge(channel, chat) else {
            report.retry = true;
            continue;
        };
        let mut changed = false;
        db::write(ctx.db(), |tx| {
            if map::session_map(tx, session.session_id)?.as_ref() != Some(&session) {
                return Ok(());
            }
            let key = session_model_key(channel, chat);
            let local = match db::kv_json::<Value>(tx, &key)? {
                Some(raw) => match selection(&raw) {
                    Some(v) => v,
                    None => return Ok(()),
                },
                None => Value::Null,
            };
            let mut table = records::Table {
                conn: tx,
                settings: s,
                domain: if chat.starts_with("bot-") {
                    "bot-model"
                } else {
                    "session-model"
                },
                reload: Reload::Projects,
                report,
            };
            table.session(&session, local, |v| {
                if v.is_null() {
                    sync_db::kv_del(tx, &key)?;
                } else {
                    let mut value = v.clone();
                    if value["kind"] == "paid" {
                        value["use_local_endpoint"] = true.into();
                    }
                    db::kv_put_json(tx, &key, &value)?;
                }
                changed = true;
                Ok(true)
            })
        })?;
        if changed {
            ctx.gate.model_changed(channel, chat);
        }
    }
    Ok(())
}

pub(super) fn validate(key: &str, value: &Value) -> Result<()> {
    if !matches!(
        key,
        "rclaw_theme"
            | "rclaw_chat_font"
            | "rclaw_title_scroll"
            | "rclaw_sidebar"
            | "rclaw_task_panel"
            | "rclaw_sidebar_width"
            | "rclaw_task_width"
            | "rclaw_sidebar_groups"
            | "rclaw_sidebar_projects"
            | "rclaw_sidebar_view"
            | "rclaw_sidebar_archived_open"
            | "rclaw_multi_list_panel_h"
            | "rclaw_multi_add_panel_h"
            | "rclaw_workflow_dismissed"
            | "slogans"
    ) || !value.is_null()
        && value
            .as_str()
            .is_none_or(|s| s.len() > 128 * 1024 || s.contains('\0') || records::clean_text(s) != s)
    {
        return Err(SyncError::invalid("界面偏好不合规"));
    }
    Ok(())
}

// 本机侧栏用数字 ID，跨端必须通过同一个项目的 UID。
fn project_toggles(tx: &rusqlite::Connection, v: &Value, encode: bool) -> Result<Option<Value>> {
    let Some(text) = v.as_str() else {
        return Ok(Some(Value::Null));
    };
    let Ok(values) = serde_json::from_str::<BTreeMap<String, bool>>(text) else {
        return Ok(None);
    };
    let mut mapped = BTreeMap::new();
    let mut ids = BTreeMap::new();
    let mut stmt = tx.prepare("SELECT id FROM project")?;
    for row in stmt.query_map([], |r| r.get::<_, i64>(0))? {
        let id = row?.to_string();
        let Some(uid) = db::kv_json::<String>(tx, &format!("project-uid/{id}"))? else {
            return Ok(None);
        };
        if encode {
            ids.insert(id, uid);
        } else {
            ids.insert(uid, id);
        }
    }
    for (key, value) in values {
        if matches!(
            key.as_str(),
            "groups" | "tasks" | "pinnedProjects" | "pinned"
        ) {
            mapped.insert(key, value);
        } else if let Some(target) = ids.get(&key) {
            mapped.insert(target.clone(), value);
        } else if !encode && crate::ids::is_sid(&key) {
            return Ok(None);
        }
    }
    if mapped.is_empty() {
        return Ok(Some(Value::Null));
    }
    Ok(Some(Value::String(serde_json::to_string(&mapped)?)))
}

pub type SavedPaths = BTreeMap<String, String>;
pub(super) fn valid_paths(v: &Value) -> bool {
    v.is_null()
        || v.as_object().is_some_and(|o| {
            o.iter().all(|(k, v)| {
                k.split_once(':').is_some_and(|(blob, path)| {
                    crate::ids::is_digest(blob) && crate::portable::is_ref_path(path)
                }) && v.as_str().is_some_and(crate::portable::is_ref_path)
            })
        })
}

pub(crate) fn exchange_paths(
    ctx: &Ctx,
    s: &Settings,
    chat: &str,
    input: SavedPaths,
) -> Result<(SavedPaths, bool)> {
    let mut report = FilesReport::default();
    let mut changes = SavedPaths::new();
    db::write(ctx.db(), |tx| {
        if !eligible(tx, s, "desktop", chat)? {
            return Ok(());
        }
        let Some(session) = map::session_map_by_key(tx, "desktop", chat)? else {
            return Ok(());
        };
        let mut valid = std::collections::BTreeSet::new();
        for msg in map::session_msg_maps(tx, session.session_id)? {
            if let Some(refs) = crate::wire::StoredRefs::parse(msg.refs.as_deref()) {
                for f in refs.files {
                    valid.insert(format!("{}:{}", f.blob, f.path));
                }
            }
        }
        let domain = if chat.starts_with("bot-") {
            "bot-path"
        } else {
            "saved-path"
        };
        let mut table = records::Table {
            conn: tx,
            settings: s,
            domain,
            reload: Reload::Documents,
            report: &mut report,
        };
        let mut local: SavedPaths = input
            .into_iter()
            .filter(|(k, _)| valid.contains(k))
            .collect();
        // 另一端的文件还没到达时不能仅凭本机缺失就撤销其保存路径。
        if let Some(row) = db::state_get(
            tx,
            records::BASE,
            &format!("{domain}/local/{}/{}", session.sid, session.session_id),
        )? {
            for (key, path) in row.json::<SavedPaths>().unwrap_or_default() {
                if valid.contains(&key) && !local.contains_key(&key) {
                    changes.insert(key.clone(), path.clone());
                    local.insert(key, path);
                }
            }
        }
        let value = if local.is_empty() {
            Value::Null
        } else {
            serde_json::to_value(&local)?
        };
        if !valid_paths(&value) {
            return Ok(());
        }
        table.session(&session, value, |v| {
            local = if v.is_null() {
                Default::default()
            } else {
                serde_json::from_value(v.clone())?
            };
            local.retain(|key, _| valid.contains(key));
            changes = local.clone();
            Ok(true)
        })?;
        if !local.is_empty() {
            tx.execute(
                "UPDATE sync_state SET value=?1 WHERE scope=?2 AND key=?3",
                rusqlite::params![
                    serde_json::to_string(&local)?,
                    records::BASE,
                    format!("{domain}/local/{}/{}", session.sid, session.session_id)
                ],
            )?;
        }
        Ok(())
    })?;
    Ok((changes, report.published > 0))
}

pub type Prefs = BTreeMap<String, Option<String>>;
pub(crate) fn exchange(ctx: &Ctx, s: &Settings, input: Prefs) -> Result<(Prefs, bool)> {
    let mut report = FilesReport::default();
    let mut changes = Prefs::new();
    db::write(ctx.db(), |tx| {
        let mut table = records::Table {
            conn: tx,
            settings: s,
            domain: "preference",
            reload: Reload::Projects,
            report: &mut report,
        };
        for (key, raw) in input {
            if key == "rclaw_workflow_dismissed" && !s.scopes.workflows {
                continue;
            }
            let project = key == "rclaw_sidebar_projects";
            let mut value = json!(raw);
            if project {
                if !s.scopes.projects {
                    continue;
                }
                let Some(mapped) = project_toggles(tx, &value, true)? else {
                    continue;
                };
                value = mapped;
            }
            if validate(&key, &value).is_err() {
                continue;
            }
            table.sync(&key, value, |v| {
                let mapped;
                let v = if project {
                    let Some(local) = project_toggles(tx, v, false)? else {
                        return Ok(false);
                    };
                    mapped = local;
                    &mapped
                } else {
                    v
                };
                changes.insert(key.clone(), v.as_str().map(String::from));
                Ok(true)
            })?;
        }
        Ok(())
    })?;
    Ok((changes, report.published > 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Device;
    use rclaw_core::{Message, Role};

    #[test]
    fn sidebar_toggles_follow_project_identity_across_devices() {
        use rclaw_store::project::ProjectStore;
        let (mut a, mut b) = (Device::new(), Device::new());
        for d in [&mut a, &mut b] {
            d.settings.scopes.projects = true;
            d.settings.scopes.preferences = true;
        }
        let pa = ProjectStore::new(a.ctx.db().clone());
        let pb = ProjectStore::new(b.ctx.db().clone());
        let first = pa.create("项目", None).unwrap();
        pb.create("另一组", None).unwrap();
        records::exchange(&a, &b);
        let id = pb
            .list(false)
            .unwrap()
            .into_iter()
            .find(|p| p.name == "项目")
            .unwrap()
            .id;
        assert_ne!(id, first.id);
        let key = "rclaw_sidebar_projects";
        let pref = |id: i64| json!({id.to_string():true,"tasks":false});
        let send = Prefs::from([(key.to_string(), Some(pref(first.id).to_string()))]);
        assert!(exchange(&a.ctx, &a.settings, send).unwrap().1);
        records::exchange(&a, &b);
        let (delta, _) =
            exchange(&b.ctx, &b.settings, Prefs::from([(key.to_string(), None)])).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(delta[key].as_deref().unwrap()).unwrap(),
            pref(id)
        );
    }

    #[test]
    fn empty_chat_keeps_metadata_and_can_receive_its_first_message() {
        let (mut a, mut b) = (Device::new(), Device::new());
        for d in [&mut a, &mut b] {
            d.settings.scopes.preferences = true;
            d.settings.scopes.summaries = true;
        }
        let key = session_model_key("desktop", "empty");
        db::write(a.ctx.db(),|tx|{
            rclaw_store::session::raw::create_session(tx,"desktop","empty",123)?;
            db::kv_put_json(tx,&key,&json!({"kind":"paid","model":"example","provider":"mine","base_url":"https://private.local/","profile":true,"effort":"high"}))
        }).unwrap();
        a.ctx
            .memory
            .write_session_summary("desktop", "empty", "测试")
            .unwrap();
        records::exchange(&a, &b);
        assert!(b.sessions().session_exists("desktop", "empty").unwrap());
        let raw = db::read(b.ctx.db(), |c| db::kv_json::<Value>(c, &key))
            .unwrap()
            .unwrap();
        assert!(
            raw["base_url"].is_null()
                && raw["use_local_endpoint"] == true
                && raw["effort"] == "high"
        );
        assert!(b
            .ctx
            .memory
            .read_session_summary("desktop", "empty")
            .unwrap()
            .contains("测试"));
        b.sessions()
            .append("desktop", "empty", &Message::plain(Role::User, "第一句"))
            .unwrap();
        db::write(b.ctx.db(), |tx| Ok(sync_db::kv_del(tx, &key)?)).unwrap();
        records::exchange(&b, &a);
        assert!(db::read(a.ctx.db(), |c| db::kv_json::<Value>(c, &key))
            .unwrap()
            .is_none());
        assert_eq!(
            db::read(a.ctx.db(), |c| Ok(c.query_row(
                "SELECT COUNT(*) FROM message",
                [],
                |r| r.get::<_, i64>(0)
            )?))
            .unwrap(),
            1
        );
    }
}
