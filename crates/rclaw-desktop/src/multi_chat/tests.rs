use super::*;
use rclaw_llm::SwappableProvider;
use rclaw_store::{web_store::MessageMeta, Layout, SessionStore};
fn registry(dir: &tempfile::TempDir, cfg: ProviderConfig) -> SlashRegistry {
    let path = dir.path().join("rclaw.toml");
    std::fs::write(&path, "test").unwrap();
    SlashRegistry::new(
        Arc::new(SwappableProvider::new(cfg).unwrap()),
        path,
        "deepseek".into(),
    )
}

#[test]
fn reasoning_only_summary_is_not_a_completed_answer() {
    let outcome = rclaw_core::ChatOutcome {
        text: " \n".into(),
        reasoning: Some("still thinking".into()),
        ..Default::default()
    };
    assert_eq!(
        summary_text(outcome).unwrap_err(),
        failure_reason("empty_answer")
    );
}

#[test]
fn independent_members_and_summary_follow_latest_answers() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionStore::new(Layout::new(dir.path().join("agent")));
    let store = FreeMultiStore::new(sessions.clone());
    let slash = registry(
        &dir,
        ProviderConfig::deepseek("test-key".to_string().into()),
    );
    let id = "ms-test";
    assert!(store.create_session_group(id, "test", 1, 1).is_err());
    assert!(store.list_chat_briefs().unwrap().is_empty());
    store.create_session_group(id, "test", 2, 1).unwrap();
    let ids = members(&store, id).unwrap();
    let append = |i: usize, role, text: &str| {
        let meta = if role == Role::User {
            MessageMeta::user_chat()
        } else {
            MessageMeta::assistant_chat()
        };
        sessions
            .append_with_meta("desktop", &ids[i], &Message::plain(role, text), &meta)
            .unwrap();
    };
    let summary = || summary_payload(&store, None, &slash, id, "standard", "paid").unwrap();
    for i in 0..2 {
        append(i, Role::User, "共同问题");
    }
    append(0, Role::Assistant, "最初回答");
    append(1, Role::Assistant, "另一个回答");
    let (first, prompt) = summary();
    assert!(prompt.contains("会话 1") && prompt.contains("会话 2"));
    assert!(store.list_chat_briefs().unwrap()[0].updated_ts > 1);
    assert_eq!(first.sources.len(), 2);
    append(0, Role::User, "后续问题");
    assert_eq!(summary().0.sources.len(), 1);
    sessions
        .append(
            "desktop",
            &ids[0],
            &Message::plain(Role::User, "工具中间结果"),
        )
        .unwrap();
    append(0, Role::Assistant, "后续回答");
    let (last, body) = summary();
    assert_ne!(first.prompt_sha256, last.prompt_sha256);
    assert!(body.contains("后续问题") && body.contains("后续回答") && body.contains("另一个回答"));
    assert!(!body.contains("最初回答") && !body.contains("工具中间结果"));
    sessions.set_archived("desktop", &ids[1], true).unwrap();
    assert!(!summary().1.contains("另一个回答"));
    store.delete_chat(id).unwrap();
    assert!(store.list_chat_briefs().unwrap().is_empty());
    assert!(sessions
        .session_row_id("desktop", &ids[0])
        .unwrap()
        .is_some());
}

#[test]
fn synced_members_must_belong_to_the_group() {
    let dir = tempfile::tempdir().unwrap();
    let store = FreeMultiStore::new(SessionStore::new(Layout::new(dir.path().join("agent"))));
    store.create_chat("ms-test", "test", 1).unwrap();
    for id in ["main", "bot-a"] {
        store
            .add_participant(&rclaw_store::web_store::MultiParticipant {
                id: id.into(),
                chat_id: "ms-test".into(),
                vendor: "session".into(),
                model: String::new(),
                label: String::new(),
                effort: None,
                search: false,
                position: 0,
                created_ts: 1,
            })
            .unwrap();
    }
    assert!(members(&store, "ms-test").is_err());
}
