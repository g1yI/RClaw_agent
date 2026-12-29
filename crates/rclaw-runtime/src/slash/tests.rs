use super::*;
use rclaw_llm::Provider as _;

/// 测试工厂按生产实现的方式应用 profile 覆盖（覆盖后再返回，供 set_model 直接发布）。
fn apply_profile(
    mut cfg: rclaw_llm::ProviderConfig,
    over: Option<&ProviderProfileOverride<'_>>,
) -> rclaw_llm::ProviderConfig {
    if let Some(over) = over {
        cfg.default_model = over.model.to_string();
        cfg.media_wire = if over.media_wire == "deepseek" {
            rclaw_llm::MediaWire::DeepSeek
        } else {
            rclaw_llm::MediaWire::OpenAiCompat
        };
        cfg.reasoning = rclaw_llm::ReasoningConfig {
            thinking: Some(over.thinking == "enabled"),
            effort: Some(over.reasoning_effort.to_string()),
        };
        cfg.max_tokens = over.max_tokens;
        cfg.dialect.reasoning_field = if over.reasoning_field == "none" {
            rclaw_llm::ReasoningField::None
        } else {
            rclaw_llm::ReasoningField::ReasoningContent
        };
        cfg.dialect.max_tokens_key = rclaw_llm::MaxTokensKey::MaxTokens;
    }
    cfg
}

#[test]
fn bot_model_and_effort_follow_the_exact_account_in_private_and_group_chats() {
    let dir = tempfile::tempdir().unwrap();
    let layout = rclaw_store::Layout::new(dir.path());
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        "[[llm.providers]]\nname='deepseek'\napi_key='secret'\nbase_url='https://api.deepseek.com/v1'\nmodel='deepseek-v4-pro'",
    )
    .unwrap();
    let store = rclaw_store::BotStore::new(dir.path());
    let mut def = rclaw_store::BotDef {
        title: "研究员".into(),
        description: String::new(),
        persona: "分析资料".into(),
        provider: Some("glm-alt".into()),
        model: Some("glm-5.4".into()),
        effort: Some("low".into()),
        denied_tools: vec![],
    };
    store.save("analyst", def.clone()).unwrap();
    let bots = Arc::new(crate::BotRegistry::new(
        &layout,
        Arc::new(|_| None),
        None,
        2200,
        1375,
    ));
    let hot = Arc::new(SwappableProvider::new(deepseek_fixture()).unwrap());
    let sessions = rclaw_store::SessionStore::open(layout.clone()).unwrap();
    let slash = Arc::new(
        SlashRegistry::new(hot, path, "deepseek".into())
            .with_bot_registry(&bots)
            .with_session_store(sessions.clone())
            .with_provider_factory(Arc::new(|name, _, over| {
                if name == "deepseek" {
                    return Ok(apply_profile(deepseek_fixture(), over));
                }
                if name != "glm-alt" {
                    return Err("未知账户".into());
                }
                let mut config = apply_profile(zhipu_fixture(), over);
                config.name = name.into();
                Ok(config)
            })),
    );
    bots.set_model_registry(slash.clone());
    bots.reload(None);
    let options = slash.bot_models(&slash.provider_config_for("glm-alt").unwrap());
    assert!(options
        .iter()
        .all(|item| item.provider == "glm-alt" && item.tier == "paid"));
    for id in ["glm-5.3-flash", "glm-5.4"] {
        assert!(options.iter().any(|item| item.model == id));
    }
    assert!(slash
        .bot_provider("glm-alt", Some("glm-5.4"), Some("disabled"))
        .is_err());
    assert!(slash
        .bot_provider("glm-alt", Some("deepseek-flash"), None)
        .is_err());
    for chat in ["bot-analyst", "grp-abcdef01-analyst"] {
        let SessionRoute::Paid { config, .. } = slash.session_route("desktop", chat).unwrap()
        else {
            panic!("智能体模型未生效");
        };
        assert_eq!(config.name, "glm-alt");
        assert_eq!(config.default_model, "glm-5.4");
        assert_eq!(config.reasoning.effort.as_deref(), Some("low"));
        let state = slash.session_llm_state("desktop", chat, Some(&deepseek_fixture()));
        assert_eq!(state.model.provider, "glm-alt");
        assert_eq!(state.model.model, "glm-5.4");
        assert_eq!(state.thinking.current.as_deref(), Some("low"));
        assert_eq!(
            slash.current_route_tag("desktop", chat),
            Some(config.paid_route_tag())
        );
    }
    def.model = Some("glm-5.3-flash".into());
    store.save("analyst", def.clone()).unwrap();
    bots.reload(None);
    let SessionRoute::Paid { config, .. } = slash.session_route("desktop", "bot-analyst").unwrap()
    else {
        panic!("编辑后未加载固定模型");
    };
    assert_eq!(config.default_model, "glm-5.3-flash");
    // 失效的群成员覆盖即使有可用的智能体默认账户也不能自动回落。
    let group = "grp-abcdef01-analyst";
    let override_key = rclaw_store::session::session_model_key("desktop", group);
    let invalid = serde_json::json!({
        "kind": "paid", "provider": "deleted", "model": "deepseek-flash",
        "base_url": "https://api.deepseek.com/v1", "profile": true,
    });
    sessions.journal().kv_set(&override_key, &invalid).unwrap();
    assert!(slash.bot_session_override("desktop", group).is_err());
    let state = slash.session_llm_state("desktop", group, None);
    assert_eq!(state.model.provider, "deleted");
    assert_eq!(state.model.model, "deepseek-flash");
    assert!(!state.thinking.supported);
    assert!(slash
        .set_session_thinking_at("desktop", group, "high", None, None, None, None)
        .is_err());
    assert_eq!(
        sessions.journal().kv_get(&override_key).unwrap(),
        Some(invalid)
    );
    slash.forget_session_model("desktop", group);
    assert!(slash
        .bot_session_override("desktop", group)
        .unwrap()
        .is_none());
    def.provider = Some("missing-account".into());
    store.save("analyst", def).unwrap();
    bots.reload(None);
    assert!(slash.session_route("desktop", "bot-analyst").is_err());
    for chat in ["bot-analyst", "grp-abcdef01-analyst"] {
        let main = deepseek_fixture();
        let state = slash.session_llm_state("desktop", chat, Some(&main));
        assert_eq!(state.model.provider, "missing-account");
        assert_eq!(state.model.model, "glm-5.3-flash");
        assert_eq!(
            state.model.unavailable_reason.as_deref(),
            Some("invalid_selection")
        );
        assert!(!state.thinking.supported);
        assert!(slash
            .set_session_thinking_at(
                "desktop",
                chat,
                "high",
                Some(&main.name),
                Some(&main.default_model),
                Some(state.revision),
                Some(&main),
            )
            .is_err());
        assert!(slash
            .load_session_selection("desktop", chat)
            .unwrap()
            .is_none());
        assert!(slash.session_route("desktop", chat).is_err());
        let switched = slash
            .set_session_model_at(
                "desktop",
                chat,
                "deepseek-flash",
                Some(&state.model.provider),
                Some(&state.model.model),
                Some(state.revision),
                None,
            )
            .unwrap();
        assert_eq!(switched.model.provider, "deepseek");
        assert!(switched.model.unavailable_reason.is_none());
        assert!(matches!(
            slash.session_route("desktop", chat),
            Ok(SessionRoute::Paid { .. })
        ));
        let provider = slash
            .bot_session_override("desktop", chat)
            .unwrap()
            .unwrap();
        assert_eq!(
            provider.config_snapshot().unwrap().default_model,
            "deepseek-flash"
        );
    }
    assert!(matches!(
        slash.session_route("desktop", "main"),
        Ok(SessionRoute::Default)
    ));
}

