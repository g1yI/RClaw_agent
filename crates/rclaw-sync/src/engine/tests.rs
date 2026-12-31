//! 引擎的端到端测试：两台「设备」各有自己的数据根，经同一个本机目录（`file` 后端）同步。
//! 引擎跑在自己的线程上，所以这里用真实的时钟，靠轮询等结果。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rclaw_core::{Message, Role};
use rclaw_store::{Layout, MemoryStore, SessionStore};

use super::*;
use crate::NoGate;

/// 把引擎发出的事件记下来。
#[derive(Default)]
struct Recorder(Mutex<Vec<SyncEvent>>);

impl SyncHost for Recorder {
    fn emit(&self, event: SyncEvent) {
        lock(&self.0).push(event);
    }
}

struct Rig {
    engine: SyncEngine,
    sessions: SessionStore,
    events: Arc<Recorder>,
    dir: tempfile::TempDir,
}

impl Rig {
    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn agent(&self) -> PathBuf {
        self.dir.path().join("agent")
    }
}

fn config_for(storage: &Path, name: &str, enabled: bool) -> SyncConfig {
    let mut config = SyncConfig {
        enabled,
        device_name: name.into(),
        transport: "file".into(),
        ..Default::default()
    };
    config.file.dir = storage.to_string_lossy().into_owned();
    config
}

fn engine_on(
    root: &Path,
    sessions: &SessionStore,
    events: Arc<Recorder>,
    config: SyncConfig,
) -> SyncEngine {
    SyncEngine::new(
        SyncDeps {
            sessions: sessions.clone(),
            data_root: root.to_path_buf(),
            memory: MemoryStore::new(sessions.layout().clone()),
            gate: Arc::new(NoGate),
            host: events,
            cron: None,
            skills: None,
            platform: "test".into(),
            version: "0.0.0".into(),
            sessions_supported: true,
            low_memory: false,
            refresh_config: None,
        },
        config,
    )
}

fn rig_with(config: SyncConfig) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path().join("agent"));
    rclaw_store::fs::init_layout(&layout).unwrap();
    let sessions = SessionStore::open(layout).unwrap();
    let events = Arc::new(Recorder::default());
    let engine = engine_on(dir.path(), &sessions, events.clone(), config);
    engine.start();
    Rig {
        engine,
        sessions,
        events,
        dir,
    }
}

fn rig(storage: &Path, name: &str) -> Rig {
    rig_with(config_for(storage, name, true))
}

fn say(rig: &Rig, chat_id: &str, role: Role, text: &str) {
    rig.sessions
        .append("desktop", chat_id, &Message::plain(role, text))
        .unwrap();
}

fn texts(rig: &Rig, chat_id: &str) -> Vec<String> {
    rig.sessions
        .load_all("desktop", chat_id)
        .unwrap_or_default()
        .iter()
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| block.as_text())
                .collect::<String>()
        })
        .collect()
}

