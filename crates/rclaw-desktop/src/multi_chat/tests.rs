use super::*;
use rclaw_llm::{CredentialPersistence, MemoryWebCredentialStore, SwappableProvider};
use rclaw_store::{Layout, SessionStore};

fn registry(dir: &tempfile::TempDir, cfg: ProviderConfig) -> SlashRegistry {
    let path = dir.path().join("rclaw.toml");
    std::fs::write(&path, "test").unwrap();
    SlashRegistry::new(
        Arc::new(SwappableProvider::new(cfg).unwrap()),
        path,
        "deepseek".into(),
    )
}

fn store(dir: &tempfile::TempDir) -> FreeMultiStore {
    let store = FreeMultiStore::new(SessionStore::new(Layout::new(dir.path().join("agent"))));
    store.create_chat("c", "对比", 1).unwrap();
    store
}

fn add(store: &FreeMultiStore, vendor: &str, model: &str) {
    store
        .add_participant(&MultiParticipant {
            id: vendor.into(),
            chat_id: "c".into(),
            vendor: vendor.into(),
            model: model.into(),
            label: "测试".into(),
            effort: Some("high".into()),
            search: true,
            position: 0,
            created_ts: 1,
        })
        .unwrap();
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
fn paid_choices_use_configured_profiles_without_switching_or_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ProviderConfig::deepseek("test-key".to_string().into());
    cfg.default_model = "deepseek-flash".into();
    let slash =
        registry(&dir, cfg.clone()).with_provider_factory(Arc::new(move |name, _, profile| {
            if name != "deepseek" {
                return Err("未配置".into());
            }
            let mut target = cfg.clone();
            target.default_model = profile.unwrap().model.into();
            Ok(target)
        }));
    let choices = paid_choices(&slash).unwrap();
    assert_eq!(choices[0].value, "paid");
    assert!(choices[0].participant_model.is_none());
    let alias = live_participant_id(&slash.current_config().unwrap());
    assert!(ParticipantTarget::resolve(&slash, "paid", &alias).is_err());
    assert!(choices
        .iter()
        .any(|choice| choice.participant_model.as_deref() == Some("paid:deepseek-flash")));
    assert!(!choices.iter().any(|choice| choice.value == "paid:glm-5.4"));
    assert!(ParticipantTarget::resolve(&slash, "paid", "paid:DeepSeek-flash").is_err());
    assert!(ParticipantTarget::resolve(&slash, "paid", "paid:glm-5.4").is_err());
    assert_eq!(
        slash.current_config().unwrap().default_model,
        "deepseek-flash"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        "test"
    );
}

#[tokio::test]
async fn paid_preview_binds_credentials_route_and_history_without_web() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let mut config = ProviderConfig::deepseek("private-key".to_string().into());
    config.base_url = "https://api.example.com/private-path/v1".into();
    let slash = registry(&dir, config.clone());
    let model = live_participant_id(&config);
    add(&store, "paid", &model);
    let payload = broadcast_payload(&store, &slash, "c", "问题", None).unwrap();
    let dto = preview_dto("p", "send", &payload, None);
    assert_eq!(
        dto.participants[0].endpoint_hint.as_deref(),
        Some("https://api.example.com")
    );
    assert_eq!(dto.participants[0].model, config.default_model);
    assert_eq!(dto.participants[0].login_state, "ready");
    assert_eq!(dto.participants[0].projected_chars, 2);
    assert!(!canonical_json(&payload).unwrap().contains("private-"));
    assert!(!canonical_json(&dto).unwrap().contains("private-"));
    let entry = &payload.participants[0];
    assert!(!entry.search && entry.effort.is_none());
    let token = CancellationToken::new();
    let target = ParticipantTarget::resolve(&slash, "paid", &model).unwrap();
    let (_, lease) = target.admit(entry, &token).await.unwrap();
    assert!(lease.is_none());
    config.api_key = "changed".to_string().into();
    let changed = registry(&dir, config.clone());
    let target = ParticipantTarget::resolve(&changed, "paid", &model).unwrap();
    assert!(matches!(
        target.admit(entry, &token).await,
        Err("egress_changed")
    ));
    config.base_url = "https://other.example.com".into();
    let switched = registry(&dir, config);
    assert!(ParticipantTarget::resolve(&switched, "paid", &model).is_err());
    let participant = store.get_participant("paid").unwrap().unwrap();
    assert_eq!(
        participant_dto(&switched, participant).login_state,
        "unavailable"
    );
}