#[test]
fn resolves_only_supported_models_case_insensitively() {
    let flash = resolve_model_spec(" glm-5.3-flash ").expect("glm-5.3-flash");
    assert_eq!(flash.model, "glm-5.3-flash");
    assert_eq!(flash.provider, "zhipu");
    assert_eq!(
        flash.base_url,
        "https://open.bigmodel.cn/api/coding/paas/v4"
    );
    // context_length：token 计数用十进制（1M=1000000，非 1024 进制）。
    assert_eq!(flash.context_length, 1_000_000);
    assert_eq!(flash.max_tokens, 128_000);
    assert_eq!(flash.reasoning_effort, "max");

    let flagship = resolve_model_spec("GLM-5.4").expect("glm-5.4");
    assert_eq!(flagship.model, "glm-5.4");
    assert_eq!(flagship.provider, "zhipu");
    assert_eq!(flagship.context_length, 1_000_000);

    let deepseek = resolve_model_spec("DeepSeek-Flash").expect("deepseek-flash");
    assert_eq!(deepseek.model, "deepseek-flash");
    assert_eq!(deepseek.provider, "deepseek");
    assert_eq!(deepseek.base_url, "https://api.deepseek.com/v1");
    assert_eq!(deepseek.context_length, 1_048_576);
    assert_eq!(deepseek.media_wire, "deepseek");

    let kimi = resolve_model_spec("Kimi-K3.2-Flash").expect("kimi-k3.2-flash");
    assert_eq!(kimi.label, "Kimi K3.2 Flash");
    assert_eq!(kimi.provider, "kimi");
    assert_eq!(kimi.context_length, 1_048_576);
    assert_eq!(kimi.max_tokens, 131_072);
    assert_eq!(kimi.max_tokens_key, "max_completion_tokens");
    assert_eq!(kimi.thinking, "enabled");
    assert_eq!(kimi.reasoning_effort, "high");
    assert_eq!(kimi.media_wire, "openai");

    assert_eq!(resolve_model_spec("hy4").unwrap().label, "混元 Hy4");
    assert_eq!(resolve_model_spec("hy3").unwrap().label, "混元 Hy3");
    let hy_flash = resolve_model_spec("hy4-flash").expect("hy4-flash");
    assert_eq!(hy_flash.provider, "hunyuan");
    assert_eq!(hy_flash.base_url, "https://tokenhub.tencentmaas.com/v1");
    assert_eq!(hy_flash.context_length, 1_000_000);
    assert_eq!(hy_flash.max_tokens, 65_536);
    assert_eq!(hy_flash.reasoning_effort, "high");
    assert_eq!(hy_flash.max_tokens_key, "max_completion_tokens");

    // 不在白名单：模型选择器 / set_model 明确拒绝（如需使用请手改 rclaw.toml）。
    assert!(resolve_model_spec("glm-5.3").is_none());
    assert!(resolve_model_spec("glm-5.2").is_none());
    assert!(resolve_model_spec("glm-5v-turbo").is_none());
    assert!(resolve_model_spec("deepseek-v4-pro").is_none());
    assert!(resolve_model_spec("gpt-4").is_none());
}

#[test]
fn unknown_slash_passes_through_to_llm() {
    // 未知名（含路径、typo）原样放行，避免误伤发给模型的内容。
    let reg = make_registry();
    assert!(matches!(
        reg.try_handle("/nope"),
        CommandOutcome::NotACommand
    ));
    assert!(matches!(
        reg.try_handle("/etc/hosts"),
        CommandOutcome::NotACommand
    ));
}

#[test]
fn non_slash_passes_through() {
    let reg = make_registry();
    assert!(matches!(
        reg.try_handle("你好"),
        CommandOutcome::NotACommand
    ));
}

#[test]
fn help_command_lists_available_commands() {
    let reg = make_registry();
    let CommandOutcome::Handled(resp) = reg.try_handle("/help") else {
        panic!("应为 Handled");
    };
    assert!(!resp.contains("/llmodel"));
    // 旧 /llmodel 的「已知模型」清单残留（用户报障：/help 里仍显示 GLM5.3/GLM5.3 Flash）。
    assert!(!resp.contains("已知模型"));
    assert!(resp.contains("/skills"));
    assert!(resp.contains("/help"));
    // 排版回归：每条命令独占一个列表项。聊天窗按 Markdown 渲染，段落内的单换行会被
    // 折成空格——写成「每行一条命令」的纯文本会在手机上糊成一整段。
    let bullets: Vec<&str> = resp.lines().filter(|line| line.starts_with("- ")).collect();
    for command in [
        "/search",
        "/searchfallback",
        "/skills",
        "/tools",
        "/context",
        "/compact",
        "/rewind",
        "/fork",
        "/goal",
        "/export",
        "/clear",
        "/log",
        "/workflow",
        "/cancel",
        "/help",
    ] {
        assert!(
            bullets.iter().any(|line| line.contains(command)),
            "{command} 必须独占一个列表项：\n{resp}"
        );
    }
    // 15 条命令 + `/search dis|en` 一行 = 16 个列表项；合并成一行会让总数变少。
    assert!(bullets.len() >= 16, "命令清单应一条一行：\n{resp}");
}

#[test]
fn llmodel_command_is_removed_and_points_to_picker() {
    let reg = make_registry();
    let CommandOutcome::Handled(resp) = reg.try_handle("/llmodel gpt-4") else {
        panic!("应为 Handled");
    };
    assert!(resp.contains("已移除"), "{resp}");
    assert!(resp.contains("模型"), "{resp}");
}

