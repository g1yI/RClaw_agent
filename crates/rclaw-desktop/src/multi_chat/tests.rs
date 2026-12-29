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
fn summary_record_includes_display_metadata_and_original_markdown() {
    let data = SummaryDto::from(MultiSummary {
        id: "summary-1".into(),
        chat_id: "ms-1".into(),
        round_id: None,
        summarizer: "test-model".into(),
        template: "comparison".into(),
        content: "## 结论\n\n|甲|乙|".into(),
        ts: 1700000000,
    });
    assert_eq!(
        serde_json::to_value(data).unwrap(),
        serde_json::json!({
            "id": "summary-1", "model": "test-model", "template": "comparison",
            "content": "## 结论\n\n|甲|乙|", "ts": 1700000000,
        })
    );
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
fn summary_preview_and_prompt_share_safe_source_labels() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionStore::new(Layout::new(dir.path().join("agent")));
    let store = FreeMultiStore::new(sessions.clone());
    let slash = registry(
        &dir,
        ProviderConfig::deepseek("test-key".to_string().into()),
    );
    store.create_session_group("ms-test", "test", 2, 1).unwrap();
    let secret = "rclaw-pair-v1.abcdefghijklmnopqrstuvwxyz";
    for (id, model) in [
        ("ms-test-1", format!("{}{secret}", "X".repeat(105))),
        ("ms-test-2", "<model>\nB".to_string()),
    ] {
        sessions
            .append_with_meta(
                "desktop",
                id,
                &Message::plain(Role::User, "问题"),
                &MessageMeta::user_chat(),
            )
            .unwrap();
        sessions
            .append_with_meta_and_model(
                "desktop",
                id,
                &Message::plain(Role::Assistant, "回答"),
                &MessageMeta::assistant_chat(),
                Some(&rclaw_store::session::ModelMetaRecord {
                    usage: None,
                    provider: "web".into(),
                    model,
                    effort: None,
                    web_search: false,
                }),
            )
            .unwrap();
    }
    let (payload, prompt) =
        summary_payload(&store, None, &slash, "ms-test", "standard", "paid").unwrap();
    assert!(!canonical_json(&payload).unwrap().contains(secret));
    assert_eq!(payload.sources[0].label, "会话 1 · 未知模型");
    assert_eq!(payload.sources[1].label, "会话 2 · modelB");
    for source in payload.sources {
        assert!(prompt.contains(&source.label));
    }
}

#[test]
fn expired_web_credential_cannot_authorize_a_summary() {
    use rclaw_llm::{MemoryWebCredentialStore, WebCredential, WebCredentialStore};
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionStore::new(Layout::new(dir.path().join("agent")));
    let store = FreeMultiStore::new(sessions.clone());
    let slash = registry(
        &dir,
        ProviderConfig::deepseek("test-key".to_string().into()),
    );
    store.create_session_group("ms-test", "test", 2, 1).unwrap();
    sessions
        .append_with_meta(
            "desktop",
            "ms-test-1",
            &Message::plain(Role::User, "问题"),
            &MessageMeta::user_chat(),
        )
        .unwrap();
    sessions
        .append_with_meta(
            "desktop",
            "ms-test-1",
            &Message::plain(Role::Assistant, "回答"),
            &MessageMeta::assistant_chat(),
        )
        .unwrap();
    let vendor = WebVendor::Kimi;
    let mut credential = WebCredential::new(
        vendor,
        [
            ("token".into(), "token".into()),
            ("user_id".into(), "user".into()),
            ("refresh_token".into(), "refresh".into()),
        ]
        .into(),
    );
    let payload = |credential: &WebCredential| {
        let credentials = Arc::new(MemoryWebCredentialStore::ephemeral());
        credentials.save(vendor, credential).unwrap();
        let web = WebModels::new(credentials);
        let model = web.models(vendor).remove(0);
        summary_payload(
            &store,
            Some(&web),
            &slash,
            "ms-test",
            "standard",
            &model.canonical,
        )
    };
    assert!(payload(&credential).is_ok());
    credential.expires_at = Some(now() - 1);
    assert!(payload(&credential).is_err());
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
fn group_delete_accepts_only_distinct_members_including_shared_copies() {
    let dir = tempfile::tempdir().unwrap();
    let store = FreeMultiStore::new(SessionStore::new(Layout::new(dir.path().join("agent"))));
    let id = "ms-123-abcdef";
    let copy = "ms-123-abcdef_copy_0123456789abcdef0123456789abcdef";
    store.create_session_group(id, "原分组", 4, 1).unwrap();
    store.create_session_group(copy, "离线副本", 4, 1).unwrap();
    let target = |suffix: i64| ChatsBulkChatRef {
        chat_id: format!("{id}-{suffix}"),
        record_id: suffix,
    };
    for group in [id, copy] {
        assert!(check_delete_targets(&store, group, &[]).is_ok());
        assert!(check_delete_targets(&store, group, &[target(2), target(4)]).is_ok());
        assert!(check_delete_targets(&store, group, &[target(2), target(2)]).is_err());
        assert!(check_delete_targets(&store, group, &[target(1), target(5)]).is_err());
    }
    store.delete_chat(id).unwrap();
    assert!(check_delete_targets(&store, id, &[target(1)]).is_err());
}

#[test]
fn offline_group_uses_the_original_independent_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let store = FreeMultiStore::new(SessionStore::new(Layout::new(dir.path().join("agent"))));
    let copy = "ms-123-abcdef_copy_0123456789abcdef0123456789abcdef";
    store.create_session_group(copy, "离线副本", 2, 1).unwrap();
    assert_eq!(
        members(&store, copy).unwrap(),
        ["ms-123-abcdef-1", "ms-123-abcdef-2"]
    );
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