#[test]
fn mixed_preview_scopes_single_followup_and_skips_unavailable_models() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let config = ProviderConfig::deepseek("test-key".to_string().into());
    add(&store, "paid", &live_participant_id(&config));
    let web = Arc::new(WebModels::new(Arc::new(
        MemoryWebCredentialStore::with_persistence(CredentialPersistence::Persistent),
    )));
    let vendor = WebVendor::DeepSeek;
    add(&store, vendor.id(), &web.models(vendor)[0].canonical);
    let slash = registry(&dir, config);
    let paid_only = broadcast_payload(&store, &slash, "c", "问题", None).unwrap();
    assert_eq!(paid_only.participants.len(), 1);
    assert_eq!(
        preview_dto("p", "send", &paid_only, None).unavailable.len(),
        1
    );
    let slash = slash.with_web_models(web);
    let both = broadcast_payload(&store, &slash, "c", "问题", None).unwrap();
    assert_eq!(both.participants.len(), 2);
    let single = broadcast_payload(&store, &slash, "c", "继续", Some(vendor.id())).unwrap();
    assert_eq!(single.participants.len(), 1);
    assert_eq!(single.participants[0].vendor, vendor.id());
    assert!(broadcast_payload(&store, &slash, "c", "继续", Some("missing")).is_err());
}

#[test]
fn paid_retry_reuses_frozen_history_and_summary_attributes_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let cfg = ProviderConfig::deepseek("test-key".to_string().into());
    let model = live_participant_id(&cfg);
    let slash = registry(&dir, cfg.clone());
    add(&store, "paid", &model);
    let round = MultiRound {
        id: "r".into(),
        chat_id: "c".into(),
        user_text: "本轮问题".into(),
        state: "done".into(),
        created_ts: 1,
    };
    let attempt = MultiAttempt {
        id: "a".into(),
        round_id: "r".into(),
        participant_id: "paid".into(),
        attempt_no: 1,
        vendor: "paid".into(),
        model,
        label: "改名".into(),
        effort: None,
        search: false,
        state: "done".into(),
        error_code: None,
        projection_json: Some(r#"[["user","前一问"],["assistant","前一答"]]"#.into()),
    };
    store
        .create_round_with_attempts(&round, std::slice::from_ref(&attempt), &[], 1, None)
        .unwrap();
    store
        .append_message(&MultiMessage {
            id: "m".into(),
            chat_id: "c".into(),
            participant_id: "paid".into(),
            round_id: "r".into(),
            attempt_id: Some("a".into()),
            role: "assistant".into(),
            content: "本轮回答".into(),
            status: Some("done".into()),
            error_code: None,
            ts: 2,
        })
        .unwrap();
    let retry = attempt_entry(&store, &slash, &round, &attempt).unwrap();
    assert_eq!(retry.request_messages, 2);
    assert_eq!(retry.request_history[1].1, "前一答");
    let (summary, users) = summary_payload(
        &store,
        None,
        &slash,
        "c",
        &round,
        "comparison",
        "paid",
        None,
        false,
    )
    .unwrap();
    assert_eq!(users, 1);
    assert_eq!(summary.sources[0].vendor, "paid");
    assert_eq!(summary.account_fingerprint, paid_identity(&cfg));
    assert_eq!(summary.sources[0].model, cfg.default_model);
}