#[test]
fn model_state_lists_three_models_and_current() {
    let reg = make_registry();
    let state = reg.model_state();
    assert!(state.supported);
    assert_eq!(state.model, "glm-5.3");
    assert_eq!(state.provider, "zhipu");
    assert_eq!(state.models.len(), 12);
    assert!(state
        .models
        .iter()
        .any(|m| m.model == "qwen3.8-omni-flash" && m.supports_audio));
    assert!(state
        .models
        .iter()
        .any(|m| m.model == "deepseek-flash" && !m.supports_audio));
    // 新增三家 provider 的候选模型 + 档位集（与 MODEL_PROFILES / thinking.rs 同口径）。
    let efforts_of = |model: &str| -> Vec<String> {
        let found = state
            .models
            .iter()
            .find(|m| m.model == model)
            .unwrap_or_else(|| panic!("候选应有 {model}"));
        found.efforts.iter().map(|e| e.value.clone()).collect()
    };
    assert!(state
        .models
        .iter()
        .any(|model| model.model == "glm-5.3-flash"
            && !model
                .efforts
                .iter()
                .any(|effort| effort.value == "disabled")));
    assert!(state.models.iter().any(|model| model.model == "glm-5.4"
        && !model
            .efforts
            .iter()
            .any(|effort| effort.value == "disabled")));
    assert!(state
        .models
        .iter()
        .any(|model| model.model == "deepseek-flash"
            && model
                .efforts
                .iter()
                .any(|effort| effort.value == "disabled")));
    // qwen4 / qwen3.8：档位直传 low/medium/xhigh，且支持显式关闭。
    assert_eq!(
        state
            .models
            .iter()
            .filter(|m| m.provider == "qwen")
            .map(|m| m.model.as_str())
            .collect::<Vec<_>>(),
        ["qwen4-max", "qwen3.8-flash", "qwen3.8-omni-flash"]
    );
    assert_eq!(
        efforts_of("qwen4-max"),
        vec!["disabled", "low", "medium", "xhigh"]
    );
    assert_eq!(
        efforts_of("qwen3.8-flash"),
        vec!["disabled", "low", "medium", "xhigh"]
    );
    assert_eq!(
        efforts_of("qwen3.8-omni-flash"),
        efforts_of("qwen3.8-flash")
    );
    // qwen3.5（不在选择器白名单，无候选）；kimi-k3 / k3.1-pro：low/high/max。
    assert_eq!(
        efforts_of("kimi-k3.2-flash"),
        vec!["low", "medium", "high", "xhigh", "max"]
    );
    assert_eq!(efforts_of("kimi-k3.1-pro"), vec!["low", "high", "max"]);
    assert_eq!(efforts_of("kimi-k3"), vec!["low", "high", "max"]);
    // hy4 / hy4-flash：官方仅 high / no_think（关闭由 disabled 表达）；
    // hy3 开关（disabled/enabled）。
    assert_eq!(efforts_of("hy4"), vec!["disabled", "high"]);
    assert_eq!(efforts_of("hy4-flash"), vec!["disabled", "high"]);
    assert_eq!(efforts_of("hy3"), vec!["disabled", "enabled"]);
}

#[test]
fn paid_search_is_per_session_and_rejects_stale_changes() {
    let dir = tempfile::tempdir().unwrap();
    let session = rclaw_store::SessionStore::open(rclaw_store::Layout::new(dir.path())).unwrap();
    let make = || {
        SlashRegistry::new(
            Arc::new(SwappableProvider::new(zhipu_fixture()).unwrap()),
            dir.path().join("rclaw.toml"),
            "zhipu".into(),
        )
        .with_session_store(session.clone())
        .with_web_search_control(search_control())
    };
    let reg = make();
    let cfg = zhipu_fixture();
    let get = |id| reg.session_llm_state("desktop", id, Some(&cfg));
    let before = get("a");
    assert!(before.search.supported && before.search.current);
    let set = |enable| {
        reg.set_session_web_search_at(
            "desktop",
            "a",
            enable,
            Some(&before.model.provider),
            Some(&before.model.model),
            Some(before.revision),
            Some(&cfg),
        )
    };
    assert!(!set(false).unwrap().search.current);
    assert!(set(true).is_err());
    assert!(get("b").search.current);
    assert!(
        !make()
            .session_llm_state("desktop", "a", Some(&cfg))
            .search
            .current
    );
    reg.forget_session_model("desktop", "a");
    assert!(get("a").search.current);
}

#[test]
fn session_models_are_isolated_and_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "zhipu"

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.3"
api_key = "secret"
"#,
    )
    .unwrap();
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "zhipu" => Ok(apply_profile(zhipu_fixture(), over)),
            other => Err(format!("unknown provider {other}")),
        },
    );
    let session = rclaw_store::SessionStore::open(rclaw_store::Layout::new(dir.path())).unwrap();
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory.clone())
        .with_session_store(session.clone());
    let fallback = provider.current_config().unwrap();
    let before = reg.session_llm_state("desktop", "chat-a", Some(&fallback));
    assert_eq!(before.model.model, "glm-5.3");

    // 同步到没有原账户的设备时应明确显示失效，并允许重新选择同名模型。
    let member = "ms-123-abcdef-1";
    let remote = serde_json::json!({
        "kind": "paid", "provider": "remote", "model": "glm-5.4", "effort": "low",
        "profile": true, "use_local_endpoint": true,
    });
    session
        .journal()
        .kv_set(
            &rclaw_store::session::session_model_key("desktop", member),
            &remote,
        )
        .unwrap();
    let unavailable = reg.session_llm_state("desktop", member, Some(&fallback));
    assert_eq!(unavailable.model.provider, "remote");
    assert_eq!(unavailable.model.model, "glm-5.4");
    assert_eq!(
        unavailable.model.unavailable_reason.as_deref(),
        Some("invalid_selection")
    );
    assert!(!unavailable.thinking.supported);
    assert!(reg.session_route("desktop", member).is_err());
    assert!(reg
        .set_session_thinking_at("desktop", member, "high", None, None, None, Some(&fallback))
        .is_err());
    let local = reg
        .set_session_model_at(
            "desktop",
            member,
            "glm-5.4",
            Some(&unavailable.model.provider),
            Some(&unavailable.model.model),
            Some(unavailable.revision),
            Some(&fallback),
        )
        .unwrap();
    assert_eq!(local.model.provider, "zhipu");
    assert!(local.model.unavailable_reason.is_none());
    assert!(matches!(
        reg.session_route("desktop", member),
        Ok(SessionRoute::Paid { .. })
    ));

    let changed = reg
        .set_session_model_at(
            "desktop",
            "chat-a",
            "glm-5.4",
            None,
            None,
            Some(before.revision),
            Some(&fallback),
        )
        .unwrap();
    assert_eq!(changed.model.model, "glm-5.4");
    assert_eq!(changed.thinking.current.as_deref(), Some("max"));

    // chat-b 不受影响。
    let other = reg.session_llm_state("desktop", "chat-b", Some(&fallback));
    assert_eq!(other.model.model, "glm-5.3");
    assert!(reg.session_provider("desktop", "chat-b").is_none());
    assert!(reg.session_provider("desktop", "chat-a").is_some());

    let thinking = reg
        .set_session_thinking_at(
            "desktop",
            "chat-a",
            "high",
            Some(&changed.model.provider),
            Some(&changed.model.model),
            Some(changed.revision),
            Some(&fallback),
        )
        .unwrap();
    assert_eq!(thinking.thinking.current.as_deref(), Some("high"));
    let other_after = reg.session_llm_state("desktop", "chat-b", Some(&fallback));
    assert_eq!(other_after.model.model, "glm-5.3");
    assert_eq!(other_after.thinking.current, None);

    // 重新装配后仍从 state.sqlite 读回 chat-a 的选择。
    let reg2 = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory.clone())
        .with_session_store(session.clone());
    let reloaded = reg2.session_llm_state("desktop", "chat-a", None);
    assert_eq!(reloaded.model.model, "glm-5.4");
    assert_eq!(reloaded.thinking.current.as_deref(), Some("high"));

    // 「提交状态未知」分支只失效缓存/推进 epoch、不删持久化 KV：冷读按数据库
    // 恢复同一选择，失效前的旧 revision 仍被拒绝。
    {
        let _guard = reg.session_mutation_guard().expect("config 锁可用");
        reg.invalidate_all_session_models_locked();
    }
    let recovered = reg
        .session_provider("desktop", "chat-a")
        .expect("提交状态未知时不得删除持久化 KV")
        .config_snapshot()
        .expect("ProtocolProvider 快照");
    assert_eq!(recovered.default_model, "glm-5.4");
    assert_eq!(
        crate::thinking::state_from_config(&recovered)
            .current
            .as_deref(),
        Some("high")
    );
    let stale_after_unknown = reg
        .set_session_model_at(
            "desktop",
            "chat-a",
            "glm-5.4",
            None,
            None,
            Some(thinking.revision),
            Some(&fallback),
        )
        .expect_err("失效前的 revision 必须过期");
    assert!(
        stale_after_unknown.contains("状态已更新"),
        "{stale_after_unknown}"
    );

    // 全清推进版本地板：清理前的旧 revision 提交必须被拒绝。
    reg.forget_all_session_models();
    let stale = reg
        .set_session_model_at(
            "desktop",
            "chat-a",
            "glm-5.4",
            None,
            None,
            Some(thinking.revision),
            Some(&fallback),
        )
        .expect_err("清理前的 revision 必须过期");
    assert!(stale.contains("状态已更新"), "{stale}");

    // 启动预算超过目标窗口时拒绝切换（而不是等远端超限）。
    let guarded = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory.clone())
        .with_session_store(session.clone())
        .with_session_budget(900_000, 90_000);
    let guarded_state = guarded.session_llm_state("desktop", "chat-a", Some(&fallback));
    assert_eq!(guarded_state.model.model, "glm-5.3");
    let budget = guarded
        .set_session_model_at(
            "desktop",
            "chat-a",
            "glm-5.4",
            None,
            None,
            Some(guarded_state.revision),
            Some(&fallback),
        )
        .expect_err("预算超过模型窗口应拒绝");
    assert!(budget.contains("压缩预算"), "{budget}");

    // 直接对 bot/默认配置调档（未显式选模型）只保存档位；重启后不得套入
    // profile 的 max_tokens 等整组参数。
    let mut bot_default = zhipu_fixture();
    bot_default.default_model = "glm-5.4".into();
    bot_default.max_tokens = 4_096;
    reg2.set_session_thinking_at(
        "desktop",
        "chat-c",
        "high",
        None,
        None,
        Some(0),
        Some(&bot_default),
    )
    .unwrap();
    let reg3 = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory.clone())
        .with_session_store(session.clone());
    let restored = reg3
        .session_provider("desktop", "chat-c")
        .expect("调档覆盖应可恢复")
        .config_snapshot()
        .expect("ProtocolProvider 快照");
    assert_eq!(restored.default_model, "glm-5.4");
    assert_eq!(restored.max_tokens, 4_096, "调档不应套 profile 输出上限");
    assert_eq!(restored.reasoning.effort.as_deref(), Some("high"));
}

