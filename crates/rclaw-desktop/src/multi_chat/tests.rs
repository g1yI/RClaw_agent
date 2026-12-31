use super::*;
use rclaw_core::{Message, Role};
use rclaw_store::{web_store::MessageMeta, Layout, SessionStore};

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
fn summary_draft_sanitizes_source_labels_without_resolving_a_provider() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionStore::new(Layout::new(dir.path().join("agent")));
    let store = FreeMultiStore::new(sessions.clone());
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
    let draft = summary_draft(&store, "ms-test", "standard").unwrap();
    assert!(!draft.prompt.contains(secret));
    assert!(draft.prompt.contains("会话 1 · 未知模型"));
    assert!(draft.prompt.contains("会话 2 · modelB"));
}

#[test]
fn independent_members_and_summary_follow_latest_answers() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionStore::new(Layout::new(dir.path().join("agent")));
    let store = FreeMultiStore::new(sessions.clone());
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
    let summary = || summary_draft(&store, id, "standard").unwrap().prompt;
    assert!(summary_draft(&store, id, "standard").is_err());
    for i in 0..2 {
        append(i, Role::User, "共同问题");
    }
    append(0, Role::Assistant, "最初回答");
    append(1, Role::Assistant, "另一个回答");
    let prompt = summary();
    assert!(prompt.contains("会话 1") && prompt.contains("会话 2"));
    assert!(store.list_chat_briefs().unwrap()[0].updated_ts > 1);
    append(0, Role::User, "后续问题");
    assert!(summary().contains("[会话 1 无可用回答]"));
    sessions
        .append(
            "desktop",
            &ids[0],
            &Message::plain(Role::User, "工具中间结果"),
        )
        .unwrap();
    append(0, Role::Assistant, "后续回答");
    let body = summary();
    assert_ne!(prompt, body);
    assert!(body.contains("后续问题") && body.contains("后续回答") && body.contains("另一个回答"));
    assert!(!body.contains("最初回答") && !body.contains("工具中间结果"));
    sessions.set_archived("desktop", &ids[1], true).unwrap();
    assert!(!summary().contains("另一个回答"));
    assert!(!summary().contains("会话 2"));
    sessions.set_archived("desktop", &ids[1], false).unwrap();
    assert!(summary().contains("另一个回答"));
    store.delete_chat(id).unwrap();
    assert!(store.list_chat_briefs().unwrap().is_empty());
    assert!(sessions
        .session_row_id("desktop", &ids[0])
        .unwrap()
        .is_some());
}

#[test]
fn summary_tracks_the_five_current_sessions_after_two_deletes_and_three_additions() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionStore::new(Layout::new(dir.path().join("agent")));
    let store = FreeMultiStore::new(sessions.clone());
    let id = "ms-123-abcdef";
    store.create_session_group(id, "分组", 4, 1).unwrap();
    let answer = |chat: &str, text: &str| {
        for (role, content, meta) in [
            (Role::User, "问题", MessageMeta::user_chat()),
            (Role::Assistant, text, MessageMeta::assistant_chat()),
        ] {
            sessions
                .append_with_meta("desktop", chat, &Message::plain(role, content), &meta)
                .unwrap();
        }
    };
    let initial = members(&store, id).unwrap();
    for (i, member) in initial.iter().enumerate() {
        answer(member, &format!("旧回答{i}"));
    }
    let history = summary_draft(&store, id, "standard").unwrap();
    answer(&history.chat_id, "历史总结内容");
    for i in [1, 3] {
        sessions.delete_session("desktop", &initial[i]).unwrap();
    }
    let added = store.add_session_members(id, 3, 2).unwrap();
    for (i, member) in added.iter().enumerate() {
        answer(member, &format!("新回答{i}"));
    }
    let current = members(&store, id).unwrap();
    assert_eq!(current.len(), 5);
    assert_eq!(current, store.list_chat_briefs().unwrap()[0].member_ids);
    let draft = summary_draft(&store, id, "standard").unwrap();
    for text in ["旧回答0", "旧回答2", "新回答0", "新回答1", "新回答2"] {
        assert_eq!(draft.prompt.matches(text).count(), 1);
    }
    for text in ["旧回答1", "旧回答3", "历史总结内容"] {
        assert!(!draft.prompt.contains(text));
    }
    for member in current {
        sessions.delete_session("desktop", &member).unwrap();
    }
    assert!(members(&store, id).unwrap().is_empty());
    assert!(summary_draft(&store, id, "standard").is_err());
    let target = ChatsBulkChatRef {
        record_id: sessions
            .session_row_id("desktop", &history.chat_id)
            .unwrap()
            .unwrap(),
        chat_id: history.chat_id,
    };
    assert!(check_delete_targets(&store, id, &[target]).is_ok());
}