#[tokio::test]
async fn paid_participant_streams_a_text_only_followup_to_the_selected_endpoint() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let mut cfg = ProviderConfig::deepseek("test-key".to_string().into());
    cfg.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    cfg.max_tokens = 32_000;
    let model = live_participant_id(&cfg);
    let slash = registry(&dir, cfg.clone());
    add(&store, "paid", &model);
    let payload = broadcast_payload(&store, &slash, "c", "追问", None).unwrap();
    let target = ParticipantTarget::resolve(&slash, "paid", &model).unwrap();
    let (provider, _) = target
        .admit(&payload.participants[0], &CancellationToken::new())
        .await
        .unwrap();

    // 仅在回环地址接收请求，用两段 SSE 验证增量和最终答复。
    let serve = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut headers).await.unwrap(), 0);
        }
        assert!(headers.starts_with("POST /v1/chat/completions "));
        let headers = headers.to_ascii_lowercase();
        assert!(headers.contains("authorization: bearer test-key"));
        let len = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap();
        let mut bytes = vec![0; len.parse().unwrap()];
        reader.read_exact(&mut bytes).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], cfg.default_model);
        assert_eq!(body["max_tokens"], 8_192);
        assert_eq!(body["stream"], true);
        assert!(body.get("tools").is_none());
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
        assert_eq!(body["messages"][1]["content"], "前一答");
        assert_eq!(body["messages"][2]["content"], "追问");
        let reply = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            r#"data: {"choices":[{"index":0,"delta":{"content":"回"}}]}"#,
            "\n\n",
            r#"data: {"choices":[{"index":0,"delta":{"content":"答"},"finish_reason":"stop"}]}"#,
            "\n\n",
            "data: [DONE]\n\n"
        );
        reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
    };
    let request = paid_request(
        vec![
            Message::plain(Role::User, "前一问"),
            Message::plain(Role::Assistant, "前一答"),
        ],
        Message::plain(Role::User, &payload.user_text),
        provider.max_tokens(),
    );
    let streamed = Arc::new(std::sync::Mutex::new(String::new()));
    let sink = streamed.clone();
    let call = provider.chat_stream_reasoning(
        request,
        Arc::new(move |text| sink.lock().unwrap().push_str(text)),
        Arc::new(|_| {}),
    );
    let ((), result) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(serve, call)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().text, "回答");
    assert_eq!(*streamed.lock().unwrap(), "回答");
}

#[tokio::test]
async fn glm_legacy_web_account_requires_login_in_multi_chat() {
    let web = WebModels::new(Arc::new(MemoryWebCredentialStore::with_persistence(
        CredentialPersistence::Persistent,
    )));
    let vendor = WebVendor::Glm;
    let legacy = rclaw_llm::web::WebCredential::new(
        vendor,
        [("refresh_token".into(), "old-web-token".into())].into(),
    );
    web.save_credential(&legacy).await.unwrap();
    assert_eq!(participant_login_state(&web, vendor), "needs_login");
}

#[tokio::test]
async fn glm_guest_in_mixed_round_gets_a_lease_without_login() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let cfg = ProviderConfig::deepseek("test-key".to_string().into());
    add(&store, "paid", &live_participant_id(&cfg));
    let web = Arc::new(WebModels::new(Arc::new(
        MemoryWebCredentialStore::with_persistence(CredentialPersistence::Persistent),
    )));
    let vendor = WebVendor::Glm;
    let model = web.models(vendor)[0].canonical.clone();
    add(&store, vendor.id(), &model);
    let slash = registry(&dir, cfg).with_web_models(web.clone());
    let payload = broadcast_payload(&store, &slash, "c", "问题", None).unwrap();
    let guest = payload
        .participants
        .iter()
        .find(|p| p.vendor == vendor.id())
        .unwrap();
    assert_eq!(participant_login_state(&web, vendor), "guest");
    let target = ParticipantTarget::resolve(&slash, vendor.id(), &model).unwrap();
    let (_, lease) = target
        .admit(guest, &CancellationToken::new())
        .await
        .unwrap();
    assert!(lease.is_some());
}