#[test]
fn missing_provider_is_added_before_session_model_switch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "zhipu"

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.3"
api_key = "secret"
"#,
    )
    .unwrap();
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "zhipu" => Ok(apply_profile(zhipu_fixture(), over)),
            other => Err(format!("unknown provider {other}")),
        },
    );
    let session = rclaw_store::SessionStore::open(rclaw_store::Layout::new(dir.path())).unwrap();
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory)
        .with_session_store(session);
    let fallback = provider.current_config().unwrap();
    let before = reg.session_llm_state("desktop", "chat-a", Some(&fallback));

    let error = reg
        .set_session_model_at(
            "desktop",
            "chat-a",
            "deepseek-flash",
            Some(&before.model.provider),
            Some(&before.model.model),
            Some(before.revision),
            Some(&fallback),
        )
        .expect_err("缺少 provider 时应先补条目并提示填 key");
    assert!(
        error.contains("已自动在 rclaw.toml 中添加 provider「deepseek」"),
        "{error}"
    );
    assert!(error.contains("api_key"), "{error}");
    // 本次切换不生效：会话仍跟随默认配置。
    assert!(reg.session_provider("desktop", "chat-a").is_none());

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("name = \"deepseek\""), "{text}");
    assert!(text.contains("api_key = \"\""), "{text}");
    assert!(
        text.contains("base_url = \"https://api.deepseek.com/v1\""),
        "{text}"
    );

    // 条目已在但 key 仍为空：再次选择给出同一条「先填 api_key」提示，而不是
    // 构造期的技术错误。
    let again = reg
        .set_session_model_at(
            "desktop",
            "chat-a",
            "deepseek-flash",
            Some(&before.model.provider),
            Some(&before.model.model),
            Some(before.revision),
            Some(&fallback),
        )
        .expect_err("key 为空时不得切换");
    assert!(again.contains("还没有配置 api_key"), "{again}");
}

#[test]
fn set_model_switches_runtime_and_persists_all_params() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "zhipu"

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.3"
api_key = "secret"
"#,
    )
    .unwrap();

    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "zhipu" => Ok(apply_profile(zhipu_fixture(), over)),
            "deepseek" => Ok(apply_profile(deepseek_fixture(), over)),
            other => Err(format!("unknown provider {other}")),
        },
    );
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory);

    let state = reg.set_model("glm-5.3-flash", None, None).unwrap();
    assert_eq!(state.model.model, "glm-5.3-flash");
    assert!(state.thinking.supported);

    let (model, base_url) = provider.current_model().unwrap();
    assert_eq!(model, "glm-5.3-flash");
    assert_eq!(base_url, "https://open.bigmodel.cn/api/coding/paas/v4");
    assert!(provider.supports_multimodal());

    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("model = \"glm-5.3-flash\""));
    assert!(text.contains("base_url = \"https://open.bigmodel.cn/api/coding/paas/v4\""));
    assert!(text.contains("api_key = \"secret\""));
    // 原 toml 无 context_length 行 → 切换时补写为 1000000。
    assert!(text.contains("context_length = 1000000"));
    // 整组参数联动：max_tokens / thinking / reasoning_effort / media_wire 一并写回。
    assert!(text.contains("max_tokens = 128000"), "{text}");
    assert!(text.contains("thinking = \"enabled\""), "{text}");
    assert!(text.contains("reasoning_effort = \"max\""), "{text}");
    assert!(text.contains("media_wire = \"openai\""), "{text}");
}

// 纯函数行编辑器（replace_provider_fields / replace_web_search_* / parse_toml_key）的
// 行为已迁至 rclaw-store 的 RclawToml（toml_edit 注释保真，C6），测试见
// rclaw-store/src/toml_file.rs；此处只保留经 SlashRegistry 的持久化集成测试。