/// 等到 `done` 成立（最多 `secs` 秒）。
async fn wait_for(what: &str, secs: u64, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "等不到：{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 让这些引擎轮流同步，直到 `done` 成立。
async fn sync_until(what: &str, engines: &[&SyncEngine], done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        for engine in engines {
            engine.sync_now().await.unwrap();
        }
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "同步之后仍然等不到：{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 建一个空间、两台设备都加入。
async fn paired(storage: &Path) -> (Rig, Rig) {
    let a = rig(storage, "甲");
    let b = rig(storage, "乙");
    a.engine.create_space().await.unwrap();
    a.engine.sync_now().await.unwrap();
    let code = a.engine.pairing_code(false).await.unwrap();
    let joined = b.engine.join_space(&code).await.unwrap();
    assert!(joined.enabled);
    (a, b)
}

#[tokio::test]
async fn a_disabled_engine_starts_nothing_and_touches_nothing() {
    let storage = tempfile::tempdir().unwrap();
    let off = rig_with(config_for(storage.path(), "甲", false));
    assert_eq!(off.engine.status().state, "off");
    assert!(off.engine.sync_now().await.is_err());
    // 发送前的钩子马上返回。
    let started = Instant::now();
    off.engine.presend("desktop", "c1", "你好").await;
    assert!(started.elapsed() < Duration::from_millis(500));
    off.engine.notify(Trigger::Foreground);
    // 没有同步目录，库里也没有同步表。
    assert!(!off.root().join("sync").exists());
    let tables = db::read(off.sessions.db(), |conn| {
        Ok(sync_db::sync_tables_exist(conn)?)
    })
    .unwrap();
    assert!(!tables);
}

#[test]
fn bundle_export_rejects_a_recreated_session_with_the_same_chat_id() {
    let a = rig_with(SyncConfig::default());
    let chat = "mc-1-1";
    say(&a, chat, Role::User, "original");
    let export = |id| a.engine.export_session_checked("desktop", chat, Some(id));
    let row_id = || a.sessions.session_row_id("desktop", chat).unwrap().unwrap();
    let original = row_id();
    assert!(export(original).unwrap().contains("original"));
    assert!(a.engine.delete_session("desktop", chat, true).unwrap());
    assert!(export(original).is_err());
    say(&a, chat, Role::User, "replacement");
    assert!(export(original).is_err());
    assert!(export(row_id()).unwrap().contains("replacement"));
}

#[tokio::test]
async fn two_devices_exchange_and_continue_a_session() {
    let storage = tempfile::tempdir().unwrap();
    let (a, b) = paired(storage.path()).await;
    say(&a, "c1", Role::User, "一");
    say(&a, "c1", Role::Assistant, "二");
    sync_until("乙看到甲的会话", &[&a.engine, &b.engine], || {
        texts(&b, "c1") == ["一", "二"]
    })
    .await;
    let id = *a
        .engine
        .message_edits("c1", None, None)
        .unwrap()
        .keys()
        .next()
        .unwrap();
    for value in [Some("已更正".to_owned()), Some(String::new()), None] {
        a.engine
            .message_edits("c1", None, Some((id, value.clone())))
            .unwrap();
        sync_until("更正、撤回、恢复", &[&a.engine, &b.engine], || {
            b.engine
                .message_edits("c1", None, None)
                .unwrap()
                .values()
                .next()
                == Some(&value)
        })
        .await;
        assert_eq!(texts(&b, "c1"), ["一", "二"]);
    }
    // 乙续写，甲看到。
    say(&b, "c1", Role::User, "三");
    sync_until("甲看到乙的续写", &[&b.engine, &a.engine], || {
        texts(&a, "c1") == ["一", "二", "三"]
    })
    .await;

    let status = a.engine.status();
    assert!(
        matches!(status.state.as_str(), "idle" | "syncing"),
        "{}",
        status.state
    );
    assert!(status.space_id.is_some());
    assert_eq!(status.devices.len(), 2);
    assert_eq!(status.devices[0].name, "甲");
    assert_eq!(status.devices[1].name, "乙");
    assert!(status.last_sync_ms > 0);
    // 两边的会话列表都收到过「有会话变了」的事件。
    let got_sessions = |rig: &Rig| {
        lock(&rig.events.0)
            .iter()
            .any(|event| matches!(event, SyncEvent::Sessions { .. }))
    };
    assert!(got_sessions(&a) && got_sessions(&b));
    let marks = b.engine.session_marks().unwrap();
    assert!(marks.iter().any(|mark| mark.chat_id == "c1" && mark.synced));
}

#[tokio::test]
async fn new_scopes_catch_up_after_opt_in_and_daily_deletion_reaches_a_late_joiner() {
    use rclaw_store::{project::ProjectStore, web_store::FreeMultiStore};
    let storage = tempfile::tempdir().unwrap();
    let all = |name: &str| {
        let mut config = config_for(storage.path(), name, true);
        config.scopes = crate::config::SCOPE_NAMES
            .iter()
            .filter(|&&s| s != "attachments")
            .map(|s| s.to_string())
            .collect();
        config
    };
    let a = rig_with(all("甲"));
    let b = rig(storage.path(), "乙");
    a.engine.create_space().await.unwrap();
    let code = a.engine.pairing_code(false).await.unwrap();
    b.engine.join_space(&code).await.unwrap();
    let (ma, mb) = (
        MemoryStore::new(a.sessions.layout().clone()),
        MemoryStore::new(b.sessions.layout().clone()),
    );
    let (pa, pb) = (
        ProjectStore::new(a.sessions.db().clone()),
        ProjectStore::new(b.sessions.db().clone()),
    );
    let (ca, cb) = (
        FreeMultiStore::new(a.sessions.clone()),
        FreeMultiStore::new(b.sessions.clone()),
    );
    say(&a, "c1", Role::User, "会话");
    say(&a, "bot-writer", Role::User, "私聊");
    let project = pa.create("分组", None).unwrap();
    let id = a.sessions.session_row_id("desktop", "c1").unwrap().unwrap();
    pa.set_member(Some(project.id), "desktop", "c1", id, None)
        .unwrap();
    ca.create_chat("mc-1", "对比", 1).unwrap();
    ma.write_session_summary("desktop", "c1", "摘要").unwrap();
    let day = "2024-03-01";
    ma.edit_daily(day, None, Some("初稿")).unwrap();
    a.engine
        .cron_result("desktop", "cron", "job", "检查", "已完成", true)
        .unwrap();
    sync_until(
        "默认范围只收到普通会话和笔记",
        &[&a.engine, &b.engine],
        || mb.read_daily(day).unwrap().is_some() && !texts(&b, "c1").is_empty(),
    )
    .await;
    assert!(pb.list(false).unwrap().is_empty());
    assert!(cb.get_chat("mc-1").unwrap().is_none());
    assert!(mb.summary_files().unwrap().is_empty());
    assert!(texts(&b, "bot-writer").is_empty());
    assert!(b
        .engine
        .execution_history("cron-result", 0)
        .unwrap()
        .is_empty());

    b.sessions.db().with(|c| {
        for needle in ["摘要", "分组", "已完成", "对比", "私聊"] {
            let found:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM sync_state WHERE scope='record' AND instr(value,?1)>0 UNION ALL SELECT 1 FROM sync_inbox WHERE instr(op,?1)>0)", [needle], |r|r.get(0))?;
            assert!(!found, "未开启范围留有明文 {needle}");
        }
        Ok(())
    }).unwrap();

    b.engine.apply_config(all("乙")).unwrap();
    sync_until(
        "打开范围后补齐项目、对比、私聊、摘要和历史",
        &[&a.engine, &b.engine],
        || {
            pb.list(false).unwrap().iter().any(|p| p.members.len() == 1)
                && cb.get_chat("mc-1").unwrap().is_some()
                && texts(&b, "bot-writer") == ["私聊"]
                && mb
                    .read_session_summary("desktop", "c1")
                    .unwrap()
                    .contains("摘要")
                && !b
                    .engine
                    .execution_history("cron-result", 0)
                    .unwrap()
                    .is_empty()
        },
    )
    .await;
    mb.edit_daily(day, mb.read_daily(day).unwrap().as_deref(), Some("改稿"))
        .unwrap();
    sync_until("编辑回传", &[&b.engine, &a.engine], || {
        ma.read_daily(day)
            .unwrap()
            .is_some_and(|t| t.contains("改稿"))
    })
    .await;
    ma.edit_daily(day, ma.read_daily(day).unwrap().as_deref(), None)
        .unwrap();
    sync_until("按日期删除", &[&a.engine, &b.engine], || {
        mb.read_daily(day).unwrap().is_none()
    })
    .await;
    let c = rig_with(all("丙"));
    c.engine.join_space(&code).await.unwrap();
    let mc = MemoryStore::new(c.sessions.layout().clone());
    sync_until("新设备已读取历史", &[&c.engine], || {
        !texts(&c, "bot-writer").is_empty()
            && !c
                .engine
                .execution_history("cron-result", 0)
                .unwrap()
                .is_empty()
    })
    .await;
    c.engine.sync_now().await.unwrap();
    assert!(mc.read_daily(day).unwrap().is_none());
}

#[tokio::test]
async fn parallel_members_and_summaries_sync_actions_and_respect_purge() {
    use rclaw_store::session::{BulkOutcome, BulkPinGuard};
    use rclaw_store::web_store::FreeMultiStore;
    let storage = tempfile::tempdir().unwrap();
    let (a, b) = paired(storage.path()).await;
    for device in [&a, &b] {
        let mut config = device.engine.config();
        config
            .scopes
            .extend(["comparisons".into(), "recycle_bin".into()]);
        device.engine.apply_config(config).unwrap();
    }
    let group = "ms-123-abcdef";
    let member = "ms-123-abcdef-1";
    let keep = "ms-123-abcdef-2";
    let summary = "ms-123-abcdef-s-standard-456-abcdef012345";
    let targets = [(member, "新成员名"), (summary, "新总结名")];
    let members = |device: &Rig| {
        FreeMultiStore::new(device.sessions.clone())
            .participants(group)
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect::<Vec<_>>()
    };
    FreeMultiStore::new(a.sessions.clone())
        .create_session_group(group, "并行", 2, 1)
        .unwrap();
    for id in [member, keep, summary] {
        say(&a, id, Role::User, id);
    }
    sync_until(
        "分组和独立总结到达乙",
        &[&a.engine, &b.engine],
        || {
            members(&b) == [member, keep]
                && [member, keep, summary]
                    .iter()
                    .all(|&id| texts(&b, id) == [id])
        },
    )
    .await;

    for (id, title) in targets {
        a.sessions.set_session_title("desktop", id, title).unwrap();
    }
    for (from, to, archived) in [(&a, &b, true), (&b, &a, false)] {
        let stale = if archived { member } else { summary };
        let row = to
            .sessions
            .session_row_id("desktop", stale)
            .unwrap()
            .unwrap();
        for (id, _) in targets {
            assert!(from.sessions.set_archived("desktop", id, archived).unwrap());
        }
        sync_until(
            "改名、归档和恢复",
            &[&from.engine, &to.engine],
            || {
                targets.iter().all(|&(id, title)| {
                    to.sessions.session_title("desktop", id).unwrap().as_deref() == Some(title)
                        && to
                            .sessions
                            .session_summary("desktop", id)
                            .unwrap()
                            .is_some_and(|s| s.archived == archived)
                })
            },
        )
        .await;
        assert_eq!(members(to), [member, keep]);
        // 归档或恢复已从另一台设备合入。同一行的旧删除确认不再有效，回收站也不留副本。
        assert_eq!(
            to.sessions.session_row_id("desktop", stale).unwrap(),
            Some(row)
        );
        assert_eq!(
            to.engine
                .delete_session_bulk_checked(
                    "desktop",
                    stale,
                    !archived,
                    row,
                    BulkPinGuard::ExpectedArchived(!archived),
                    false,
                )
                .unwrap(),
            BulkOutcome::Missing
        );
        assert!(to.engine.trash_list().is_empty());
        assert_eq!(texts(to, stale), [stale]);
    }

    for (id, purge) in [(member, false), (summary, true)] {
        let row = a.sessions.session_row_id("desktop", id).unwrap().unwrap();
        assert!(a
            .engine
            .delete_session_checked("desktop", id, purge, row)
            .unwrap());
        sync_until("仅删除目标会话", &[&a.engine, &b.engine], || {
            members(&b) == [keep] && !b.sessions.session_exists("desktop", id).unwrap()
        })
        .await;
        for device in [&a, &b] {
            assert_eq!(members(device), [keep]);
            assert_eq!(texts(device, keep), [keep]);
            assert_eq!(
                device.sessions.session_exists("desktop", summary).unwrap(),
                !purge
            );
            let trash = device.engine.trash_list();
            assert_eq!(trash.len(), 1);
            assert_eq!(trash[0].chat_id, member);
        }
    }
}

#[tokio::test]
async fn deleting_a_session_reaches_the_other_device_and_its_trash() {
    let storage = tempfile::tempdir().unwrap();
    let (a, b) = paired(storage.path()).await;
    for device in [&a, &b] {
        let mut config = device.engine.config();
        config
            .scopes
            .extend(["summaries".into(), "projects".into(), "recycle_bin".into()]);
        device.engine.apply_config(config).unwrap();
    }
    say(&a, "c1", Role::User, "要删的");
    let pa = rclaw_store::project::ProjectStore::new(a.sessions.db().clone());
    let pb = rclaw_store::project::ProjectStore::new(b.sessions.db().clone());
    let ma = MemoryStore::new(a.sessions.layout().clone());
    let mb = MemoryStore::new(b.sessions.layout().clone());
    let p = pa.create("资料", None).unwrap();
    pa.set_member(
        Some(p.id),
        "desktop",
        "c1",
        a.sessions.session_row_id("desktop", "c1").unwrap().unwrap(),
        None,
    )
    .unwrap();
    ma.write_session_summary("desktop", "c1", "删除前摘要")
        .unwrap();
    say(&a, "keep", Role::User, "留着的");
    sync_until("乙收到两个会话", &[&a.engine, &b.engine], || {
        texts(&b, "c1").len() == 1
            && texts(&b, "keep").len() == 1
            && mb
                .read_session_summary("desktop", "c1")
                .unwrap()
                .contains("删除前摘要")
            && pb.list(false).unwrap().iter().any(|p| p.members.len() == 1)
    })
    .await;

    assert!(a.engine.delete_session("desktop", "c1", false).unwrap());
    sync_until("删除传到乙", &[&a.engine, &b.engine], || {
        texts(&b, "c1").is_empty()
    })
    .await;
    assert_eq!(texts(&b, "keep"), ["留着的"]);
    // 两边各留了一份在回收站，可以恢复。
    assert_eq!(a.engine.trash_list().len(), 1);
    let kept = b.engine.trash_list();
    assert_eq!(kept.len(), 1);
    assert!(ma.read_session_summary("desktop", "c1").unwrap().is_empty());
    assert!(mb.read_session_summary("desktop", "c1").unwrap().is_empty());
    let c = rig(storage.path(), "丙");
    let mut config = c.engine.config();
    config
        .scopes
        .extend(["projects".into(), "recycle_bin".into()]);
    c.engine.apply_config(config.clone()).unwrap();
    let code = a.engine.pairing_code(false).await.unwrap();
    c.engine.join_space(&code).await.unwrap();
    sync_until(
        "新加入的设备也能取回回收站",
        &[&a.engine, &b.engine, &c.engine],
        || !c.engine.trash_list().is_empty(),
    )
    .await;
    assert_eq!(c.engine.trash_list().len(), 1);
    assert_eq!(b.engine.trash_list().len(), 1);
    assert!(db::read(c.sessions.db(), |tx| db::state_keys(
        tx,
        "record",
        "trash-summary/"
    ))
    .unwrap()
    .is_empty());
    config.scopes.push("summaries".into());
    c.engine.apply_config(config).unwrap();
    sync_until(
        "补发回收站的可选摘要",
        &[&a.engine, &c.engine],
        || {
            !db::read(c.sessions.db(), |tx| {
                db::state_keys(tx, "record", "trash-summary/")
            })
            .unwrap()
            .is_empty()
        },
    )
    .await;
    assert_eq!(
        c.engine.trash_list().len(),
        1,
        "补发摘要不应重复生成回收站包"
    );
    let restored = c
        .engine
        .trash_restore(&c.engine.trash_list()[0].id)
        .unwrap();
    assert_eq!(restored.messages, 1);
    assert_eq!(
        rclaw_store::project::ProjectStore::new(c.sessions.db().clone())
            .list(false)
            .unwrap()[0]
            .members
            .len(),
        1
    );
    assert!(c.engine.trash_list().is_empty());
    sync_until(
        "恢复会话关联的项目和摘要",
        &[&c.engine, &b.engine, &a.engine],
        || {
            a.engine.trash_list().is_empty()
                && b.engine.trash_list().is_empty()
                && ma
                    .read_session_summary("desktop", "c1")
                    .unwrap()
                    .contains("删除前摘要")
                && pa.get(p.id).unwrap().members.len() == 1
        },
    )
    .await;
}

#[tokio::test]
async fn pausing_stops_rounds_until_resumed() {
    let storage = tempfile::tempdir().unwrap();
    let (a, b) = paired(storage.path()).await;
    b.engine.set_paused(true).await.unwrap();
    assert_eq!(b.engine.status().state, "paused");
    assert!(b.engine.sync_now().await.is_err());
    say(&a, "c1", Role::User, "暂停期间发的");
    a.engine.sync_now().await.unwrap();
    a.engine.sync_now().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(texts(&b, "c1").is_empty());

    b.engine.set_paused(false).await.unwrap();
    sync_until("恢复之后收到", &[&a.engine, &b.engine], || {
        texts(&b, "c1") == ["暂停期间发的"]
    })
    .await;
}

#[tokio::test]
async fn a_second_engine_on_the_same_data_root_stands_by_then_takes_over() {
    let storage = tempfile::tempdir().unwrap();
    let first = rig(storage.path(), "甲");
    wait_for("第一个引擎就绪", 10, || {
        first.engine.status().state == "setup"
    })
    .await;
    let second = engine_on(
        first.root(),
        &first.sessions,
        Arc::new(Recorder::default()),
        config_for(storage.path(), "甲", true),
    );
    second.start();
    wait_for("第二个引擎待命", 10, || {
        second.status().state == "standby"
    })
    .await;
    assert!(second.create_space().await.is_err());
    // 第一个停了，第二个接手。
    first.engine.stop();
    wait_for("第二个引擎接手", 45, || {
        second.status().state == "setup"
    })
    .await;
    second.create_space().await.unwrap();
    second.sync_now().await.unwrap();
}

/// 面板上的「重试」是把现有的配置再交一遍：没连上同步空间的引擎线程收到就再试一次；
/// 线程自己退出了的（里面出了没料到的错），换一条新的。用户点名要做的操作也会换。
#[tokio::test]
async fn retrying_reopens_and_replaces_an_engine_thread_that_died() {
    let storage = tempfile::tempdir().unwrap();
    let first = rig(storage.path(), "甲");
    wait_for("第一个引擎就绪", 10, || {
        first.engine.status().state == "setup"
    })
    .await;
    let config = config_for(storage.path(), "甲", true);
    let second = engine_on(
        first.root(),
        &first.sessions,
        Arc::new(Recorder::default()),
        config.clone(),
    );
    second.start();
    wait_for("第二个引擎待命", 10, || {
        second.status().state == "standby"
    })
    .await;
    // 等它过了「很快再试一次」的那一下：此后它自己要隔半分钟才再试。
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(second.status().state, "standby");
    first.engine.stop();
    let deadline = Instant::now() + Duration::from_secs(10);
    while second.status().state != "setup" {
        assert!(Instant::now() < deadline, "重试没有让待命的引擎接手");
        match second.apply_config(config.clone()) {
            Ok(()) => {}
            // 待命的引擎接手时会持有存储协议锁读盘，正好撞上就是「正在保存」：
            // 下一次轮询重试即可，别的错误照样算失败。
            Err(error) if error.to_string().contains("正在保存") => {}
            Err(error) => panic!("重试发布失败: {error}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let crash = |engine: &SyncEngine| {
        let (commands, _) = engine.live(false).unwrap();
        commands.send(Cmd::Crash).unwrap();
    };
    let stopped = |engine: &SyncEngine| {
        let status = engine.status();
        status.state == "error"
            && status.space_id.is_none()
            && status
                .message
                .is_some_and(|message| message.contains("意外停止"))
    };
    crash(&second);
    wait_for("面板上说明引擎停了", 10, || stopped(&second)).await;
    // 不是用户点名的动静，不会马上把刚起来就出错的线程再拉起来。
    second.notify(Trigger::Focus);
    second.presend("desktop", "c1", "你好").await;
    assert!(stopped(&second));
    // 「重试」换上一条新的线程。
    second.apply_config(config.clone()).unwrap();
    wait_for("新的引擎线程就绪", 10, || {
        second.status().state == "setup"
    })
    .await;

    // 用户点名要做的操作也会换：这里直接创建空间。
    crash(&second);
    wait_for("面板上说明引擎停了", 10, || stopped(&second)).await;
    second.create_space().await.unwrap();
    second.sync_now().await.unwrap();
    assert!(second.status().space_id.is_some());
}

#[tokio::test]
async fn attachments_upload_after_the_backlog_choice_and_download_on_request() {
    let storage = tempfile::tempdir().unwrap();
    let with_attachments = |name: &str| {
        let mut config = config_for(storage.path(), name, true);
        config.scopes.push("attachments".into());
        config
    };
    let a = rig_with(with_attachments("甲"));
    let b = rig_with(with_attachments("乙"));
    // 开启同步之前就有的会话和附件：算存量。
    std::fs::create_dir_all(a.agent().join("uploads")).unwrap();
    std::fs::write(a.agent().join("uploads").join("a.txt"), b"hello").unwrap();
    say(&a, "c1", Role::User, "请看 uploads/a.txt");
    a.engine.create_space().await.unwrap();
    let code = a.engine.pairing_code(false).await.unwrap();
    b.engine.join_space(&code).await.unwrap();
    // 首次同步做完之后，面板上问存量附件传不传。
    sync_until("甲提示有存量附件", &[&a.engine], || {
        a.engine.status().backlog_bytes == 5
    })
    .await;
    a.engine.set_backlog(Backlog::All).await.unwrap();
    wait_for("甲传完附件", 20, || {
        let status = a.engine.status();
        status.uploads == 0 && status.backlog_bytes == 0
    })
    .await;

    sync_until(
        "乙看到会话和附件占位",
        &[&a.engine, &b.engine],
        || {
            b.engine
                .attachments("desktop", "c1")
                .is_ok_and(|list| list.len() == 1)
        },
    )
    .await;
    let listed = b.engine.attachments("desktop", "c1").unwrap();
    assert_eq!(listed[0].path, "uploads/a.txt");
    assert_eq!(listed[0].state, "remote");
    assert!(!listed[0].path_present);
    assert!(!b.agent().join("uploads").join("a.txt").exists());

    b.engine.fetch_attachment(&listed[0].blob, None).unwrap();
    wait_for("乙取回附件", 20, || {
        b.agent().join("uploads").join("a.txt").is_file()
    })
    .await;
    assert_eq!(
        std::fs::read(b.agent().join("uploads").join("a.txt")).unwrap(),
        b"hello"
    );
    let blob = listed[0].blob.clone();
    wait_for("乙收到取回完成的事件", 10, || {
        lock(&b.events.0).iter().any(|event| {
            matches!(
                event,
                SyncEvent::Attachment {
                    blob: got,
                    error: None,
                    placed: true,
                    ..
                } if *got == blob
            )
        })
    })
    .await;
    let landed = b.engine.attachments("desktop", "c1").unwrap();
    assert_eq!(landed[0].state, "local");
    // 取回到原位置之后，界面按工作区路径出的卡就能直接打开了。
    assert!(landed[0].path_present);

    // 就地把同名文件改成别的内容（长度不变）：内容已经不是登记的那份，不能再当本机有
    // 打开（否则看到的是另一个文件）；界面给「重新下载」，取回时落到同步缓存。
    std::fs::write(b.agent().join("uploads").join("a.txt"), b"HELLO").unwrap();
    let tampered = b.engine.attachments("desktop", "c1").unwrap();
    assert_eq!(tampered[0].state, "changed");
    assert!(!tampered[0].path_present);
}

#[tokio::test]
async fn joining_without_an_engine_saves_the_key_for_the_next_start() {
    let storage = tempfile::tempdir().unwrap();
    let a = rig(storage.path(), "甲");
    a.engine.create_space().await.unwrap();
    let code = a.engine.pairing_code(false).await.unwrap();

    // 命令行加入：没有引擎在跑。
    let dir = tempfile::tempdir().unwrap();
    let config = config_for(storage.path(), "终端", false);
    // 本机目录做存储不需要密码；WebDAV 填了用户名而本机没存密码、配对码里又没带，就得问。
    assert!(!join_needs_secret(dir.path(), &config, &code).unwrap());
    let mut dav = config.clone();
    dav.transport = "webdav".into();
    dav.webdav.username = "me".into();
    assert!(join_needs_secret(dir.path(), &dav, &code).unwrap());
    assert!(join_needs_secret(dir.path(), &dav, "不是配对码").is_err());

    let joined = join_space_offline(dir.path(), &config, &code, None)
        .await
        .unwrap();
    assert!(joined.enabled);
    let saved = Secrets::load(&SyncPaths::new(dir.path())).unwrap();
    assert!(saved.is_paired());
    // 用同一个配对码再来一次不算错（上次没能把配置写回去时用得上）；换一个空间才拒绝。
    assert!(join_space_offline(dir.path(), &config, &code, None)
        .await
        .is_ok());
    let other = PairingCode {
        space_id: crate::secrets::new_space_id(),
        key: saved.key.clone(),
        storage: None,
    }
    .encode()
    .unwrap();
    assert!(join_space_offline(dir.path(), &config, &other, None)
        .await
        .is_err());
    // 错的配对码进不来。
    assert!(
        join_space_offline(dir.path(), &config, "rclaw-pair-v1.abc", None)
            .await
            .is_err()
    );
    // 有引擎在跑的数据目录：让用户到那个进程里去加入。
    assert!(join_space_offline(a.root(), &config, &code, None)
        .await
        .is_err());
}

#[cfg(feature = "gbrain")]
#[tokio::test]
async fn knowledge_two_devices_filter_download_delete_restore_and_catch_up() {
    use rclaw_gbrain::{replica::Store, BrainEngine, GBrainConfig, SqliteEngine};
    let storage = tempfile::tempdir().unwrap();
    let (a, b) = paired(storage.path()).await;
    let open = |rig: &Rig| {
        let path = rig.root().join("brain.db");
        let mut engine = SqliteEngine::with_config(&path, GBrainConfig::default());
        engine.connect().unwrap();
        engine.init_schema().unwrap();
        let store = Arc::new(Store::new(&path, rig.root(), &GBrainConfig::default()));
        store.register(rig.root());
        (engine, store)
    };
    let (source, source_store) = open(&a);
    let (dest, _dest_store) = open(&b);
    let (ca, cb) = (source.connection().unwrap(), dest.connection().unwrap());
    let original = b"original file for sync".repeat(8192);
    let path = a.root().join("artifacts").join("paper.txt");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, &original).unwrap();
    ca.execute_batch(
        "INSERT INTO kb_libraries(id,name) VALUES(17,'share'),(18,'private');
        INSERT INTO pages(slug,compiled_truth) VALUES('notes/first','remote page');
        INSERT INTO tags(page_id,tag) SELECT id,'first' FROM pages;
         UPDATE kb_libraries SET chunk_size=992,chunk_overlap=12,rerank_enabled=0 WHERE id=17;
         INSERT INTO kb_folders(id,library_id,name) VALUES(21,17,'work');",
    )
    .unwrap();
    ca.execute("INSERT INTO kb_documents(library_id,folder_id,original_name,storage_path,content_hash,extension,mime_type,current_version_id,summary) VALUES(17,21,'paper.txt',?1,?2,'txt','text/plain',99,?3)",
        rusqlite::params![path.to_string_lossy(),crate::crypto::sha256_hex(&original),"summary".repeat(10_000)]).unwrap();
    ca.execute(
        "INSERT INTO kb_document_versions(id,document_id) SELECT 99,id FROM kb_documents",
        [],
    )
    .unwrap();
    ca.execute_batch("INSERT INTO source_artifacts(id,artifact_uid,sha256,original_name,extension,storage_path)
        SELECT 61,'artifact-a',content_hash,original_name,extension,storage_path FROM kb_documents;
        INSERT INTO artifact_occurrences(occurrence_uid,artifact_id,library_id) VALUES('shared',61,17),('other',61,18);
        INSERT INTO artifact_projections(artifact_id,occurrence_id,projection_type,projection_key,projection_ref)
        SELECT 61,o.id,'kb_document','library:17','kb_document:'||d.id FROM kb_documents d JOIN artifact_occurrences o ON d.library_id=o.library_id;").unwrap();
    let selected = source_store
        .libraries()
        .unwrap()
        .into_iter()
        .find(|(_, n)| n == "share")
        .unwrap()
        .0;
    let enable = |r: &Rig| {
        let mut cfg = r.engine.config();
        cfg.scopes.push("gbrain".into());
        cfg.gbrain_libraries = vec![selected.clone()];
        r.engine.apply_config(cfg).unwrap();
    };
    let count =
        |c: &rusqlite::Connection, sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let pair = [&a.engine, &b.engine];
    enable(&a);
    for _ in 0..3 {
        for e in pair {
            e.sync_now().await.unwrap();
        }
    }
    assert_eq!(count(cb, "SELECT count(*) FROM kb_documents"), 0);
    assert!(b.engine.knowledge_overview().unwrap().originals.is_empty());
    assert_eq!(
        b.sessions
            .db()
            .with(|c| Ok(count(
                c,
                "SELECT count(*) FROM sync_state WHERE value LIKE '%remote page%'"
            )))
            .unwrap(),
        0
    );
    enable(&b);
    sync_until("补齐知识库、解析结果和脑页",&pair,||{
        count(cb,"SELECT count(*) FROM kb_documents d JOIN kb_folders f ON d.folder_id=f.id WHERE length(d.summary)=70000 AND f.name='work'")==1
        && count(cb,"SELECT count(*) FROM pages WHERE slug='notes/first'")==1
    }).await;
    assert_eq!(
        count(cb, "SELECT count(*) FROM kb_libraries WHERE name='private'"),
        0
    );
    let file = || {
        cb.query_row("SELECT storage_path FROM kb_documents", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
    };
    assert!(file().is_empty());
    let view = b.engine.knowledge_overview().unwrap();
    assert_eq!(view.problem, None);
    assert_eq!(view.originals.len(), 1);
    b.engine.request_original(&view.originals[0].key).unwrap();
    sync_until("按需下载", &pair, || !file().is_empty()).await;
    assert_eq!(std::fs::read(file()).unwrap(), original);
    assert!(Path::new(&file()).starts_with(b.root()));
    assert!(b.engine.knowledge_overview().unwrap().originals.is_empty());
    assert_eq!(
        count(
            cb,
            "SELECT count(*) FROM artifact_occurrences WHERE occurrence_uid='other'"
        ),
        0
    );
    assert_eq!(count(cb,"SELECT count(*) FROM source_artifacts a JOIN kb_documents d ON d.storage_path=a.storage_path AND d.content_hash=a.sha256"),1);
    assert_eq!(count(cb,"SELECT count(*) FROM kb_libraries WHERE chunk_size=992 AND chunk_overlap=12 AND rerank_enabled=0"),1);
    let installed_path = file();
    std::fs::write(&installed_path, vec![0; original.len()]).unwrap();
    sync_until("原件损坏重新列为待下载", &pair, || {
        !b.engine.knowledge_overview().unwrap().originals.is_empty()
    })
    .await;
    let key = b.engine.knowledge_overview().unwrap().originals[0]
        .key
        .clone();
    b.engine.request_original(&key).unwrap();
    sync_until("取回受管原件", &pair, || {
        std::fs::read(&installed_path).is_ok_and(|bytes| bytes == original)
    })
    .await;
    // 乙离线期间甲多次连续发布，乙看到的是最终版本，不应误报并发冲突。
    for text in ["second", "third"] {
        ca.execute(
            "UPDATE pages SET compiled_truth=?1 WHERE slug='notes/first'",
            [text],
        )
        .unwrap();
        a.engine.sync_now().await.unwrap();
    }
    sync_until("离线后跨版本追平", &pair, || {
        count(
            cb,
            "SELECT count(*) FROM pages WHERE compiled_truth='third'",
        ) == 1
    })
    .await;
    assert_eq!(
        count(
            cb,
            "SELECT count(*) FROM pages WHERE slug LIKE 'sync-conflicts/%'"
        ),
        0
    );
    let before = b.engine.config();
    let mut no_delete = before.clone();
    no_delete.gbrain_parts.retain(|p| p != "deletions");
    b.engine.apply_config(no_delete.clone()).unwrap();
    ca.execute("DELETE FROM tags", []).unwrap();
    for _ in 0..2 {
        for e in pair {
            e.sync_now().await.unwrap();
        }
    }
    assert_eq!(count(cb, "SELECT count(*) FROM tags"), 1);
    b.engine.apply_config(before.clone()).unwrap();
    sync_until("补齐标签移除", &pair, || {
        count(cb, "SELECT count(*) FROM tags") == 0
    })
    .await;
    b.engine.apply_config(no_delete).unwrap();
    ca.execute_batch(
        "UPDATE kb_documents SET deleted_at='2025-01-01'; UPDATE pages SET deleted_at='2025-01-01'",
    )
    .unwrap();
    for _ in 0..3 {
        for e in pair {
            e.sync_now().await.unwrap();
        }
    }
    assert_eq!(
        count(
            cb,
            "SELECT count(*) FROM kb_documents WHERE deleted_at IS NULL"
        ),
        1
    );
    b.engine.apply_config(before).unwrap();
    sync_until("补齐删除", &pair, || {
        count(
            cb,
            "SELECT count(*) FROM kb_documents WHERE deleted_at IS NOT NULL",
        ) == 1
            && count(
                cb,
                "SELECT count(*) FROM pages WHERE deleted_at IS NOT NULL",
            ) == 1
    })
    .await;
    cb.execute_batch("UPDATE kb_documents SET deleted_at=NULL; UPDATE pages SET deleted_at=NULL; UPDATE kb_libraries SET name='renamed'").unwrap();
    sync_until("反向恢复", &pair, || {
        count(
            ca,
            "SELECT count(*) FROM kb_documents WHERE deleted_at IS NULL",
        ) == 1
            && count(ca, "SELECT count(*) FROM pages WHERE deleted_at IS NULL") == 1
            && count(ca, "SELECT count(*) FROM kb_libraries WHERE name='renamed'") == 1
    })
    .await;
    assert!(path.exists());
    let mut narrowed = b.engine.config();
    narrowed.gbrain_libraries.clear();
    b.engine.apply_config(narrowed).unwrap();
    ca.execute(
        "UPDATE kb_libraries SET name='still shared' WHERE id=17",
        [],
    )
    .unwrap();
    ca.execute("DELETE FROM pages WHERE slug='notes/first'", [])
        .unwrap();
    sync_until("脑页彻底删除，关闭的库保留", &pair, || {
        count(cb, "SELECT count(*) FROM pages WHERE slug='notes/first'") == 0
    })
    .await;
    assert_eq!(
        count(cb, "SELECT count(*) FROM kb_libraries WHERE name='renamed'"),
        1
    );
    assert_eq!(count(ca, "SELECT count(*) FROM kb_documents"), 1);
    enable(&b);
    ca.execute("UPDATE kb_documents SET purged_at='2025-02-15'", [])
        .unwrap();
    sync_until("清空已清除文档的路径", &pair, || {
        file().is_empty()
    })
    .await;
    assert!(Path::new(&installed_path).exists(), "尚有引用");
    ca.execute("UPDATE source_artifacts SET purged_at='2025-02-15'", [])
        .unwrap();
    sync_until("清理最后一份引用", &pair, || {
        !Path::new(&installed_path).exists()
    })
    .await;
    assert!(path.exists());
}

#[cfg(feature = "gbrain")]
#[tokio::test]
async fn sync_guard_new_knowledge_database_cannot_delete_an_existing_space() {
    use rclaw_gbrain::{replica::Store, BrainEngine, GBrainConfig, SqliteEngine};
    let storage = tempfile::tempdir().unwrap();
    let (a, b) = paired(storage.path()).await;
    let mount = |r: &Rig, name: &str| {
        let db = r.root().join(name);
        let mut brain = SqliteEngine::with_config(&db, GBrainConfig::default());
        brain.connect().unwrap();
        brain.init_schema().unwrap();
        let store = Arc::new(Store::new(&db, r.root(), &GBrainConfig::default()));
        store.register(r.root());
        (brain, store)
    };
    let (source, _s) = mount(&a, "source.db");
    let (before, _b) = mount(&b, "before.db");
    let count = |brain: &SqliteEngine| {
        brain.connection().unwrap().query_row(
        "SELECT (SELECT count(*) FROM pages)+(SELECT count(*) FROM kb_documents)+(SELECT count(*) FROM kb_libraries)",[], |r| r.get::<_,i64>(0)).unwrap()
    };
    source.connection().unwrap().execute_batch(
        "INSERT INTO pages(slug,compiled_truth) VALUES('notes/test','existing');
        INSERT INTO kb_libraries(id,name) VALUES(9,'library');
        INSERT INTO kb_documents(library_id,original_name,content_hash,extension,mime_type) VALUES(9,'paper.txt','test','txt','text/plain')"
    ).unwrap();
    for r in [&a, &b] {
        let mut cfg = r.engine.config();
        cfg.scopes.push("gbrain".into());
        r.engine.apply_config(cfg).unwrap();
    }
    let pair = [&a.engine, &b.engine];
    sync_until("首次同步", &pair, || count(&before) == 3).await;
    let (fresh, _f) = mount(&b, "fresh.db");
    for _ in 0..3 {
        for e in [&b.engine, &a.engine] {
            e.sync_now().await.unwrap();
        }
    }
    assert_eq!(count(&source), 3);
    assert_eq!(count(&fresh), 3);
}

#[tokio::test]
async fn workspace_blob_without_message_attachments_roundtrips() {
    let storage = tempfile::tempdir().unwrap();
    let (a, b) = paired(storage.path()).await;
    for rig in [&a, &b] {
        let mut cfg = rig.engine.config();
        cfg.scopes = vec!["workspace".to_owned()];
        rig.engine.apply_config(cfg).unwrap();
    }
    let original = vec![b'X'; 104857];
    let rel = "documents/text/large.txt";
    rclaw_store::atomic_write(a.agent().join(rel), &original).unwrap();
    let pair = [&a.engine, &b.engine];
    sync_until("大文件下载", &pair, || {
        std::fs::read(b.agent().join(rel)).ok().as_ref() == Some(&original)
    })
    .await;
    std::fs::remove_file(b.agent().join(rel)).unwrap();
    sync_until("大文件删除", &pair, || !a.agent().join(rel).exists()).await;
    assert!(a
        .engine
        .file_versions()
        .unwrap()
        .iter()
        .any(|e| e.path == rel));
    assert!(b
        .engine
        .file_versions()
        .unwrap()
        .iter()
        .any(|e| e.path == rel));
}