#[test]
fn drafts_are_independent_local_and_never_become_sources() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = SessionStore::new(Layout::new(dir.path().join("agent")));
    let store = FreeMultiStore::new(sessions.clone());
    let id = "ms-1798683687-0123456789ab";
    let copy = format!("{id}_copy_0123456789abcdef0123456789abcdef");
    for group in [id, &copy] {
        store.create_session_group(group, "分组", 2, 1).unwrap();
    }
    let source = format!("{id}-1");
    let append = |chat: &str, answer: &str| {
        sessions
            .append_with_meta(
                "desktop",
                chat,
                &Message::plain(Role::User, "问题"),
                &MessageMeta::user_chat(),
            )
            .unwrap();
        sessions
            .append_with_meta(
                "desktop",
                chat,
                &Message::plain(Role::Assistant, answer),
                &MessageMeta::assistant_chat(),
            )
            .unwrap();
    };
    append(&source, "原始回答 {shared}");
    let mut previous = String::new();
    for (mode, marker) in [
        ("standard", "结论摘要"),
        ("concise", "精简"),
        ("detailed", "详尽"),
        ("comparison", "对比表"),
    ] {
        let draft = summary_draft(&store, &copy, mode).unwrap();
        assert!(draft.prompt.contains(marker) && draft.prompt.contains("原始回答 {shared}"));
        assert!(!draft.prompt.contains("上一份总结"));
        assert_ne!(draft.chat_id, previous);
        assert!(is_summary_chat(id, &draft.chat_id));
        assert!(is_summary_chat(&copy, &draft.chat_id));
        assert!(crate::agent::is_valid_chat_id(&draft.chat_id));
        assert!(!sessions.session_exists("desktop", &draft.chat_id).unwrap());
        append(&draft.chat_id, "上一份总结");
        previous = draft.chat_id;
    }
    assert!(store.summaries(id).unwrap().is_empty());
    assert_eq!(members(&store, id).unwrap().len(), 2);
    append(&source, "rclaw-pair-v1.abcdefghijklmnopqrstuvwxyz");
    assert!(summary_draft(&store, id, "standard")
        .err()
        .unwrap()
        .contains("配对码"));
}

#[test]
fn capped_model_offers_only_complete_answers_including_omission_notes() {
    let limit =
        rclaw_llm::web::projection::vendor_prompt_char_cap(rclaw_llm::web::WebVendor::Yuanbao);
    let notes = vec!["[会话 4 无可用回答]".to_string()];
    let rows = vec![
        ("甲".into(), "答".repeat(limit / 2)),
        ("乙".into(), "第二条".into()),
        ("丙".into(), "末".repeat(limit / 2)),
    ];
    let alternative = |rows: &[(String, String)]| {
        let full = build_summary_prompt_with_failures("standard", "问题", rows, &notes);
        shorter_draft(&full, "standard", "问题", rows, &notes)
    };
    assert!(alternative(&rows[..2]).is_none());
    let shorter = alternative(&rows).unwrap();
    assert_eq!(shorter.provider, "yuanbao-web");
    assert_eq!(shorter.omitted, 1);
    let prompt = shorter.prompt.unwrap();
    assert!(prompt.chars().count() <= limit);
    assert!(prompt.contains("第二条") && !prompt.contains("末末"));
    assert!(prompt.contains(&notes[0]) && prompt.contains("被省略 1 条"));
    assert!(alternative(&[("甲".into(), "答".repeat(limit))])
        .unwrap()
        .prompt
        .is_none());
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
        let summary = |prefix: &str| ChatsBulkChatRef {
            chat_id: format!("{prefix}-s-comparison-1798683687-0123456789ab"),
            record_id: 10,
        };
        assert!(check_delete_targets(&store, group, &[summary(id)]).is_ok());
        assert!(check_delete_targets(&store, group, &[summary("ms-123-ab")]).is_err());
        assert!(check_delete_targets(&store, group, &[summary(id), summary(id)]).is_err());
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