fn deepseek_fixture() -> rclaw_llm::ProviderConfig {
    use rclaw_llm::{
        AuthScheme, Dialect, MaxTokensKey, MediaWire, ProtocolKind, ProviderFlavor,
        ReasoningConfig, ReasoningField,
    };
    use secrecy::SecretString;

    rclaw_llm::ProviderConfig {
        name: "deepseek".into(),
        base_url: "https://api.deepseek.com/v1".into(),
        auth: AuthScheme::Bearer,
        api_key: SecretString::from(String::from("deepseek-secret")),
        default_model: "deepseek-v4-pro".into(),
        protocol: ProtocolKind::OpenAiCompat,
        dialect: Dialect {
            reasoning_field: ReasoningField::ReasoningContent,
            supports_tool_choice: true,
            max_tokens_key: MaxTokensKey::MaxTokens,
            classify_upstream_busy: true,
        },
        flavor: ProviderFlavor::DeepSeek,
        media_wire: MediaWire::DeepSeek,
        reasoning: ReasoningConfig::default(),
        max_tokens: 4096,
        request_timeout_secs: 300,
        max_tool_calls: 128,
    }
}

fn qwen_fixture() -> rclaw_llm::ProviderConfig {
    let mut cfg = deepseek_fixture();
    cfg.name = "qwen".into();
    // 国际站端点：切换模型后必须原样保留（key 与区域绑定）。
    cfg.base_url = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1".into();
    cfg.api_key = secrecy::SecretString::from(String::from("qwen-intl-secret"));
    cfg.default_model = "qwen4-max".into();
    cfg.flavor = rclaw_llm::ProviderFlavor::Qwen;
    cfg.media_wire = rclaw_llm::MediaWire::OpenAiCompat;
    cfg
}

fn hunyuan_fixture() -> rclaw_llm::ProviderConfig {
    let mut cfg = deepseek_fixture();
    cfg.name = "hunyuan".into();
    cfg.base_url = "https://tokenhub.tencentmaas.com/v1".into();
    cfg.api_key = secrecy::SecretString::from(String::from("hunyuan-secret"));
    cfg.default_model = "hy4-flash".into();
    cfg.flavor = rclaw_llm::ProviderFlavor::Hunyuan;
    cfg.media_wire = rclaw_llm::MediaWire::OpenAiCompat;
    cfg
}

#[test]
fn llmodel_switches_across_provider_with_all_params() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "zhipu"

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.3-flash"
api_key = "zhipu-secret"

[[llm.providers]]
name = "deepseek"
base_url = "https://api.deepseek.com/v1"
model = "deepseek-v4-pro"
api_key = "deepseek-secret"
context_length = 131072
"#,
    )
    .unwrap();

    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "zhipu" => Ok(apply_profile(zhipu_fixture(), over)),
            "deepseek" => Ok(apply_profile(deepseek_fixture(), over)),
            other => Err(format!("unknown provider {other}")),
        },
    );
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory);

    let state = reg.set_model("deepseek-flash", None, None).unwrap();
    assert_eq!(state.model.provider, "deepseek");
    assert_eq!(state.model.model, "deepseek-flash");
    assert_eq!(state.thinking.current.as_deref(), Some("high"));

    // 运行时：整组参数都换（provider / model / base_url / max_tokens / media / effort）。
    let cfg = provider.current_config().unwrap();
    assert_eq!(cfg.name, "deepseek");
    assert_eq!(cfg.default_model, "deepseek-flash");
    assert_eq!(cfg.base_url, "https://api.deepseek.com/v1");
    assert_eq!(cfg.max_tokens, 128_000);
    assert_eq!(cfg.media_wire, rclaw_llm::MediaWire::DeepSeek);
    assert_eq!(cfg.reasoning.thinking, Some(true));
    assert_eq!(cfg.reasoning.effort.as_deref(), Some("high"));
    assert_eq!(reg.selected_provider(), "deepseek");

    // 持久化：一次写盘，[llm].provider 与目标条目全字段都更新，且不碰另一个 provider。
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("provider = \"deepseek\""), "{text}");
    assert!(text.contains("model = \"deepseek-flash\""), "{text}");
    assert!(text.contains("context_length = 1048576"), "{text}");
    assert!(text.contains("max_tokens = 128000"), "{text}");
    assert!(text.contains("media_wire = \"deepseek\""), "{text}");
    assert!(text.contains("reasoning_effort = \"high\""), "{text}");
    assert!(text.contains("api_key = \"deepseek-secret\""), "{text}");
    assert!(text.contains("api_key = \"zhipu-secret\""), "{text}");
}

/// 国际站条目的端点必须原样保留：`set_model` 不得把 base_url 强制改回 canonical
/// 中国站——那会把国际站 key 发到中国站（必然 401）并静默覆盖用户配置（dsh r2 P0）。
#[test]
fn set_model_preserves_international_official_endpoint() {
    const INTL: &str = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "qwen"

[[llm.providers]]
name = "qwen"
base_url = "https://dashscope-intl.aliyuncs.com/compatible-mode/v1"
model = "qwen4-max"
api_key = "qwen-intl-secret"
"#,
    )
    .unwrap();
    let provider = Arc::new(SwappableProvider::new(qwen_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "qwen" => Ok(apply_profile(qwen_fixture(), over)),
            other => Err(format!("unknown provider {other}")),
        },
    );
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "qwen".into())
        .with_provider_factory(factory);

    let state = reg.set_model("qwen3.8-flash", None, None).unwrap();
    assert_eq!(state.model.provider, "qwen");
    assert_eq!(state.model.model, "qwen3.8-flash");

    // 运行时与磁盘都保留国际站端点（不回到中国站 canonical）。
    let cfg = provider.current_config().unwrap();
    assert_eq!(cfg.base_url, INTL);
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(&format!("base_url = \"{INTL}\"")), "{text}");
    assert!(
        !text.contains("base_url = \"https://dashscope.aliyuncs.com/compatible-mode/v1\""),
        "国际站条目写盘不得被改回中国站: {text}"
    );
    assert!(text.contains("model = \"qwen3.8-flash\""), "{text}");
    assert!(text.contains("api_key = \"qwen-intl-secret\""), "{text}");

    let state = reg.set_model("qwen3.8-omni-flash", None, None).unwrap();
    assert_eq!(state.thinking.current.as_deref(), Some("medium"));
    let cfg = provider.current_config().unwrap();
    assert_eq!(cfg.base_url, INTL);
    assert!(rclaw_llm::config::model_supports_audio_input(
        &cfg.default_model
    ));
}

/// 官方域名 + 显式写错 flavor：profile 模型会按错误方言发请求（qwen4 发 thinking
/// 对象而非 reasoning_effort），模型切换必须拒绝（dsh r7 P2）。
#[test]
fn profile_model_rejects_mismatched_explicit_flavor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "qwen"

[[llm.providers]]
name = "qwen"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
model = "qwen4-max"
api_key = "qwen-secret"
flavor = "generic"
"#,
    )
    .unwrap();
    let mut generic_fixture = qwen_fixture();
    generic_fixture.flavor = rclaw_llm::ProviderFlavor::Generic;
    let provider = Arc::new(SwappableProvider::new(qwen_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        move |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "qwen" => Ok(apply_profile(generic_fixture.clone(), over)),
            other => Err(format!("unknown provider {other}")),
        },
    );
    let reg = SlashRegistry::new(provider, path, "qwen".into()).with_provider_factory(factory);
    let error = reg.set_model("qwen3.8-flash", None, None).unwrap_err();
    assert!(error.contains("能力族"), "{error}");
}

/// 官方端点域名族：与能力族判定（`ProviderFlavor::detect`）同源的区域/工作区端点
/// 放行，非官方来源一律拒绝（dsh r2 P1）。
#[test]
fn official_profile_origins_cover_regional_and_workspace_endpoints() {
    let qwen = resolve_model_spec("qwen4-max").unwrap();
    for url in [
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        "https://ws-12345.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
    ] {
        assert!(same_origin_official(url, qwen), "应放行 {url}");
    }
    assert!(!same_origin_official(
        "https://dashscope-proxy.example.com/v1",
        qwen
    ));
    assert!(!same_origin_official(
        "http://dashscope.aliyuncs.com/compatible-mode/v1",
        qwen
    ));

    let kimi = resolve_model_spec("kimi-k3.1-pro").unwrap();
    for url in [
        "https://api.moonshot.cn/v1",
        "https://api.moonshot.ai/v1",
        "https://api.kimi.com/coding/v1",
        "https://api.kimi.ai/coding/v1",
    ] {
        assert!(same_origin_official(url, kimi), "应放行 {url}");
    }

    let hunyuan = resolve_model_spec("hy4").unwrap();
    for url in [
        "https://tokenhub.tencentmaas.com/v1",
        "https://tokenhub-intl.tencentmaas.com/v1",
        "https://api.hunyuan.cloud.tencent.com/v1",
    ] {
        assert!(same_origin_official(url, hunyuan), "应放行 {url}");
    }
    assert!(!same_origin_official(
        "https://hunyuan-proxy.example.com/v1",
        hunyuan
    ));
}

#[test]
fn llmodel_refuses_when_global_model_override_present() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "zhipu"
model = "glm-5.3-flash"

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.3-flash"
api_key = "secret"
"#,
    )
    .unwrap();
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "zhipu" => Ok(apply_profile(zhipu_fixture(), over)),
            "deepseek" => Ok(apply_profile(deepseek_fixture(), over)),
            other => Err(format!("unknown provider {other}")),
        },
    );
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory);

    let error = reg.set_model("glm-5.4", None, None).unwrap_err();
    assert!(error.contains("全局覆盖"), "{error}");
    // 写盘失败发生在发布之前：运行时与磁盘都保持原样。
    assert!(error.contains("未改动"), "{error}");
    let (model, _) = provider.current_model().unwrap();
    assert_eq!(model, "glm-5.3");
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("model = \"glm-5.3-flash\""), "{text}");
}

#[test]
fn llmodel_refuses_to_move_proxy_credentials_to_official_origin() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "zhipu"

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.3-flash"
api_key = "zhipu-secret"

[[llm.providers]]
name = "deepseek"
base_url = "https://deepseek-proxy.example.com/v1"
model = "deepseek-flash"
api_key = "proxy-secret"
"#,
    )
    .unwrap();
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "zhipu" => Ok(apply_profile(zhipu_fixture(), over)),
            "deepseek" => {
                let mut cfg = deepseek_fixture();
                cfg.base_url = "https://deepseek-proxy.example.com/v1".into();
                Ok(apply_profile(cfg, over))
            }
            other => Err(format!("unknown provider {other}")),
        },
    );
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory);

    let error = reg.set_model("deepseek-flash", None, None).unwrap_err();
    assert!(error.contains("不同源"), "{error}");
    assert!(error.contains("未改动"), "{error}");
    let cfg = provider.current_config().unwrap();
    assert_eq!(cfg.name, "zhipu");
    assert_eq!(cfg.default_model, "glm-5.3");
    assert_eq!(reg.selected_provider(), "zhipu");
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("provider = \"zhipu\""), "{text}");
}

#[test]
fn search_without_control_reports_unavailable() {
    let reg = make_registry();
    let CommandOutcome::Handled(resp) = reg.try_handle("/search") else {
        panic!("应为 Handled");
    };
    assert!(resp.contains("web_search 未启用"), "{resp}");
}

#[test]
fn search_command_changes_order_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(&path, web_search_config_text()).unwrap();
    let control = search_control();
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let reg = SlashRegistry::new(provider, path.clone(), "zhipu".into())
        .with_web_search_control(control.clone());

    let CommandOutcome::Handled(resp) = reg.try_handle("/search") else {
        panic!("应为 Handled");
    };
    assert!(resp.contains("doubao-custom"), "{resp}");
    assert!(resp.contains("primary"), "{resp}");

    let CommandOutcome::Handled(resp) = reg.try_handle("/search tavily") else {
        panic!("应为 Handled");
    };
    assert!(resp.contains("设为首选"), "{resp}");
    assert_eq!(control.order()[0], BackendId::Tavily);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("order = [\"tavily\", \"doubao-custom\", \"zhipu\", \"doubao-global\"]"));
}

#[test]
fn search_command_disables_and_reenables_provider() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(&path, web_search_config_text()).unwrap();
    let control = search_control();
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let reg = SlashRegistry::new(provider, path.clone(), "zhipu".into())
        .with_web_search_control(control.clone());

    let CommandOutcome::Handled(resp) = reg.try_handle("/search dis doubao-custom") else {
        panic!("应为 Handled");
    };
    assert!(resp.contains("已禁用"), "{resp}");
    assert!(!control.is_enabled(BackendId::DoubaoCustom));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("[web_search.doubao_custom]\nenabled = false"));

    let CommandOutcome::Handled(resp) = reg.try_handle("/search en doubao-custom") else {
        panic!("应为 Handled");
    };
    assert!(resp.contains("已启用并清除阻塞状态"), "{resp}");
    assert!(control.is_enabled(BackendId::DoubaoCustom));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("[web_search.doubao_custom]\nenabled = true"));
}

#[test]
fn searchfallback_command_toggles_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(&path, web_search_config_text()).unwrap();
    let control = search_control();
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let reg = SlashRegistry::new(provider, path.clone(), "zhipu".into())
        .with_web_search_control(control.clone());

    let CommandOutcome::Handled(resp) = reg.try_handle("/searchfallback") else {
        panic!("应为 Handled");
    };
    assert!(resp.contains("开启"), "{resp}");

    let CommandOutcome::Handled(resp) = reg.try_handle("/searchfallback off") else {
        panic!("应为 Handled");
    };
    assert!(resp.contains("已关闭"), "{resp}");
    assert!(!control.fallback_enabled());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("fallback = false"));

    let CommandOutcome::Handled(resp) = reg.try_handle("/searchfallback on") else {
        panic!("应为 Handled");
    };
    assert!(resp.contains("已开启"), "{resp}");
    assert!(control.fallback_enabled());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("fallback = true"));
}

#[test]
fn search_commands_do_not_change_runtime_when_persistence_fails() {
    let dir = tempfile::tempdir().unwrap();
    let missing_path = dir.path().join("missing").join("rclaw.toml");
    let control = search_control();
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let reg = SlashRegistry::new(provider, missing_path, "zhipu".into())
        .with_web_search_control(control.clone());

    let CommandOutcome::Handled(disable) = reg.try_handle("/search dis doubao-custom") else {
        panic!("应为 Handled");
    };
    assert!(disable.contains("运行时状态未改动"), "{disable}");
    assert!(control.is_enabled(BackendId::DoubaoCustom));

    let CommandOutcome::Handled(reorder) = reg.try_handle("/search tavily") else {
        panic!("应为 Handled");
    };
    assert!(reorder.contains("运行时顺序未改动"), "{reorder}");
    assert_eq!(control.order()[0], BackendId::DoubaoCustom);

    let CommandOutcome::Handled(fallback) = reg.try_handle("/searchfallback off") else {
        panic!("应为 Handled");
    };
    assert!(fallback.contains("运行时 fallback 未改动"), "{fallback}");
    assert!(control.fallback_enabled());
}

fn search_control() -> Arc<WebSearchControl> {
    Arc::new(
        WebSearchControl::new(
            vec![
                BackendId::DoubaoCustom,
                BackendId::Tavily,
                BackendId::Zhipu,
                BackendId::DoubaoGlobal,
            ],
            &[
                (BackendId::DoubaoCustom, true),
                (BackendId::Tavily, true),
                (BackendId::Zhipu, true),
                (BackendId::DoubaoGlobal, true),
            ],
            true,
            3,
            std::time::Duration::from_secs(60),
        )
        .unwrap(),
    )
}

fn web_search_config_text() -> &'static str {
    "[web_search]\n\
enabled = true\n\
order = [\"doubao-custom\", \"tavily\", \"zhipu\", \"doubao-global\"]\n\
fallback = true\n\
\n\
[web_search.doubao_custom]\n\
enabled = true\n\
api_key = \"custom-test\"\n\
\n\
[web_search.tavily]\n\
enabled = true\n\
api_keys = [\"tavily-test\"]\n\
\n\
[web_search.zhipu]\n\
enabled = true\n\
api_key = \"zhipu-test\"\n\
\n\
[web_search.doubao_global]\n\
enabled = true\n\
api_key = \"global-test\"\n"
}

// 构造一个 registry 用于命令派发测试（provider 句柄用真实 SwappableProvider，
// 但这些用例不真正触发网络调用——只测派发与文本生成逻辑）。
fn make_registry() -> SlashRegistry {
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    SlashRegistry::new(provider, PathBuf::from("rclaw.toml"), "zhipu".into())
}

// 测试夹具：直接构造一份合法的 ProviderConfig（避免依赖 rclaw-cli 的 Config）。
fn zhipu_fixture() -> rclaw_llm::ProviderConfig {
    use rclaw_llm::{
        AuthScheme, Dialect, MaxTokensKey, MediaWire, ProtocolKind, ProviderFlavor,
        ReasoningConfig, ReasoningField,
    };
    use secrecy::SecretString;

    rclaw_llm::ProviderConfig {
        name: "zhipu".into(),
        base_url: "https://open.bigmodel.cn/api/coding/paas/v4".into(),
        auth: AuthScheme::Bearer,
        api_key: SecretString::from(String::from("test-api-key")),
        default_model: "glm-5.3".into(),
        protocol: ProtocolKind::OpenAiCompat,
        dialect: Dialect {
            reasoning_field: ReasoningField::ReasoningContent,
            supports_tool_choice: true,
            max_tokens_key: MaxTokensKey::MaxTokens,
            classify_upstream_busy: false,
        },
        flavor: ProviderFlavor::Zhipu,
        media_wire: MediaWire::OpenAiCompat,
        reasoning: ReasoningConfig::default(),
        max_tokens: 4096,
        request_timeout_secs: 300,
        max_tool_calls: 128,
    }
}

// ---------------------------------------------------------------------------
// 思考强度（与 /llmodel 同锁的配置事务）
// ---------------------------------------------------------------------------

fn thinking_fixture(model: &str) -> rclaw_llm::ProviderConfig {
    let mut cfg = zhipu_fixture();
    cfg.default_model = model.into();
    cfg
}

fn thinking_config(path: &std::path::Path, provider: &str, model: &str) {
    std::fs::write(
        path,
        format!(
            r#"[llm]
provider = "{provider}"

[[llm.providers]]
name = "{provider}"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "{model}"
api_key = "secret"
"#
        ),
    )
    .unwrap();
}

#[test]
fn set_thinking_persists_level_and_switches_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    thinking_config(&path, "zhipu", "glm-5.3-flash");
    let provider = Arc::new(
        SwappableProvider::new(thinking_fixture("glm-5.3-flash")).expect("build swappable"),
    );
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into());

    let state = reg
        .set_thinking("max", Some("zhipu"), Some("glm-5.3-flash"))
        .unwrap();
    assert_eq!(state.thinking.current.as_deref(), Some("max"));
    assert_eq!(state.model.model, "glm-5.3-flash");
    let cfg = provider.current_config().unwrap();
    assert_eq!(cfg.reasoning.thinking, Some(true));
    assert_eq!(cfg.reasoning.effort.as_deref(), Some("max"));
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("thinking = \"enabled\""), "{text}");
    assert!(text.contains("reasoning_effort = \"max\""), "{text}");
}

#[test]
fn set_thinking_disabled_is_deepseek_only_and_clears_effort() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "deepseek"

[[llm.providers]]
name = "deepseek"
base_url = "https://api.deepseek.com/v1"
model = "deepseek-flash"
api_key = "secret"
"#,
    )
    .unwrap();
    let provider = Arc::new(SwappableProvider::new(deepseek_fixture()).expect("build swappable"));
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "deepseek".into());

    // 先写入 effort=max，再关闭：必须证明已有 effort 被删除（而不是原本就没有）。
    let state = reg
        .set_thinking("max", Some("deepseek"), Some("deepseek-v4-pro"))
        .unwrap();
    assert_eq!(state.thinking.current.as_deref(), Some("max"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("reasoning_effort = \"max\""), "{text}");

    let state = reg
        .set_thinking("disabled", Some("deepseek"), Some("deepseek-v4-pro"))
        .unwrap();
    assert_eq!(state.thinking.current.as_deref(), Some("disabled"));
    let cfg = provider.current_config().unwrap();
    assert_eq!(cfg.reasoning.thinking, Some(false));
    assert!(cfg.reasoning.effort.is_none());
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("thinking = \"disabled\""), "{text}");
    assert!(!text.contains("reasoning_effort"), "{text}");

    // 再开回 high：effort 重新写入。
    let state = reg
        .set_thinking("high", Some("deepseek"), Some("deepseek-v4-pro"))
        .unwrap();
    assert_eq!(state.thinking.current.as_deref(), Some("high"));
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains("thinking = \"enabled\""), "{text}");
    assert!(text.contains("reasoning_effort = \"high\""), "{text}");
}

#[test]
fn set_thinking_rejects_stale_expected_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    thinking_config(&path, "zhipu", "glm-5.3-flash");
    let provider = Arc::new(
        SwappableProvider::new(thinking_fixture("glm-5.3-flash")).expect("build swappable"),
    );
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into());

    let error = reg
        .set_thinking("max", Some("zhipu"), Some("glm-5.4"))
        .unwrap_err();
    assert!(error.contains("模型已切换"), "{error}");
    assert_eq!(
        provider.current_config().unwrap().reasoning.effort,
        None,
        "过期提交不得改动运行时"
    );
}

#[test]
fn same_origin_uses_parsed_url_and_effective_port() {
    assert!(same_origin(
        "https://api.deepseek.com/v1",
        "https://api.deepseek.com:443/other"
    ));
    assert!(same_origin(
        "http://api.example.com/a",
        "http://api.example.com:80/b"
    ));
    assert!(!same_origin(
        "https://api.deepseek.com/v1",
        "https://api.deepseek.com.evil/v1"
    ));
    assert!(!same_origin(
        "http://api.deepseek.com/v1",
        "https://api.deepseek.com/v1"
    ));
    assert!(!same_origin("not a url", "https://api.deepseek.com/v1"));
}

#[test]
fn stale_revision_is_rejected_under_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    thinking_config(&path, "zhipu", "glm-5.3-flash");
    let provider = Arc::new(
        SwappableProvider::new(thinking_fixture("glm-5.3-flash")).expect("build swappable"),
    );
    let reg = SlashRegistry::new(provider, path, "zhipu".into());

    let first = reg
        .set_thinking_at("high", None, None, Some(1))
        .expect("初始 revision 应通过");
    assert!(first.revision > 1);
    let error = reg
        .set_thinking_at("max", None, None, Some(1))
        .expect_err("过期 revision 必须拒绝");
    assert!(error.contains("状态已更新"), "{error}");
}

#[test]
fn set_thinking_rejects_disabled_for_glm_flash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    thinking_config(&path, "zhipu", "glm-5.3-flash");
    let provider = Arc::new(
        SwappableProvider::new(thinking_fixture("glm-5.3-flash")).expect("build swappable"),
    );
    let reg = SlashRegistry::new(provider, path, "zhipu".into());
    let error = reg.set_thinking("disabled", None, None).unwrap_err();
    assert!(error.contains("不支持"), "{error}");
}

#[test]
fn session_model_web_to_paid_accepts_web_expected_identity() {
    // 回归（2026-12-09 用户实测）：会话在免费网页模型上时切付费模型，付费分支
    // 曾用 effective_session_config（付费兜底配置）校验 expected，与前端带回的
    // web 厂商身份（glm-web, glm-web/glm-5.3-flash）必然失配，报「模型已切换」。
    // 身份校验统一提前到路由分支之前后，web→付费必须放行。
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "zhipu"

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.3"
api_key = "secret"
"#,
    )
    .unwrap();
    let provider = Arc::new(SwappableProvider::new(zhipu_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "zhipu" => Ok(apply_profile(zhipu_fixture(), over)),
            other => Err(format!("unknown provider {other}")),
        },
    );
    let session = rclaw_store::SessionStore::open(rclaw_store::Layout::new(dir.path())).unwrap();
    let web_models = Arc::new(crate::web_models::WebModels::new(Arc::new(
        rclaw_llm::web::credential::MemoryWebCredentialStore::ephemeral(),
    )));
    let reg = SlashRegistry::new(provider.clone(), path.clone(), "zhipu".into())
        .with_provider_factory(factory.clone())
        .with_session_store(session.clone())
        .with_web_models(web_models);
    let fallback = provider.current_config().unwrap();
    let initial = reg.session_llm_state("desktop", "chat-w", Some(&fallback));

    // 先选清言（desktop 普通会话游客可聊，无需凭据）。
    let web = reg
        .set_session_model_at(
            "desktop",
            "chat-w",
            "glm-web/glm-5.3-flash",
            None,
            None,
            Some(initial.revision),
            Some(&fallback),
        )
        .expect("选 web 模型应成功");
    assert_eq!(web.model.provider, "glm-web");
    assert_eq!(web.model.model, "glm-web/glm-5.3-flash");

    // 核心回归：带着 web 身份与当前 revision 切付费，不得再报「模型已切换」。
    let paid = reg
        .set_session_model_at(
            "desktop",
            "chat-w",
            "glm-5.4",
            Some(&web.model.provider),
            Some(&web.model.model),
            Some(web.revision),
            Some(&fallback),
        )
        .expect("web→付费切换应成功");
    assert_eq!(paid.model.provider, "zhipu");
    assert_eq!(paid.model.model, "glm-5.4");

    // 持久化闭环：重建 registry 冷读，仍是付费选择（kind=paid 覆盖了 kind=web）。
    let reg2 = SlashRegistry::new(provider, path, "zhipu".into())
        .with_provider_factory(factory)
        .with_session_store(session);
    let reloaded = reg2.session_llm_state("desktop", "chat-w", None);
    assert_eq!(reloaded.model.model, "glm-5.4");
}

/// 旧会话 KV 兼容：v2.8.74 允许 hy4/hy4-flash 选 low 档，升级到只开放
/// disabled/high 后，冷读恢复必须把 low 归一到 high 并把归一值写回 KV，
/// 不能让该会话路由报错 / 回退默认 provider（dsh hyflash r1 P0）。
#[test]
fn restored_session_normalizes_legacy_hunyuan_low_effort_to_high() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rclaw.toml");
    std::fs::write(
        &path,
        r#"[llm]
provider = "hunyuan"

[[llm.providers]]
name = "hunyuan"
base_url = "https://tokenhub.tencentmaas.com/v1"
model = "hy4-flash"
api_key = "hunyuan-secret"
"#,
    )
    .unwrap();
    let provider = Arc::new(SwappableProvider::new(hunyuan_fixture()).expect("build swappable"));
    let factory: ProviderFactory = Arc::new(
        |name: &str, _text: &str, over: Option<&ProviderProfileOverride<'_>>| match name {
            "hunyuan" => Ok(apply_profile(hunyuan_fixture(), over)),
            other => Err(format!("unknown provider {other}")),
        },
    );
    let session = rclaw_store::SessionStore::open(rclaw_store::Layout::new(dir.path())).unwrap();
    let key = rclaw_store::session::session_model_key("desktop", "chat-old");
    session
        .journal()
        .kv_set(
            &key,
            &serde_json::json!({
                "kind": "paid",
                "provider": "hunyuan",
                "base_url": "https://tokenhub.tencentmaas.com/v1",
                "model": "hy4-flash",
                "effort": "low",
                "profile": true
            }),
        )
        .unwrap();
    let reg = SlashRegistry::new(provider, path, "hunyuan".into())
        .with_provider_factory(factory)
        .with_session_store(session.clone());

    let entry = reg
        .session_provider("desktop", "chat-old")
        .expect("旧低档会话应能恢复，不得回退默认 provider");
    let cfg = entry.config_snapshot().expect("ProtocolProvider 快照");
    assert_eq!(cfg.default_model, "hy4-flash");
    assert_eq!(cfg.reasoning.thinking, Some(true));
    assert_eq!(cfg.reasoning.effort.as_deref(), Some("high"));
    // KV 中的旧 low 已被归一写回 high。
    let stored = session
        .journal()
        .kv_get(&key)
        .unwrap()
        .expect("会话选择仍在");
    assert_eq!(
        stored.get("effort").and_then(|value| value.as_str()),
        Some("high"),
        "{stored}"
    );
}
