use super::*;

/// 回归保护：仓库根的 `rclaw.toml.example` 必须始终能被 [`Config`] 解析，
/// 且各通道段（如新增的 napcat）字段名 / 类型与结构体一致。这能避免「示例配置与代码漂移」。
#[test]
fn example_config_parses() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("rclaw.toml.example");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("读取 {} 失败: {e}", path.display()));
    let cfg: Config = toml::from_str(&text).expect("rclaw.toml.example 必须可被 Config 解析");
    // napcat 段存在且示例默认未启用，ws_url 为示例值。
    assert_eq!(cfg.napcat.enabled, Some(false));
    assert_eq!(cfg.napcat.ws_url.as_deref(), Some("ws://127.0.0.1:3001"));
    // 示例显式配置的群响应模式是 at_only（群内仅@机器人时响应）。
    assert_eq!(cfg.napcat.group_response_mode, "at_only");
    assert_eq!(
        cfg.napcat.send_chunk_bytes,
        NapCatConfig::default().send_chunk_bytes
    );
    // 示例显式给出的压缩摘要上限必须是 12_000（不是旧的 2048）。
    assert_eq!(cfg.agent.compression_summary_max_tokens, 12_000);
    // 示例显式给出动态工作流启用方式默认值 always。
    assert_eq!(cfg.agent.workflow_activation, WorkflowActivation::Always);
}

/// `[agent] workflow_activation`：缺省 always；`"command"` 可解析；非法取值在解析期拒绝
/// （配置面板保存前走 `Config::parse_str`，错误信息要能说明合法取值）。
#[test]
fn workflow_activation_parses_defaults_and_rejects_unknown() {
    let default_cfg: Config = toml::from_str("").unwrap();
    assert_eq!(
        default_cfg.agent.workflow_activation,
        WorkflowActivation::Always
    );
    assert_eq!(
        AgentSection::default().workflow_activation,
        WorkflowActivation::Always
    );

    let command: Config = toml::from_str("[agent]\nworkflow_activation = \"command\"\n").unwrap();
    assert_eq!(
        command.agent.workflow_activation,
        WorkflowActivation::Command
    );
    assert_eq!(command.agent.workflow_activation.as_str(), "command");

    // `{:#}` 展示 anyhow 链：外层「配置解析失败」+ 里层 toml 的 `unknown variant … expected …`。
    let error = Config::parse_str("[agent]\nworkflow_activation = \"sometimes\"\n").unwrap_err();
    let error = format!("{error:#}");
    assert!(
        error.contains("command") && error.contains("always"),
        "错误信息应列出合法取值: {error}"
    );
}

/// 配置面板的下拉选项表（`rclaw_store::config_doc::options_of`，store 不能依赖 runtime 所以
/// 手工维护）必须与 `WorkflowActivation` 的变体一一对应，且每个选项都能解析回同一枚举值。
#[test]
fn config_panel_options_track_workflow_activation_variants() {
    let doc = rclaw_store::config_doc::parse_example(rclaw_store::config_doc::EXAMPLE);
    let item = doc
        .sections
        .iter()
        .find(|s| s.path == "agent")
        .and_then(|s| s.items.iter().find(|i| i.key == "workflow_activation"))
        .expect("面板应收录 agent.workflow_activation");
    let mut options = item.options.clone();
    options.sort();
    let mut variants: Vec<String> = WorkflowActivation::ALL
        .iter()
        .map(|v| v.as_str().to_string())
        .collect();
    variants.sort();
    assert_eq!(options, variants, "面板选项与枚举变体漂移");
    for variant in WorkflowActivation::ALL {
        let cfg: Config = toml::from_str(&format!(
            "[agent]\nworkflow_activation = \"{}\"\n",
            variant.as_str()
        ))
        .unwrap();
        assert_eq!(cfg.agent.workflow_activation, *variant);
    }
}

#[test]
fn llm_request_timeout_defaults_to_300_and_is_configurable() {
    let default_cfg: Config = toml::from_str("").unwrap();
    assert_eq!(default_cfg.llm.request_timeout_secs, 300);
    assert_eq!(default_cfg.llm.max_tool_calls, 256);
    // 评审 fork 迭代上限收敛为 32（旧 256 过大，Hermes 同款成本收敛）。
    assert_eq!(default_cfg.agent.auto_review_max_iters, 32);
    assert_eq!(default_cfg.agent.auto_review_max_input_tokens, 600_000);

    let configured: Config = toml::from_str("[llm]\nrequest_timeout_secs = 420\n").unwrap();
    assert_eq!(configured.llm.request_timeout_secs, 420);
}

#[test]
fn skill_curator_archive_threshold_must_not_precede_stale_threshold() {
    let mut cfg: Config = toml::from_str("").unwrap();
    cfg.agent.skill_stale_after_days = 30;
    cfg.agent.skill_archive_after_days = 29;
    let error = cfg.validate_skill_curator().unwrap_err().to_string();
    assert!(error.contains("skill_archive_after_days"), "{error}");
}

#[test]
fn napcat_max_from_is_parsed_and_forwarded() {
    let cfg: Config = toml::from_str("[napcat]\nmax_from = \"123, *\"\n").unwrap();
    assert_eq!(cfg.napcat.max_from.as_deref(), Some("123, *"));
    assert_eq!(cfg.napcat_channel_config().max_from, "123, *");
}

#[test]
fn napcat_send_chunk_bytes_is_forwarded_and_normalized() {
    let configured: Config = toml::from_str("[napcat]\nsend_chunk_bytes = 8192\n").unwrap();
    assert_eq!(configured.napcat_channel_config().send_chunk_bytes, 8192);

    let zero: Config = toml::from_str("[napcat]\nsend_chunk_bytes = 0\n").unwrap();
    assert_eq!(
        zero.napcat_channel_config().send_chunk_bytes,
        default_napcat_send_chunk_bytes()
    );
}

/// 回归保护：压缩摘要上限默认必须是 12_000，
/// 不能回退到旧的 2048。CLI 默认路径下 `summary_max_tokens` 把它作为绝对 ceiling，2048 会
/// 过早截断大上下文摘要并丢失细节。
#[test]
fn compression_summary_max_tokens_default_is_12000() {
    // manual Default impl 路径。
    assert_eq!(
        AgentSection::default().compression_summary_max_tokens,
        12_000,
    );
    // serde default 路径（TOML 未写该键）。
    let section: AgentSection =
        toml::from_str("").expect("空 [agent] 应可解析（全 serde default）");
    assert_eq!(section.compression_summary_max_tokens, 12_000);
}

#[test]
fn max_concurrent_turns_defaults_to_eight_and_parses_override() {
    let default_cfg: Config = toml::from_str("").unwrap();
    assert_eq!(default_cfg.agent.max_concurrent_turns, 8);

    let configured: Config = toml::from_str("[agent]\nmax_concurrent_turns = 7\n").unwrap();
    assert_eq!(configured.agent.max_concurrent_turns, 7);
}

#[test]
fn goal_audit_and_artifact_keys_default_and_parse() {
    // 第十二轮新增的运行时开关必须能从配置改（AgentOptions 有字段但配置没键 = 永远默认）。
    let default_cfg: Config = toml::from_str("").unwrap();
    assert!(default_cfg.agent.goal_audit_enabled);
    assert_eq!(default_cfg.agent.goal_max_windows, 3);
    assert!(default_cfg.agent.tool_result_artifact_enabled);
    assert_eq!(default_cfg.agent.tool_result_artifact_bytes, 32 * 1024);

    let configured: Config = toml::from_str(
        "[agent]\ngoal_audit_enabled = false\ngoal_max_windows = 1\ntool_result_artifact_enabled = false\ntool_result_artifact_bytes = 4096\n",
    )
    .unwrap();
    assert!(!configured.agent.goal_audit_enabled);
    assert_eq!(configured.agent.goal_max_windows, 1);
    assert!(!configured.agent.tool_result_artifact_enabled);
    assert_eq!(configured.agent.tool_result_artifact_bytes, 4096);
}

#[test]
fn compression_token_budgets_default_to_derived_sentinels() {
    // 0 在 CLI 配置层表示「未显式配置」，main.rs 会用 provider context_length
    // 派生 threshold/tail 预算。
    let cfg: Config = toml::from_str("").unwrap();
    assert_eq!(cfg.agent.compression_threshold_tokens, 0);
    assert_eq!(cfg.agent.compression_tail_token_budget, 0);
}

#[test]
fn mcp_section_parses_from_toml() {
    let toml = r#"
[mcp]
startup_timeout_secs = 15
call_timeout_secs = 45

[mcp.servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

[mcp.servers.filesystem.env]
FOO = "bar"
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    assert_eq!(cfg.mcp.startup_timeout_secs, 15);
    assert_eq!(cfg.mcp.call_timeout_secs, 45);
    let fs = cfg
        .mcp
        .servers
        .get("filesystem")
        .expect("filesystem server");
    assert_eq!(fs.command.as_deref(), Some("npx"));
    assert_eq!(
        fs.args,
        vec!["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
    );
    assert_eq!(fs.env.get("FOO").unwrap(), "bar");
    assert!(fs.enabled, "未显式 enabled 应默认 true");
}

#[test]
fn missing_mcp_section_defaults_to_empty() {
    // 完全没有 [mcp] 段：解析成功且 servers 为空（向后兼容已有 rclaw.toml）。
    let cfg: Config = toml::from_str("").unwrap();
    assert!(cfg.mcp.servers.is_empty());
    assert_eq!(cfg.mcp.startup_timeout_secs, 20); // 全局默认
}

#[test]
fn mcp_unknown_field_is_rejected() {
    // deny_unknown_fields：拼错键名必须在启动期暴露，而非被静默忽略。
    let toml = r#"
[mcp]
startup_timeout_secs = 20
serveers = {}
"#;
    let res: Result<Config, _> = toml::from_str(toml);
    assert!(res.is_err(), "deny_unknown_fields 应拒绝未声明的 mcp 字段");
}

#[test]
fn mcp_server_unknown_field_is_rejected() {
    let toml = r#"
[mcp.servers.x]
command = "npx"
comand = "typo"
"#;
    let res: Result<Config, _> = toml::from_str(toml);
    assert!(res.is_err(), "server 定义内拼错字段应被拒绝");
}

#[test]
fn mcp_env_inline_table_parses() {
    // 对应 rclaw.toml.example「示例 2 (a)」：env 内联表写法。
    let toml = r#"
[mcp.servers.fetch]
command = "uvx"
args = ["mcp-server-fetch"]
env = { HTTP_PROXY = "http://127.0.0.1:7890", HTTPS_PROXY = "http://127.0.0.1:7890" }
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    let fetch = cfg.mcp.servers.get("fetch").unwrap();
    assert_eq!(
        fetch.env.get("HTTP_PROXY").unwrap(),
        "http://127.0.0.1:7890"
    );
    assert_eq!(
        fetch.env.get("HTTPS_PROXY").unwrap(),
        "http://127.0.0.1:7890"
    );
}

#[test]
fn mcp_env_subtable_parses() {
    // 对应 rclaw.toml.example「示例 2 (b)」：[mcp.servers.<name>.env] 子表写法。
    let toml = r#"
[mcp.servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
[mcp.servers.github.env]
GITHUB_PERSONAL_ACCESS_TOKEN = "ghp_xxx"
GITHUB_API_URL = "https://api.github.com"
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    let gh = cfg.mcp.servers.get("github").unwrap();
    assert_eq!(
        gh.env.get("GITHUB_PERSONAL_ACCESS_TOKEN").unwrap(),
        "ghp_xxx"
    );
    assert_eq!(
        gh.env.get("GITHUB_API_URL").unwrap(),
        "https://api.github.com"
    );
}

#[test]
fn mcp_toml_flows_into_resolved() {
    // 端到端：TOML → Config.mcp → McpResolved::build（含默认回退）。
    let toml = r#"
[mcp]
auto_start = false
[mcp.servers.git]
command = "uvx"
args = ["mcp-server-git"]
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    let resolved = rclaw_tools::mcp::config::McpResolved::build(cfg.mcp).unwrap();
    let git = resolved.servers.get("git").unwrap();
    assert_eq!(git.command.as_deref(), Some("uvx"));
    assert!(!git.auto_start, "应回退到 [mcp] 的 auto_start=false");
    assert!(git.enabled);
    assert_eq!(git.startup_timeout_secs, 20); // 全局默认
}

#[test]
fn mcp_http_section_parses_from_toml() {
    let toml = r#"
[mcp.servers.zhipu]
url = "https://open.bigmodel.cn/api/mcp/web_search_prime/mcp"
[mcp.servers.zhipu.headers]
Authorization = "Bearer xxx"
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    let z = cfg.mcp.servers.get("zhipu").unwrap();
    assert_eq!(
        z.url.as_deref(),
        Some("https://open.bigmodel.cn/api/mcp/web_search_prime/mcp")
    );
    assert_eq!(
        z.headers.as_ref().unwrap().get("Authorization").unwrap(),
        "Bearer xxx"
    );
    let resolved = rclaw_tools::mcp::config::McpResolved::build(cfg.mcp).unwrap();
    assert_eq!(
        resolved.servers.get("zhipu").unwrap().transport,
        rclaw_tools::mcp::config::TransportKind::Http
    );
}

#[test]
fn mcp_http_without_url_is_rejected() {
    let toml = r#"
[mcp.servers.bad]
transport = "http"
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    assert!(rclaw_tools::mcp::config::McpResolved::build(cfg.mcp).is_err());
}

// ── [log] 段 ───────────────────────────────────────────────────────────

#[test]
fn log_section_defaults_when_absent() {
    // 无 [log] 段：回退默认——写文件 info、不输出到控制台；dir 留空 → init_tracing 回退到 agent/logs。
    let cfg: Config = toml::from_str("").unwrap();
    assert_eq!(cfg.log.console_level, "info");
    assert_eq!(cfg.log.file_level, "info");
    assert!(!cfg.log.console);
    assert!(cfg.log.file);
    assert_eq!(cfg.log.dir, "");
    assert_eq!(cfg.log.file_name, "rclaw.log");
}

#[test]
fn log_section_overrides_from_toml() {
    // console 与 file 各自独立 level + 独立开关：控制台 debug、文件 trace、只控制台不文件。
    let toml = r#"
[log]
console_level = "debug"
file_level = "trace"
console = true
file = false
dir = "/var/log/rclaw"
file_name = "agent.log"
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    assert_eq!(cfg.log.console_level, "debug");
    assert_eq!(cfg.log.file_level, "trace");
    assert!(cfg.log.console);
    assert!(!cfg.log.file);
    assert_eq!(cfg.log.dir, "/var/log/rclaw");
    assert_eq!(cfg.log.file_name, "agent.log");
}

#[test]
fn log_section_rejects_unknown_field() {
    // deny_unknown_fields：未声明键必须在启动期暴露，而非被静默忽略。
    // 旧版的共享 `level` 已被 console_level/file_level 取代——写入 `level` 同样会被拒。
    let toml = r#"
[log]
level = "info"
"#;
    let res: Result<Config, _> = toml::from_str(toml);
    assert!(
        res.is_err(),
        "deny_unknown_fields 应拒绝未声明的 [log] 字段"
    );
}

// ── [web_search] provider pool ───────────────────────────────────────

#[test]
fn web_search_defaults_to_disabled() {
    let cfg: Config = toml::from_str("").unwrap();
    assert!(!cfg.web_search.enabled);
    assert!(cfg.web_search_runtime_config().unwrap().is_none());
}

#[test]
fn web_search_provider_pool_parses() {
    let toml = r#"
[web_search]
enabled = true
order = ["doubao-custom", "tavily", "zhipu", "doubao-global"]
fallback = false
read_top = 2
max_results = 8

[web_search.doubao_custom]
api_key = "custom-test"

[web_search.tavily]
api_keys = ["tavily-a", "tavily-b"]

[web_search.zhipu]
enabled = false
api_key = "zhipu-test"

[web_search.doubao_global]
api_key = "global-test"
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    let runtime = cfg.web_search_runtime_config().unwrap().unwrap();
    assert_eq!(
        runtime.order,
        vec![
            rclaw_tools::BackendId::DoubaoCustom,
            rclaw_tools::BackendId::Tavily,
            rclaw_tools::BackendId::Zhipu,
            rclaw_tools::BackendId::DoubaoGlobal,
        ]
    );
    assert!(!runtime.fallback);
    assert_eq!(runtime.tool.read_top, 2);
    assert_eq!(runtime.tool.max_results, 8);
    assert_eq!(
        runtime.tavily.unwrap().api_keys,
        vec!["tavily-a".to_string(), "tavily-b".to_string()]
    );
    assert_eq!(
        runtime.doubao_custom.unwrap().variant,
        rclaw_tools::DoubaoVariant::Custom
    );
    assert_eq!(
        runtime.doubao_global.unwrap().variant,
        rclaw_tools::DoubaoVariant::Global
    );
    assert!(
        !runtime
            .enabled
            .iter()
            .find(|(id, _)| *id == rclaw_tools::BackendId::Zhipu)
            .unwrap()
            .1
    );
}

#[test]
fn web_search_empty_order_uses_default_configured_order() {
    let toml = r#"
[web_search]
enabled = true

[web_search.tavily]
api_keys = ["tavily-test"]

[web_search.doubao_global]
api_key = "global-test"
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    let runtime = cfg.web_search_runtime_config().unwrap().unwrap();
    assert_eq!(
        runtime.order,
        vec![
            rclaw_tools::BackendId::Tavily,
            rclaw_tools::BackendId::DoubaoGlobal,
        ]
    );
}

#[test]
fn web_search_rejects_missing_provider_and_invalid_order() {
    let cfg: Config = toml::from_str("[web_search]\nenabled = true\n").unwrap();
    assert!(cfg.web_search_runtime_config().is_err());

    let toml = r#"
[web_search]
enabled = true
order = ["doubao-custom"]

[web_search.doubao_custom]
api_key = "custom-test"

[web_search.tavily]
api_keys = ["tavily-test"]
"#;
    let cfg: Config = toml::from_str(toml).unwrap();
    assert!(cfg.web_search_runtime_config().is_err());

    let custom_only_field = r#"
[web_search]
enabled = true

[web_search.doubao_custom]
api_key = "custom-test"
max_snippet_tokens = 1000
"#;
    let cfg: Config = toml::from_str(custom_only_field).unwrap();
    assert!(cfg.web_search_runtime_config().is_err());
}

#[test]
fn web_search_debug_output_redacts_provider_keys() {
    let cfg: Config = toml::from_str(
        r#"
[web_search]
enabled = true

[web_search.doubao_custom]
api_key = "custom-sensitive-value"

[web_search.tavily]
api_keys = ["tavily-sensitive-value"]
"#,
    )
    .unwrap();
    let rendered = format!("{cfg:?}");
    assert!(!rendered.contains("custom-sensitive-value"));
    assert!(!rendered.contains("tavily-sensitive-value"));
    assert!(rendered.contains("doubao_custom_configured: true"));
    assert!(rendered.contains("tavily_configured: true"));
}

#[test]
fn example_toml_parses() {
    let cfg = parse_config_text(include_str!("../../../../rclaw.toml.example")).unwrap();
    // 示例里 web_search 池是开着的（豆包 Custom / 智谱 / 豆包 Global 配了示例键）。
    assert!(cfg.web_search.enabled);
}

#[test]
fn skills_section_is_optional_and_parses() {
    // 缺省（无 [skills] 段）：None = 运行期取 64 KiB 默认，零行为变化（D7）。
    let cfg = parse_config_text("").unwrap();
    assert_eq!(cfg.skills.max_output_bytes, None);

    let cfg = parse_config_text("[skills]\nmax_output_bytes = 131072\n").unwrap();
    assert_eq!(cfg.skills.max_output_bytes, Some(131_072));

    // deny_unknown_fields：拼错键名必须在启动期暴露。
    let res = parse_config_text("[skills]\nmax_output = 131072\n");
    assert!(
        res.is_err(),
        "deny_unknown_fields 应拒绝未声明的 [skills] 字段"
    );
}

#[test]
fn removed_legacy_web_browser_section_is_ignored() {
    // v2.8.0 删除了 [web_browser] 节（web_browser 工具退役）。旧版本写出的
    // 配置（如 /webbrowser 热切换回写的 engine）升级后必须仍可加载，
    // 否则应用启动即「解析 rclaw.toml 失败」。
    let cfg = parse_config_text(
        "[web_browser]\nengine = \"baidu\"\n\n[llm]\nrequest_timeout_secs = 60\n",
    )
    .unwrap();
    assert_eq!(cfg.llm.request_timeout_secs, 60);
}

#[test]
fn legacy_section_with_windows_path_still_loads() {
    // 遗留节 + 含 `\U` 反斜杠序列的 Windows 路径（TOML 里非法转义）同时出现：
    // 归一化必须先行——`\U` 会让 toml_edit 解析失败、遗留节剥不掉，带病解析
    // 仍然失败。回归用例（codex review 第 3 轮）：load_from_dir 曾先剥离后
    // 归一化，这种配置启动即「解析 rclaw.toml 失败」。
    let text =
        "[web_browser]\nengine = \"baidu\"\n\n[agent]\nbase_dir = \"C:\\Users\\alice\\rclaw\"\n";
    assert!(text.contains("\\U"), "用例应含非法转义 \\U");
    let cfg = parse_config_text(text).unwrap_or_else(|e| panic!("parse failed: {e:#}"));
    // 遗留节已剥离、其余配置正常生效（agent.base_dir 归一化为合法 TOML 转义）。
    assert!(cfg.agent.base_dir.starts_with("C:\\Users\\alice\\rclaw"));
}

#[test]
fn unknown_top_level_keys_are_still_rejected() {
    // 遗留节剥离不得放宽 deny_unknown_fields：拼错的现存/未知键仍要在启动期暴露。
    let res = parse_config_text("[no_such_section]\nkey = 1\n");
    assert!(res.is_err(), "deny_unknown_fields 应拒绝未声明的顶层键");
}

#[test]
fn wxbot_send_pacer_config_defaults_and_zero_clamps() {
    let cfg = Config::default();
    let w = cfg.wxbot_channel_config();
    assert_eq!(w.send_min_gap_sec, 2);
    assert_eq!(w.send_jitter_sec, 3);
    assert_eq!(w.send_window_max, 10);
    assert_eq!(w.send_failure_fuse, 5);

    let mut cfg = Config::default();
    cfg.wxbot.retry_sec = 0;
    cfg.wxbot.backoff_sec = 0;
    let w = cfg.wxbot_channel_config();
    assert_eq!(w.retry_sec, 1, "retry_sec 0 会热循环，必须钳到 1");
    assert_eq!(w.backoff_sec, 1, "backoff_sec 0 会热循环，必须钳到 1");
}

#[test]
fn wxbot_humanize_defaults_and_clamps() {
    let cfg = Config::default();
    let w = cfg.wxbot_channel_config();
    assert!(!w.humanize_enabled, "拟人化默认关闭");
    assert_eq!(w.humanize_think_ms, 600);
    assert_eq!(w.humanize_segment_chars, 60);
    assert_eq!(w.humanize_segment_max, 3);
    assert_eq!(w.humanize_segment_interval_min_ms, 700);
    assert_eq!(w.humanize_segment_interval_max_ms, 1500);

    let mut cfg = Config::default();
    cfg.wxbot.humanize_segment_chars = 0;
    cfg.wxbot.humanize_segment_max = 0;
    cfg.wxbot.humanize_segment_interval_min_ms = 2000;
    cfg.wxbot.humanize_segment_interval_max_ms = 100;
    cfg.wxbot.humanize_think_ms = u64::MAX;
    let w = cfg.wxbot_channel_config();
    assert!(
        w.humanize_segment_chars >= 8,
        "目标字符数过小会切碎任意 UTF-8 字符"
    );
    assert!(w.humanize_segment_max >= 1, "段数下限 1");
    assert!(
        w.humanize_segment_interval_max_ms >= w.humanize_segment_interval_min_ms,
        "段间停顿上限不得小于下限"
    );
    assert!(
        w.humanize_think_ms <= 10_000,
        "think 必须有硬上限，避免长期挂起"
    );
    assert!(
        w.humanize_segment_interval_max_ms <= 30_000,
        "interval 必须有硬上限，避免长期挂起"
    );
    let mut cfg = Config::default();
    cfg.wxbot.chunk_bytes = 1;
    assert!(
        cfg.wxbot_channel_config().send_chunk_bytes >= 4,
        "UTF-8 最小 4 字节，chunk 不得小于 4"
    );
}

#[test]
fn strip_removed_legacy_sections_reports_and_preserves_rest() {
    let text = "# 顶部注释\n[llm]\nprovider = \"deepseek\"\n\n[web_browser]\nengine = \"baidu\"\n";
    let (stripped, removed) = strip_removed_legacy_sections(text);
    assert_eq!(removed, vec!["web_browser"]);
    // 其余内容（含注释与格式）逐字节保留。
    assert_eq!(stripped, "# 顶部注释\n[llm]\nprovider = \"deepseek\"\n");
    // 清理后的文本必须可解析。
    parse_config_text(&stripped).unwrap();
    // 无遗留节时原样返回。
    let (same, none) = strip_removed_legacy_sections("[llm]\nprovider = \"x\"\n");
    assert!(none.is_empty());
    assert_eq!(same, "[llm]\nprovider = \"x\"\n");
}

// ── 启动迁移：默认 DeepSeek provider 条目 + web_search 的 deepseek 项 ──────────

fn migration_fixture() -> String {
    // 旧版默认形态：zhipu 单 provider + 显式 order 不含 deepseek、无 deepseek 子表。
    // order 只列已配置的方式（order 覆盖未配置子表的配置本来就过不了启动校验）。
    "[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \
     \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \
     \"sk-z\"\n\n[web_search]\nenabled = true\norder = [\"zhipu\"]\n\n[web_search.zhipu]\n\
     enabled = true\napi_key = \"sk-z\"\n"
        .to_string()
}

#[test]
fn default_deepseek_migration_adds_provider_and_search_entry() {
    let text = migration_fixture();
    let (next, keys) = ensure_default_deepseek_config(&text).unwrap();
    assert_eq!(
        keys,
        vec!["llm.providers.deepseek", "web_search.deepseek"],
        "两条都要补"
    );
    // 迁移结果必须能通过启动校验（order 覆盖所有已配置子表）。
    let cfg = parse_config_text(&next).unwrap();
    let deepseek = cfg
        .llm
        .providers
        .iter()
        .find(|p| p.name == "deepseek")
        .expect("迁移后应有 deepseek 条目");
    assert_eq!(deepseek.base_url, "https://api.deepseek.com/v1");
    assert_eq!(
        cfg.web_search.order,
        vec!["deepseek", "zhipu"],
        "deepseek 插在 zhipu 之前（canonical 顺序）"
    );
    // 搜索子表补上了且默认停用；占位 key 非空才能过 normalized 校验。
    assert!(cfg.web_search.deepseek.is_some());
    // 幂等：对迁移结果再跑一次不再有改动。
    assert!(ensure_default_deepseek_config(&next).is_none());
}

#[test]
fn default_deepseek_migration_keeps_user_provider_and_comments() {
    let text = migration_fixture();
    let (next, _) = ensure_default_deepseek_config(&text).unwrap();
    // 既有内容（[llm] 头部、zhipu 条目、键序）逐字节保留：新条目追加在数组末尾。
    assert!(
        next.starts_with(&text[..text.find("[[llm.providers]]").unwrap()]),
        "[llm] 段头部必须原样保留"
    );
    let zhipu_end = text.find("\n\n[web_search]").unwrap();
    assert!(
        next.contains(&text[text.find("[[llm.providers]]").unwrap()..zhipu_end]),
        "既有 zhipu 条目必须逐字节保留"
    );
    // 用户自定义 deepseek 条目不被覆盖：已有同名条目时只补搜索侧。
    let custom = "[llm]\nprovider = \"my-ds\"\n\n[[llm.providers]]\nname = \"deepseek\"\n\
                  base_url = \"https://ds.example.com/v1\"\nmodel = \"my-model\"\napi_key = \
                  \"sk-user\"\n\n[web_search]\nenabled = false\norder = [\"tavily\"]\n\n\
                  [web_search.tavily]\nenabled = false\napi_keys = [\"tvly-x\"]\n";
    let (next, keys) = ensure_default_deepseek_config(custom).unwrap();
    assert_eq!(keys, vec!["web_search.deepseek"]);
    assert!(
        next.contains("https://ds.example.com/v1") && next.contains("my-model"),
        "用户自定义条目必须原样保留"
    );
    // zhipu 缺席时 deepseek 追加到 order 末位。
    let cfg = parse_config_text(&next).unwrap();
    assert_eq!(cfg.web_search.order, vec!["tavily", "deepseek"]);
}

#[test]
fn default_deepseek_migration_repairs_order_without_subtable() {
    // order 已含 deepseek 但子表缺失：启动校验会拒绝（order 必须覆盖所有已配置
    // 子表），迁移要把子表补上。
    let text = "[web_search]\nenabled = true\norder = [\"tavily\", \"deepseek\"]\n\n\
                [web_search.tavily]\nenabled = false\napi_keys = [\"tvly-x\"]\n\n[llm]\n\
                provider = \"deepseek\"\n\n[[llm.providers]]\nname = \"deepseek\"\n\
                base_url = \"https://api.deepseek.com/v1\"\nmodel = \"deepseek-flash\"\n\
                api_key = \"sk-ds\"\n";
    let (next, keys) = ensure_default_deepseek_config(text).unwrap();
    assert_eq!(keys, vec!["web_search.deepseek"]);
    parse_config_text(&next).unwrap();
}

#[test]
fn default_deepseek_migration_skips_without_web_search_or_empty_order() {
    // 无 [web_search] 段：只补 provider 条目。
    let text = "[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\n\
               base_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \
               \"glm-5.3-flash\"\napi_key = \"sk-z\"\n";
    let (next, keys) = ensure_default_deepseek_config(text).unwrap();
    assert_eq!(keys, vec!["llm.providers.deepseek"]);
    parse_config_text(&next).unwrap();
    // order 为空数组：启动按已配置子表派生顺序，迁移不造显式列表。
    let text = format!("{text}\n[web_search]\nenabled = true\norder = []\n");
    let (_, keys) = ensure_default_deepseek_config(&text).unwrap();
    assert_eq!(keys, vec!["llm.providers.deepseek"]);
}

#[test]
fn default_deepseek_migration_keeps_order_line_comments() {
    // 多行 order 的行尾注释必须留在原值那一行（toml_edit 把行尾注释挂在后一个
    // 值的 prefix / 数组 trailing 里，插入时要交接，不能让它挪到 deepseek 行尾）。
    let text = "[web_search]\nenabled = true\norder = [\n  \"doubao-custom\", # doubao\n  \"tavily\", # tavily\n  \"zhipu\",\n  \"doubao-global\",\n]\n\n[web_search.zhipu]\nenabled = true\napi_key = \"zk\"\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, _) = ensure_default_deepseek_config(text).unwrap();
    assert!(
        next.contains("  \"tavily\", # tavily\n  \"deepseek\",\n  \"zhipu\","),
        "插入行注释归属错乱:\n{next}"
    );
    parse_config_text(&next).unwrap();
    // 追加到末位（zhipu 缺席）：末值行尾注释同样留在原行。
    let text = "[web_search]\nenabled = true\norder = [\n  \"doubao-custom\", # doubao\n  \"tavily\", # tavily\n]\n\n[web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, _) = ensure_default_deepseek_config(text).unwrap();
    assert!(
        next.contains("  \"tavily\", # tavily\n  \"deepseek\","),
        "追加行注释归属错乱:\n{next}"
    );
    parse_config_text(&next).unwrap();
    // 锚点前的独立说明行（整行注释）不挪到 deepseek 上方、也不被复制。
    let text = "[web_search]\nenabled = true\norder = [\n  \"tavily\", # tavily\n  # Zhipu only\n  \"zhipu\",\n]\n\n[web_search.zhipu]\nenabled = true\napi_key = \"zk\"\n\n[web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, _) = ensure_default_deepseek_config(text).unwrap();
    assert!(
        next.contains("  \"tavily\", # tavily\n  \"deepseek\",\n  # Zhipu only\n  \"zhipu\","),
        "独立说明行被挪动或复制:\n{next}"
    );
    assert!(
        next.matches("# Zhipu only").count() == 1,
        "独立说明被复制:\n{next}"
    );
    parse_config_text(&next).unwrap();
    // 有尾逗号 + 闭括号缩进：末值行尾注释交接，闭括号缩进保留。
    let text = "[web_search]\nenabled = true\norder = [\n  \"tavily\", # tavily\n  ]\n\n[web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, _) = ensure_default_deepseek_config(text).unwrap();
    assert!(
        next.contains("  \"tavily\", # tavily\n  \"deepseek\",\n  ]"),
        "有尾逗号形态注释/缩进错乱:\n{next}"
    );
    parse_config_text(&next).unwrap();
    // 无尾逗号 + 注释 + 独立说明：注释/说明都随 suffix 让给新值（保持在 deepseek
    // 之前、原相对顺序），闭括号前补回换行。
    let text = "[web_search]\nenabled = true\norder = [\n  \"tavily\" # tavily\n  # misc\n]\n\n[web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, _) = ensure_default_deepseek_config(text).unwrap();
    assert!(
        next.contains("  \"tavily\", # tavily\n  # misc\n  \"deepseek\"\n]"),
        "无尾逗号形态布局错乱:\n{next}"
    );
    assert!(
        next.matches("# misc").count() == 1,
        "独立说明丢失或复制:\n{next}"
    );
    parse_config_text(&next).unwrap();
    // 无尾逗号 + 闭括号缩进：缩进留在闭括号前。
    let text = "[web_search]\nenabled = true\norder = [\n  \"tavily\"\n    ]\n\n[web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, _) = ensure_default_deepseek_config(text).unwrap();
    assert!(
        next.contains("  \"tavily\",\n  \"deepseek\"\n    ]"),
        "无尾逗号闭括号缩进错乱:\n{next}"
    );
    parse_config_text(&next).unwrap();
    // 无注释的多行数组追加：deepseek 独占一行，不把逗号挤到独立行。
    let text = "[web_search]\nenabled = true\norder = [\n  \"tavily\"\n]\n\n[web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, _) = ensure_default_deepseek_config(text).unwrap();
    assert!(
        next.contains("  \"tavily\",\n  \"deepseek\"\n]"),
        "无注释多行追加布局错乱（末值无尾逗号是合法 TOML）:\n{next}"
    );
    parse_config_text(&next).unwrap();
    // 尾逗号另起一行 + 注释跟在逗号后：注释挪回原值那一行（逗号被结构化重排，
    // 不做交接就会渲染到 deepseek 行尾）。
    let text = "[web_search]\nenabled = true\norder = [\n  \"tavily\"\n  , # tavily proxy\n    ]\n\n[web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, _) = ensure_default_deepseek_config(text).unwrap();
    assert!(
        next.contains("  \"tavily\",\n# tavily proxy\n  \"deepseek\",\n    ]"),
        "逗号另起一行形态注释归属错乱:\n{next}"
    );
    assert!(
        next.matches("# tavily proxy").count() == 1,
        "注释丢失或复制:\n{next}"
    );
    parse_config_text(&next).unwrap();
    // 尾逗号另起一行 + 两段注释：两段都保留、各自一整行，归属不串行。
    let text = "[web_search]\nenabled = true\norder = [\n  \"tavily\" # 原值说明\n  , # 逗号行说明\n    ]\n\n[web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, _) = ensure_default_deepseek_config(text).unwrap();
    assert!(
        next.contains("  \"tavily\", # 原值说明\n# 逗号行说明\n  \"deepseek\","),
        "两段注释布局错乱:\n{next}"
    );
    assert!(
        next.matches("# 原值说明").count() == 1 && next.matches("# 逗号行说明").count() == 1,
        "注释丢失或复制:\n{next}"
    );
    parse_config_text(&next).unwrap();
}

#[test]
fn load_from_dir_aborts_on_blank_config_file() {
    // 编辑器截断改写窗口：文件存在但空白时启动入口中止（不做迁移写回），否则
    // 编辑器随后写回的内容会被默认配置挤掉。运行中的普通读取入口按「无配置」读
    // 成默认值（与 v2.8.46 一致），也不写盘。
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("rclaw.toml"), "").unwrap();
    let err = Config::load_from_dir_for_startup(dir.path()).unwrap_err();
    assert!(err.to_string().contains("空白"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        "",
        "空白文件不应被改写"
    );
    Config::load_from_dir(dir.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        "",
        "普通读取入口不应改写空白文件"
    );
}

#[test]
fn load_from_dir_does_not_touch_file_when_migration_result_is_invalid() {
    // 先校验后写盘：迁移结果不合法（未识别的顶层键）时文件保持原样。
    let dir = tempfile::tempdir().unwrap();
    let text = "[no_such_section]\nkey = 1\n";
    std::fs::write(dir.path().join("rclaw.toml"), text).unwrap();
    let err = Config::load_from_dir(dir.path()).unwrap_err();
    assert!(err.to_string().contains("解析"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        text,
        "校验失败时文件必须保持原样"
    );
}

#[test]
fn default_deepseek_migration_preserves_crlf_line_endings() {
    // CRLF 配置迁移后仍是 CRLF（toml_edit 渲染是 LF，输出要还原原换行风格）。
    let text = "[llm]\r\nprovider = \"zhipu\"\r\n\r\n[[llm.providers]]\r\nname = \"zhipu\"\r\n\
               base_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\r\nmodel = \
               \"glm-5.3-flash\"\r\napi_key = \"sk-z\"\r\n";
    let (next, keys) = ensure_default_deepseek_config(text).unwrap();
    assert_eq!(keys, vec!["llm.providers.deepseek"]);
    // 除 \r\n 外不得再有裸 \n（toml_edit 渲染是 LF，输出要还原原换行风格）。
    assert!(
        !next.replace("\r\n", "").contains('\n'),
        "迁移输出应保持 CRLF:\n{next:?}"
    );
    assert!(next.contains("name = \"deepseek\"\r\n"));
    parse_config_text(&next).unwrap();
}

// ── 输出上限 vs 模型窗口（context_length 是含提示词的总窗口）──────────────────

/// 旧版向导 custom 预设生成的形态：窗口 128000、provider 没写 max_tokens、全局 128000。
fn legacy_wizard_custom_config() -> String {
    "[llm]\nprovider = \"custom\"\nmax_tokens = 128000\n\n[[llm.providers]]\nname = \"custom\"\n\
     base_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"sk\"\n\
     context_length = 128000\n"
        .to_string()
}

#[test]
fn output_window_validation_rejects_explicit_violation_on_both_write_paths() {
    // 显式 max_tokens 顶满窗口：启动（finish_load）与面板触及 llm 的保存路径
    // （validate_providers_startable → 构造期同一规则）都拒绝，报错指出原因与改法；
    // parse_str 本身不做窗口校验——无关编辑（如改日志级别）不被既有 provider 的
    // 窗口问题拦截。
    let text = "[llm]\nprovider = \"p\"\n\n[[llm.providers]]\nname = \"p\"\n\
                base_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"sk\"\n\
                context_length = 64000\nmax_tokens = 64000\n";
    let err = Config::from_toml(text).unwrap_err().to_string();
    assert!(err.contains("必须小于 context_length (64000)"), "{err}");
    assert!(err.contains("调小"), "{err}");
    // 构造期同一规则：面板触及 llm 的保存经 validate_providers_startable 走到这里。
    let cfg = Config::parse_str(text).unwrap();
    let err = cfg.build_provider_config().unwrap_err().to_string();
    assert!(err.contains("必须小于 context_length (64000)"), "{err}");
    // 恰好小于窗口：通过。
    Config::from_toml(&text.replace("max_tokens = 64000", "max_tokens = 63999")).unwrap();
    // context_length 未声明（0）无法判断：跳过，不拒绝。
    Config::from_toml(
        "[llm]\nprovider = \"p\"\nmax_tokens = 128000\n\n[[llm.providers]]\nname = \"p\"\n\
         base_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"sk\"\n",
    )
    .unwrap();
}

#[test]
fn output_window_repair_fixes_legacy_wizard_custom_config() {
    let text = legacy_wizard_custom_config();
    // 未修复：启动装配拒绝（输出上限顶满窗口）。
    let err = Config::from_toml(&text).unwrap_err();
    assert!(
        err.to_string().contains("必须小于 context_length"),
        "{err:#}"
    );

    let repaired = repair_legacy_provider_entries(&text).unwrap();
    // 按窗口一半补上 provider 自己的输出上限，带说明；其余内容逐字节保留。
    assert!(repaired.contains("max_tokens = 64000"), "{repaired}");
    assert!(
        repaired.contains("# 输出上限必须小于模型窗口"),
        "{repaired}"
    );
    assert!(
        repaired.starts_with(
            "[llm]\nprovider = \"custom\"\nmax_tokens = 128000\n\n[[llm.providers]]\nname = \"custom\"\n\
             base_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"sk\"\ncontext_length = 128000\n"
        ),
        "{repaired}"
    );
    let cfg = Config::from_toml(&repaired).unwrap();
    assert_eq!(cfg.llm.providers[0].max_tokens, Some(64_000));
    // 幂等。
    assert!(repair_legacy_provider_entries(&repaired).is_none());
    // 显式写了 max_tokens 的条目不动（哪怕不合法）：那是用户自己的值，交给校验报错。
    let explicit = text.replace(
        "context_length = 128000\n",
        "context_length = 128000\nmax_tokens = 200000\n",
    );
    assert!(repair_legacy_provider_entries(&explicit).is_none());
    // 窗口够大、继承的全局值没顶满：不动。
    let fine = text.replace("context_length = 128000", "context_length = 1000000");
    assert!(repair_legacy_provider_entries(&fine).is_none());
    // 没有 [llm].max_tokens 时按缺省 4096 比较：窗口 4096 同样顶满。
    let tiny = "[llm]\nprovider = \"p\"\n\n[[llm.providers]]\nname = \"p\"\nbase_url = \
                \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"sk\"\ncontext_length = 4096\n";
    assert!(repair_legacy_provider_entries(tiny)
        .unwrap()
        .contains("max_tokens = 2048"));
}

#[test]
fn output_window_repair_supports_inline_provider_forms() {
    // 顶层内联 llm + 内联 providers 数组。
    let text = "llm = { provider = \"p\", max_tokens = 128000, providers = [{ name = \"p\", \
                base_url = \"https://example.com/v1\", model = \"m\", api_key = \"sk\", \
                context_length = 128000 }] }\n";
    let repaired = repair_legacy_provider_entries(text).unwrap();
    assert!(repaired.contains("max_tokens = 64000"), "{repaired}");
    let cfg = Config::from_toml(&repaired).unwrap();
    assert_eq!(cfg.llm.providers[0].max_tokens, Some(64_000));
    // [llm] 常规表 + providers 内联数组。
    let text = "[llm]\nprovider = \"p\"\nmax_tokens = 128000\nproviders = [{ name = \"p\", \
                base_url = \"https://example.com/v1\", model = \"m\", api_key = \"sk\", \
                context_length = 128000 }]\n";
    let repaired = repair_legacy_provider_entries(text).unwrap();
    let cfg = Config::from_toml(&repaired).unwrap();
    assert_eq!(cfg.llm.providers[0].max_tokens, Some(64_000));
}

#[test]
fn startup_migration_repairs_legacy_wizard_custom_config() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("rclaw.toml"), legacy_wizard_custom_config()).unwrap();
    // 升级后首次启动：迁移补上输出上限（同时补默认 DeepSeek 条目），能启动，修好的
    // 值写回磁盘。
    let cfg = Config::load_from_dir_for_startup(dir.path()).unwrap();
    let custom = cfg
        .llm
        .providers
        .iter()
        .find(|p| p.name == "custom")
        .unwrap();
    assert_eq!(custom.max_tokens, Some(64_000));
    assert!(cfg.llm.providers.iter().any(|p| p.name == "deepseek"));
    let on_disk = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
    assert!(on_disk.contains("max_tokens = 64000"), "{on_disk}");
    // 再次启动不再改写。
    Config::load_from_dir_for_startup(dir.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        on_disk
    );
}

#[test]
fn repair_only_migration_preserves_crlf() {
    // 已有 DeepSeek 条目 → 本次只有输出上限修复这一步改动（经 toml_edit 渲染为 LF）：
    // 原文件是 CRLF 时整体还原，不让迁移改掉换行风格。
    let text = format!(
        "{}\r\n[[llm.providers]]\r\nname = \"deepseek\"\r\nbase_url = \"https://api.deepseek.com/v1\"\r\n\
         model = \"deepseek-flash\"\r\napi_key = \"\"\r\ncontext_length = 1048576\r\nmax_tokens = 128000\r\n",
        legacy_wizard_custom_config().replace('\n', "\r\n")
    );
    let (next, keys) = prepare_config_startup_writes(&text);
    // 既有 DeepSeek 条目只触发输出上限修复；默认 provider 种子（qwen/kimi/hunyuan，
    // deepseek 已存在不再补）同批写入，web_search 段缺失不补搜索项。
    assert_eq!(
        keys,
        vec![
            "llm.providers.qwen",
            "llm.providers.kimi",
            "llm.providers.hunyuan",
            "llm.providers",
        ]
    );
    assert!(
        !next.replace("\r\n", "").contains('\n'),
        "迁移输出应保持 CRLF:\n{next:?}"
    );
    assert!(next.contains("max_tokens = 64000\r\n"), "{next}");
}

#[test]
fn legacy_model_fallback_is_materialized_on_upgrade() {
    // 旧版对未写 model 的 provider 一律按 deepseek-v4-pro 构造——包括 DeepSeek 代理
    // （name/flavor 自定义）。升级后不再静默兜底：启动迁移把旧版实际使用的模型
    // 显式写进条目，旧版能用的配置升级后照常启动（否则装配时报「缺少 model」）。
    let text = "[llm]\nprovider = \"relay\"\n\n[[llm.providers]]\nname = \"relay\"\nbase_url = \
                \"https://relay.example.com/v1\"\nflavor = \"deepseek\"\napi_key = \"sk\"\n";
    let err = Config::from_toml(text)
        .unwrap()
        .build_provider_config()
        .unwrap_err();
    assert!(
        err.to_string().contains("缺少 model"),
        "未迁移时装配应报错: {err:#}"
    );
    let repaired = repair_legacy_provider_entries(text).unwrap();
    assert!(
        repaired.contains("model = \"deepseek-v4-pro\""),
        "{repaired}"
    );
    assert!(
        repaired
            .starts_with("[llm]\nprovider = \"relay\"\n\n[[llm.providers]]\nname = \"relay\"\n"),
        "其余内容逐字节保留: {repaired}"
    );
    let cfg = Config::from_toml(&repaired).unwrap();
    let built = cfg.build_provider_config().unwrap();
    assert_eq!(built.default_model, "deepseek-v4-pro");
    assert_eq!(built.flavor, rclaw_llm::ProviderFlavor::DeepSeek);
    // 幂等。
    assert!(repair_legacy_provider_entries(&repaired).is_none());
    // 条目显式写了 model（哪怕纯空白——旧版按 trim 语义视为未设置）：空白照常补
    // 且保留行尾注释（原值与注释的归属不变）、非空白不动。
    let blank_model = text.replace(
        "base_url = \"https://relay.example.com/v1\"\n",
        "base_url = \"https://relay.example.com/v1\"\nmodel = \"   \" # 由代理选择模型\n",
    );
    let repaired = repair_legacy_provider_entries(&blank_model).unwrap();
    assert!(
        repaired.contains("model = \"deepseek-v4-pro\" # 由代理选择模型"),
        "空白 model 原位替换并保留行尾注释:\n{repaired}"
    );
    assert!(repaired.matches("# 由代理选择模型").count() == 1);
    let set_model = text.replace(
        "base_url = \"https://relay.example.com/v1\"\n",
        "base_url = \"https://relay.example.com/v1\"\nmodel = \"m\"\n",
    );
    assert!(repair_legacy_provider_entries(&set_model).is_none());
    // 全局 [llm].model 覆盖了条目：旧版不依赖兜底，不动。
    let global = "[llm]\nprovider = \"relay\"\nmodel = \"glm-5.4\"\n\n[[llm.providers]]\nname = \"relay\"\nbase_url = \"https://relay.example.com/v1\"\nflavor = \"deepseek\"\napi_key = \"sk\"\n".to_string();
    assert!(repair_legacy_provider_entries(&global).is_none());
    // 空白的全局 model 等于没写：照常补。
    let blank_global = global.replace("model = \"glm-5.4\"", "model = \"   \"");
    assert!(repair_legacy_provider_entries(&blank_global).is_some());
    // 内联条目同样补。
    let inline = "llm = { provider = \"p\", providers = [{ name = \"p\", base_url = \"https://example.com/v1\", api_key = \"sk\" }] }\n";
    let repaired = repair_legacy_provider_entries(inline).unwrap();
    let cfg = Config::from_toml(&repaired).unwrap();
    assert_eq!(
        cfg.llm.providers[0].model.as_deref(),
        Some("deepseek-v4-pro")
    );
}

#[test]
fn blank_model_on_the_default_deepseek_entry_materializes_the_legacy_fallback() {
    // 显式空 model 的 deepseek 同名条目：默认条目迁移因同名跳过，旧配置修复按旧版
    // 实际行为补 deepseek-v4-pro（不是新配置默认的 deepseek-flash）——磁盘上显式化
    // 的是「升级前真正在跑的模型」，行为不变；要 flash 由用户在面板里改。
    let text = "[llm]
provider = \"deepseek\"

[[llm.providers]]
name = \"deepseek\"
                base_url = \"https://api.deepseek.com/v1\"
model = \"\"
api_key = \"sk\"
                context_length = 1048576
max_tokens = 128000
";
    let repaired = repair_legacy_provider_entries(text).unwrap();
    assert!(
        repaired.contains("model = \"deepseek-v4-pro\""),
        "空 model 补旧版实际使用的模型: {repaired}"
    );
    // 走完整启动入口：文件就地改写，且二次启动零改写。
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("rclaw.toml"), text).unwrap();
    let cfg = Config::load_from_dir_for_startup(dir.path()).unwrap();
    assert!(cfg
        .llm
        .providers
        .iter()
        .any(|p| p.model.as_deref() == Some("deepseek-v4-pro")));
    let on_disk = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
    assert!(on_disk.contains("model = \"deepseek-v4-pro\""), "{on_disk}");
    Config::load_from_dir_for_startup(dir.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        on_disk
    );
}

#[test]
fn legacy_repair_preserves_crlf() {
    // 修复函数本身保持输入的换行风格（整文件导入直接落盘它的输出）。
    let text = "[llm]\r\nprovider = \"relay\"\r\nmax_tokens = 128000\r\n\r\n[[llm.providers]]\r\nname = \"relay\"\r\n\
                base_url = \"https://relay.example.com/v1\"\r\nflavor = \"deepseek\"\r\n\
                api_key = \"sk\"\r\ncontext_length = 128000\r\n";
    let repaired = repair_legacy_provider_entries(text).unwrap();
    assert!(
        !repaired.replace("\r\n", "").contains('\n'),
        "修复输出应保持 CRLF:\n{repaired:?}"
    );
    assert!(
        repaired.contains("model = \"deepseek-v4-pro\"\r\n"),
        "{repaired}"
    );
    assert!(repaired.contains("max_tokens = 64000\r\n"), "{repaired}");
}

#[test]
fn spare_provider_with_broken_window_does_not_block_startup() {
    // 启动只装配主 / 评审 provider：备用条目显式写了顶满窗口的输出上限，不该拦住
    // 整个应用；它被真正构造（启用）时由同一规则报错。
    let spare = "[llm]\nprovider = \"main\"\n\n[[llm.providers]]\nname = \"main\"\nbase_url = \
                 \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"sk\"\ncontext_length = 1000000\n\
                 \n[[llm.providers]]\nname = \"spare\"\nbase_url = \"https://example.com/v1\"\n\
                 model = \"m\"\napi_key = \"sk\"\ncontext_length = 4096\nmax_tokens = 4096\n";
    let cfg = Config::from_toml(spare).unwrap();
    cfg.build_provider_config().unwrap();
    Config::parse_str(spare).unwrap();
    let err = cfg
        .build_provider_config_for("spare")
        .unwrap_err()
        .to_string();
    assert!(err.contains("必须小于 context_length (4096)"), "{err}");
    // 评审 provider 启动时也会装配：同样要查。
    let review = format!(
        "[llm]\nprovider = \"main\"\nreview_provider = \"spare\"\n\n{}",
        &spare["[llm]\nprovider = \"main\"\n\n".len()..]
    );
    let err = Config::from_toml(&review).unwrap_err().to_string();
    assert!(
        err.contains("spare") && err.contains("必须小于 context_length"),
        "{err}"
    );
    // 评审 provider 在构造期同样被查（validate_providers_startable 的路径）。
    let cfg = Config::parse_str(&review).unwrap();
    let err = cfg
        .build_provider_config_for("spare")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("spare") && err.contains("必须小于 context_length"),
        "{err}"
    );
}

#[test]
fn web_search_startup_check_matches_startup_semantics() {
    // 与启动期同一条语义校验：order 含未知搜索方式 → 拒绝；示例配置 → 通过。
    let bad = "[web_search]\nenabled = true\norder = [\"unknown-backend\", \"tavily\"]\n\n\
               [web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n";
    let err = check_web_search_for_startup(bad).unwrap_err();
    assert!(err.to_string().contains("web_search"), "{err:#}");
    // 搜索停用时启动期不做语义校验，这里也不做。
    check_web_search_for_startup(&bad.replace("enabled = true", "enabled = false")).unwrap();
    let example = include_str!("../../../../rclaw.toml.example");
    check_web_search_for_startup(example).unwrap();
}

#[test]
fn compression_budget_uses_provider_output_limit() {
    let text =
        legacy_wizard_custom_config().replace("context_length = 128000", "context_length = 200000");
    let mut cfg = Config::from_toml(&text).unwrap();
    // provider 没写 max_tokens → 回退全局 [llm].max_tokens。
    assert_eq!(cfg.selected_effective_max_tokens(), 128_000);
    cfg.llm.providers[0].max_tokens = Some(64_000);
    assert_eq!(cfg.selected_effective_max_tokens(), 64_000);
    // 显式 0 视为未声明（构造期另行拒绝 0）。
    cfg.llm.providers[0].max_tokens = Some(0);
    assert_eq!(cfg.selected_effective_max_tokens(), 128_000);
}

#[test]
fn default_model_fallback_is_limited_to_default_provider() {
    // 未经迁移的解析路径（from_toml 直调）：默认 DeepSeek 条目缺 model → deepseek-flash
    // （与注入 / 示例同源）。启动与导入会先把旧版实际使用的模型显式写进条目
    // （见 legacy_model_fallback_is_materialized_on_upgrade），不会走到这里的兜底。
    let cfg = Config::from_toml(
        "[llm]\nprovider = \"deepseek\"\n\n[[llm.providers]]\nname = \"deepseek\"\n\
         base_url = \"https://api.deepseek.com/v1\"\napi_key = \"sk\"\n",
    )
    .unwrap();
    assert_eq!(
        cfg.build_provider_config().unwrap().default_model,
        DEFAULT_DEEPSEEK_ENTRY.model
    );
    // 其他 provider 缺 model：不猜模型，报错要求显式填写（猜错会把请求发给不存在
    // 的模型，多模态 / 能力族判定也会跟着错）。
    let cfg = Config::from_toml(
        "[llm]\nprovider = \"mine\"\n\n[[llm.providers]]\nname = \"mine\"\n\
         base_url = \"https://example.com/v1\"\napi_key = \"sk\"\n",
    )
    .unwrap();
    let err = cfg.build_provider_config().unwrap_err();
    assert!(err.to_string().contains("缺少 model"), "{err:#}");
    // 文件缺失时注入的默认条目与迁移写入文件的条目同参（同一种「未配置」状态不
    // 因文件是否存在而得到不同的默认模型 / 窗口 / 输出上限）。
    let dir = tempfile::tempdir().unwrap();
    let injected = Config::load_from_dir_for_startup(dir.path())
        .unwrap()
        .llm
        .providers
        .into_iter()
        .find(|p| p.name == "deepseek")
        .unwrap();
    assert_eq!(
        injected.model.as_deref(),
        Some(DEFAULT_DEEPSEEK_ENTRY.model)
    );
    assert_eq!(
        injected.context_length,
        DEFAULT_DEEPSEEK_ENTRY.context_length
    );
    assert_eq!(injected.max_tokens, Some(DEFAULT_DEEPSEEK_ENTRY.max_tokens));
    assert_eq!(
        injected.thinking.as_deref(),
        Some(DEFAULT_DEEPSEEK_ENTRY.thinking)
    );
    assert_eq!(
        injected.reasoning_effort.as_deref(),
        Some(DEFAULT_DEEPSEEK_ENTRY.reasoning_effort)
    );
}

#[test]
fn legacy_review_provider_without_model_falls_back_to_global_model() {
    // 旧布局：[llm] model 兜底未写 model 的 review/备用条目（旧版语义）。收窄为
    // 「只覆盖选中 provider」后仍须保留「条目缺 model 时回退全局 model」的兼容，
    // 否则旧配置在启动装配 review provider 时直接报「缺少 model」（dsh r2 P0）。
    let text = "[llm]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\n\
                review_provider = \"review\"\n\n\
                [[llm.providers]]\nname = \"deepseek\"\n\
                base_url = \"https://api.deepseek.com/v1\"\n\
                model = \"deepseek-v4-pro\"\napi_key = \"sk-main\"\n\n\
                [[llm.providers]]\nname = \"review\"\n\
                base_url = \"https://api.deepseek.com/v1\"\napi_key = \"sk-review\"\n";
    let cfg = Config::from_toml(text).unwrap();
    // 选中 provider：全局覆盖优先（既有语义）。
    assert_eq!(
        cfg.build_provider_config().unwrap().default_model,
        "deepseek-flash"
    );
    // 非选中且缺 model：回退全局 model；构造与思考校验都不再报错。
    assert_eq!(
        cfg.build_provider_config_for("review")
            .unwrap()
            .default_model,
        "deepseek-flash"
    );
    cfg.validate_provider_thinking("review").unwrap();

    // 非选中条目自己写了 model：用自己的，不被全局 model 覆盖。
    let with_own_model = text.replace(
        "api_key = \"sk-review\"",
        "model = \"deepseek-v4-pro\"\napi_key = \"sk-review\"",
    );
    let cfg = Config::from_toml(&with_own_model).unwrap();
    assert_eq!(
        cfg.build_provider_config_for("review")
            .unwrap()
            .default_model,
        "deepseek-v4-pro"
    );

    // 无全局 model 时，非选中条目缺 model 仍报错（不猜测模型）。
    let no_global = text.replace("model = \"deepseek-flash\"\n", "");
    let err = Config::from_toml(&no_global)
        .unwrap()
        .build_provider_config_for("review")
        .unwrap_err();
    assert!(err.to_string().contains("缺少 model"), "{err:#}");
}

#[test]
fn load_from_dir_readonly_preserves_file_and_skips_migration() {
    // 只读运行时入口：读到什么返回什么——不做启动迁移（不补 DeepSeek 条目 /
    // 不修顶满窗口的输出上限）、不改文件字节；空白 / 缺失按无配置返回默认。
    let dir = tempfile::tempdir().unwrap();
    let text = legacy_wizard_custom_config();
    std::fs::write(dir.path().join("rclaw.toml"), &text).unwrap();
    let cfg = Config::load_from_dir_readonly(dir.path()).unwrap();
    let custom = cfg
        .llm
        .providers
        .iter()
        .find(|p| p.name == "custom")
        .unwrap();
    assert_eq!(custom.max_tokens, None, "readonly 不做窗口修复");
    assert!(
        cfg.llm.providers.iter().all(|p| p.name != "deepseek"),
        "readonly 不注入迁移条目"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        text,
        "文件字节不变"
    );
    // 幂等。
    Config::load_from_dir_readonly(dir.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        text
    );
    // 空白 / 缺失 → 默认配置，均不写盘。
    std::fs::write(dir.path().join("rclaw.toml"), "").unwrap();
    Config::load_from_dir_readonly(dir.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        ""
    );
    let dir2 = tempfile::tempdir().unwrap();
    Config::load_from_dir_readonly(dir2.path()).unwrap();
    assert!(!dir2.path().join("rclaw.toml").exists(), "缺失不创建文件");
}

#[test]
fn load_from_dir_does_not_touch_file_when_web_search_order_is_invalid() {
    // web_search 装配期语义校验提前到写盘前：order 含未知搜索方式时启动报错、
    // 文件保持原样（否则迁移先写盘、装配期才报错，文件被无谓改写）。
    let dir = tempfile::tempdir().unwrap();
    let text = "[web_search]\nenabled = true\norder = [\"unknown-backend\", \"tavily\"]\n\n\
               [web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n";
    std::fs::write(dir.path().join("rclaw.toml"), text).unwrap();
    let err = Config::load_from_dir_for_startup(dir.path()).unwrap_err();
    assert!(err.to_string().contains("web_search"), "{err}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        text,
        "web_search 校验失败时文件必须保持原样"
    );
    // 运行中的普通读取入口（同步热重载等）不做装配期校验：坏配置也要能读到再修
    // （它仍会做迁移写——那是普通入口的既有语义，与启动校验无关）。
    Config::load_from_dir(dir.path()).unwrap();
}

#[test]
fn load_from_dir_persists_path_normalization() {
    // 仅归一化改动（非法 `\U` 等转义修复、其余步骤无改动）也要写回：文件保持
    // 原样的话，配置面板 / 结构化保存按原始文本严格解析仍会失败。
    // 配置里已含完整 DeepSeek 条目、无 web_search 段：其余迁移步骤都不会触发，
    // 唯一变化来源就是 path-normalization（否则本用例无法证明该键存在）。
    let dir = tempfile::tempdir().unwrap();
    let text = "[agent]\nbase_dir = \"C:\\Users\\demo\\agent\"\n\n[llm]\nprovider = \"deepseek\"\n\n\
                [[llm.providers]]\nname = \"deepseek\"\nbase_url = \"https://api.deepseek.com/v1\"\n\
                model = \"deepseek-flash\"\napi_key = \"sk\"\ncontext_length = 1048576\nmax_tokens = 128000\n";
    let (prepared, keys) = prepare_config_startup_writes(text);
    // 配置里已含完整 DeepSeek 条目：默认 provider 种子补 qwen/kimi/hunyuan 三键 +
    // 路径归一化一键（seed 键在前、归一化在后）。
    assert_eq!(
        keys,
        vec![
            "llm.providers.qwen",
            "llm.providers.kimi",
            "llm.providers.hunyuan",
            "path-normalization",
        ],
        "种子三键 + 路径归一化"
    );
    assert!(
        prepared.contains("base_dir = \"C:\\\\Users\\\\demo\\\\agent\""),
        "路径应转义为合法 TOML 基本字符串: {prepared}"
    );
    std::fs::write(dir.path().join("rclaw.toml"), text).unwrap();
    let cfg = Config::load_from_dir_for_startup(dir.path()).unwrap();
    assert_eq!(cfg.agent.base_dir, "C:\\Users\\demo\\agent");
    let on_disk = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
    assert_ne!(
        on_disk, text,
        "归一化改动应写回（非法转义会让面板解析失败）"
    );
    assert!(
        on_disk.contains("base_dir = \"C:\\\\Users\\\\demo\\\\agent\""),
        "路径应转义为合法 TOML 基本字符串: {on_disk}"
    );
    // 写回后再启动零改写。
    Config::load_from_dir_for_startup(dir.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
        on_disk
    );
}

#[test]
fn load_from_dir_applies_default_deepseek_migration() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("rclaw.toml"), migration_fixture()).unwrap();
    let cfg = Config::load_from_dir(dir.path()).unwrap();
    // 运行态拿到 deepseek 条目；文件也真实写回了（下次启动不再重复迁移）。
    assert!(cfg.llm.providers.iter().any(|p| p.name == "deepseek"));
    let on_disk = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
    assert!(on_disk.contains("name = \"deepseek\""));
    assert!(on_disk.contains("[web_search.deepseek]"));
    assert!(
        ensure_default_deepseek_config(&on_disk).is_none(),
        "写回后的文件不应再需要迁移"
    );
}

#[test]
fn default_deepseek_migration_output_passes_runtime_validation() {
    // 完整五源配置（example 同款）：迁移结果必须过启动期 WebSearchControl 校验
    // （显式 order 必须覆盖所有已配置子表、不得重复、不得含未配置项）。
    let text = "[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\n\
                base_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \
                \"glm-5.3-flash\"\napi_key = \"zk\"\n\n[web_search]\nenabled = true\n\
                order = [\"doubao-custom\", \"tavily\", \"zhipu\", \"doubao-global\"]\n\n\
                [web_search.doubao_custom]\nenabled = true\napi_key = \"dk\"\n\n\
                [web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n\
                [web_search.zhipu]\nenabled = true\napi_key = \"zk\"\n\n\
                [web_search.doubao_global]\nenabled = true\napi_key = \"dg\"\n";
    let (next, keys) = ensure_default_deepseek_config(text).unwrap();
    assert_eq!(keys, vec!["llm.providers.deepseek", "web_search.deepseek"]);
    let cfg = parse_config_text(&next).unwrap();
    let runtime = cfg
        .web_search_runtime_config()
        .unwrap()
        .expect("web_search 已启用");
    assert_eq!(
        runtime.order,
        vec![
            rclaw_tools::BackendId::DoubaoCustom,
            rclaw_tools::BackendId::Tavily,
            rclaw_tools::BackendId::DeepSeek,
            rclaw_tools::BackendId::Zhipu,
            rclaw_tools::BackendId::DoubaoGlobal,
        ]
    );
    // 大小写/拼写变体（"DeepSeek" 也是合法的 deepseek）：provider 条目照常补、
    // 子表补齐，但不产生重复 order 项，迁移结果同样过运行时校验。
    let variant = text.replace(
        "order = [\"doubao-custom\", \"tavily\", \"zhipu\", \"doubao-global\"]",
        "order = [\"DeepSeek\", \"doubao-custom\", \"tavily\", \"zhipu\", \"doubao-global\"]",
    );
    let (next, keys) = ensure_default_deepseek_config(&variant).unwrap();
    assert_eq!(
        keys,
        vec!["llm.providers.deepseek", "web_search.deepseek"],
        "order 已含变体时不再插 order 项，provider/子表照常补"
    );
    let cfg = parse_config_text(&next).unwrap();
    let runtime = cfg.web_search_runtime_config().unwrap().unwrap();
    assert_eq!(
        runtime.order,
        vec![
            rclaw_tools::BackendId::DeepSeek,
            rclaw_tools::BackendId::DoubaoCustom,
            rclaw_tools::BackendId::Tavily,
            rclaw_tools::BackendId::Zhipu,
            rclaw_tools::BackendId::DoubaoGlobal,
        ]
    );
}

#[test]
fn default_deepseek_migration_supports_inline_web_search() {
    // 内联表形态（顶层 `web_search = { … }`）同样要补：order 插入 + 内联子表。
    // 顶层键必须写在任何 [header] 之前。
    let text = "web_search = { enabled = true, order = [\"tavily\", \"zhipu\"], zhipu = \
                { enabled = true, api_key = \"zk\" }, tavily = { enabled = false, \
                api_keys = [\"tvly-1\"] } }\n\n[llm]\nprovider = \"zhipu\"\n\n\
                [[llm.providers]]\nname = \"zhipu\"\nbase_url = \
                \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \
                \"glm-5.3-flash\"\napi_key = \"zk\"\n";
    let (next, keys) = ensure_default_deepseek_config(text).unwrap();
    assert_eq!(keys, vec!["llm.providers.deepseek", "web_search.deepseek"]);
    let cfg = parse_config_text(&next).unwrap();
    assert_eq!(cfg.web_search.order, vec!["tavily", "deepseek", "zhipu"]);
    let deepseek = cfg.web_search.deepseek.expect("内联子表应补上");
    assert!(!deepseek.enabled);
    // 幂等。
    assert!(ensure_default_deepseek_config(&next).is_none());
}

#[test]
fn soul_enabled_defaults_off_and_respects_explicit_settings() {
    assert!(!Config::default().agent.soul_enabled);
    for text in ["", "[agent]\nbase_dir = \"agent\"\n"] {
        assert!(!toml::from_str::<Config>(text).unwrap().agent.soul_enabled);
    }
    for enabled in [true, false] {
        let text = format!("[agent]\nsoul_enabled = {enabled}\n");
        let cfg: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg.agent.soul_enabled, enabled);
    }
    let example = parse_config_text(include_str!("../../../../rclaw.toml.example")).unwrap();
    assert!(!example.agent.soul_enabled);
}

// ── [sync] 多端同步 ───────────────────────────────────────────────────

#[test]
fn sync_section_defaults_when_absent() {
    // 无 [sync] 段：同步关闭，其余取默认值（与 docs/multi-device-sync.md §12.3 一致）。
    let cfg = parse_config_text("").unwrap();
    assert!(!cfg.sync.enabled);
    assert_eq!(cfg.sync.transport, "webdav");
    assert_eq!(cfg.sync.scopes, ["sessions", "memory", "persona"]);
    assert_eq!(cfg.sync.channels, ["desktop"]);
    assert_eq!(cfg.sync.poll_interval_sec, 60);
    assert_eq!(cfg.sync.background_interval_sec, 900);
    assert_eq!(cfg.sync.presend_pull_wait_ms, 1500);
    assert_eq!(cfg.sync.attachment_max_mb, 50);
    assert_eq!(cfg.sync.trash_days, 30);
    assert_eq!(cfg.sync, rclaw_sync::SyncConfig::default());
    // 示例文件里的 [sync] 段是关着的，没注释掉的键与默认值一致。
    let example = parse_config_text(include_str!("../../../../rclaw.toml.example")).unwrap();
    assert_eq!(example.sync, rclaw_sync::SyncConfig::default());
}

#[test]
fn sync_section_overrides_from_toml() {
    let toml = r#"
[sync]
enabled = true
device_name = "我的电脑"
transport = "s3"
scopes = ["memory", "persona", "skills"]
channels = ["desktop", "weixin"]
poll_interval_sec = 30
background_interval_sec = 600
presend_pull_wait_ms = 0
attachment_max_mb = 20
trash_days = 0

[sync.webdav]
url = "https://dav.example.com/rclaw-sync/"
username = "me@example.com"
allow_http = false
pinned_cert_sha256 = "AB:CD"

[sync.file]
dir = "/srv/sync"

[sync.s3]
endpoint = "https://oss-cn-hangzhou.aliyuncs.com"
region = "cn-hangzhou"
bucket = "my-bucket"
prefix = "rclaw"
access_key_id = "AKID"
path_style = true
allow_http = false
"#;
    let cfg = Config::from_toml(toml).unwrap();
    assert!(cfg.sync.enabled);
    assert_eq!(cfg.sync.device_name, "我的电脑");
    assert_eq!(cfg.sync.transport, "s3");
    assert_eq!(cfg.sync.scopes, ["memory", "persona", "skills"]);
    assert_eq!(cfg.sync.channels, ["desktop", "weixin"]);
    assert_eq!(cfg.sync.poll_interval_sec, 30);
    assert_eq!(cfg.sync.background_interval_sec, 600);
    assert_eq!(cfg.sync.presend_pull_wait_ms, 0);
    assert_eq!(cfg.sync.attachment_max_mb, 20);
    assert_eq!(cfg.sync.trash_days, 0);
    assert_eq!(cfg.sync.webdav.url, "https://dav.example.com/rclaw-sync/");
    assert_eq!(cfg.sync.webdav.username, "me@example.com");
    assert_eq!(cfg.sync.webdav.pinned_cert_sha256, "AB:CD");
    assert_eq!(cfg.sync.file.dir, "/srv/sync");
    assert_eq!(cfg.sync.s3.bucket, "my-bucket");
    assert!(cfg.sync.s3.path_style);
}

#[test]
fn sync_section_rejects_unknown_fields_and_bad_values() {
    // deny_unknown_fields：拼错的键、不该写在这里的密码都在启动期暴露。
    for toml in [
        "[sync]\nenabeld = true\n",
        "[sync]\nattachments_wifi_only = true\n",
        "[sync.webdav]\npassword = \"hunter2\"\n",
        "[sync.s3]\nsecret_key = \"x\"\n",
    ] {
        assert!(parse_config_text(toml).is_err(), "应拒绝: {toml}");
    }
    // 取值校验（存储类型、同步范围、通道名、轮询间隔）在加载收尾与面板保存前都做。
    for toml in [
        "[sync]\ntransport = \"ftp\"\n",
        "[sync]\nscopes = [\"everything\"]\n",
        "[sync]\nchannels = [\"Desktop\"]\n",
        "[sync]\npoll_interval_sec = 1\n",
        "[sync]\nbackground_interval_sec = 5\n",
    ] {
        assert!(Config::from_toml(toml).is_err(), "加载应拒绝: {toml}");
        assert!(Config::parse_str(toml).is_err(), "面板保存前应拒绝: {toml}");
    }
    // 配置的 Debug 输出里没有任何凭据可言：密码与密钥根本不在这个结构里。
    let cfg =
        Config::from_toml("[sync.webdav]\nurl = \"https://dav.example.com/\"\nusername = \"me\"\n")
            .unwrap();
    let shown = format!("{:?}", cfg.sync);
    assert!(
        !shown.contains("password") && !shown.contains("secret"),
        "{shown}"
    );
}

// ---------------------------------------------------------------------------
// DeepSeek / GLM：推理参数、媒体方言、per-provider max_tokens、搜索子表
// ---------------------------------------------------------------------------

fn build_provider(text: &str, name: &str) -> Result<rclaw_llm::ProviderConfig, String> {
    let cfg = Config::parse_str(text).map_err(|error| format!("{error:#}"))?;
    cfg.build_provider_config_for(name)
        .map_err(|error| format!("{error:#}"))
}

#[test]
fn toml_diagnostics_redact_quoted_field_values() {
    let redacted = crate::config::redact_toml_diagnostic(
        "invalid type: string \"sk-secret\", expected a sequence",
    );
    assert!(!redacted.contains("sk-secret"), "{redacted}");
    assert!(redacted.contains("\"…\""), "{redacted}");
    // 漏写引号的数字凭据：Serde 用反引号包住原值。
    let numeric = crate::config::redact_toml_diagnostic(
        "invalid type: integer `123456789`, expected a string",
    );
    assert!(!numeric.contains("123456789"), "{numeric}");
    assert!(numeric.contains("`…`"), "{numeric}");
    // 字段名/类型名仍可读。
    let named = crate::config::redact_toml_diagnostic("missing field `api_key`");
    assert!(named.contains("api_key"), "{named}");
}

#[test]
fn omitted_main_provider_uses_default_and_must_exist() {
    // 缺省 [llm].provider = "deepseek"；只有 zhipu 条目时启动会找不到目标。
    let text = r#"[llm]
[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.4"
api_key = "sk-test"
"#;
    let error = match Config::parse_str(text) {
        Ok(_) => panic!("缺省主 provider 不存在时必须拒绝"),
        Err(error) => error,
    };
    let message = format!("{error:#}");
    assert!(message.contains("deepseek"), "{message}");

    // 显式空白与缺省同义。
    let blank = text.replace(
        "[llm]",
        "[llm]
provider = \"  \"",
    );
    assert!(Config::parse_str(&blank).is_err());

    // 补上 deepseek 条目后通过，且有效名归一为 deepseek。
    let ok = format!(
        "{text}
[[llm.providers]]
name = \"deepseek\"
base_url = \"https://api.deepseek.com/v1\"
model = \"deepseek-flash\"
api_key = \"sk-test\"
"
    );
    let cfg = Config::parse_str(&ok).unwrap();
    assert_eq!(cfg.effective_provider_name(), "deepseek");

    // 空 provider 列表 + 显式非默认主引用：启动只会注入 deepseek，必须拒绝。
    let empty_other = "[llm]
provider = \"zhipu\"
";
    assert!(Config::parse_str(empty_other).is_err());
    // 只有默认引用/无引用时合法（供「仅含同步设置」的配置使用）。
    assert!(Config::parse_str(
        "[llm]
provider = \"deepseek\"
"
    )
    .is_ok());
    assert!(Config::parse_str(
        "[sync]
enabled = false
"
    )
    .is_ok());
}

#[test]
fn profile_override_wins_before_final_validation() {
    // 旧条目本身合法（glm-5.3 + none），但切换目标是 glm-5.3-flash：覆盖必须在
    // 校验之前发生，否则旧档位会按新模型的支持范围误拒/误判。
    let cfg = Config::parse_str(
        r#"[llm]
provider = "zhipu"

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.3"
api_key = "sk-test"
reasoning_effort = "none"
"#,
    )
    .unwrap();
    let built = cfg
        .build_provider_config_for_profile(
            "zhipu",
            &crate::config::ProviderProfileParams {
                model: "glm-5.3-flash",
                media_wire: "openai",
                thinking: "enabled",
                reasoning_effort: "max",
                reasoning_field: "reasoning_content",
                max_tokens_key: "max_tokens",
                max_tokens: 128_000,
            },
        )
        .unwrap();
    assert_eq!(built.default_model, "glm-5.3-flash");
    assert_eq!(built.reasoning.thinking, Some(true));
    assert_eq!(built.reasoning.effort.as_deref(), Some("max"));
    assert_eq!(built.media_wire, rclaw_llm::MediaWire::OpenAiCompat);
}

#[test]
fn deepseek_provider_parses_reasoning_and_media_fields() {
    let cfg = build_provider(
        r#"[llm]
provider = "deepseek"

[[llm.providers]]
name = "deepseek"
base_url = "https://api.deepseek.com/v1"
model = "deepseek-flash"
api_key = "sk-test"
context_length = 1048576
max_tokens = 128000
thinking = "disabled"
media_wire = "deepseek"
"#,
        "deepseek",
    )
    .unwrap();
    assert_eq!(cfg.max_tokens, 128_000);
    assert_eq!(cfg.flavor, rclaw_llm::ProviderFlavor::DeepSeek);
    assert_eq!(cfg.media_wire, rclaw_llm::MediaWire::DeepSeek);
    assert_eq!(cfg.reasoning.thinking, Some(false));
    assert!(cfg.reasoning.effort.is_none());
}

#[test]
fn provider_rejects_unsupported_reasoning_values() {
    // DeepSeek 只认 none/low/high/max；minimal 不是官方值。
    let error = build_provider(
        r#"[llm]
provider = "deepseek"

[[llm.providers]]
name = "deepseek"
base_url = "https://api.deepseek.com/v1"
model = "deepseek-flash"
api_key = "sk-test"
reasoning_effort = "minimal"
"#,
        "deepseek",
    )
    .unwrap_err();
    assert!(error.contains("reasoning_effort"), "{error}");

    // glm-5.3-flash 强制思考，禁止 disabled。
    let error = build_provider(
        r#"[llm]
provider = "zhipu"

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
model = "glm-5.3-flash"
api_key = "sk-test"
thinking = "disabled"
"#,
        "zhipu",
    )
    .unwrap_err();
    assert!(error.contains("强制开启思考"), "{error}");

    // 关闭思考与 effort 互斥。
    let error = build_provider(
        r#"[llm]
provider = "deepseek"

[[llm.providers]]
name = "deepseek"
base_url = "https://api.deepseek.com/v1"
model = "deepseek-flash"
api_key = "sk-test"
thinking = "disabled"
reasoning_effort = "low"
"#,
        "deepseek",
    )
    .unwrap_err();
    assert!(error.contains("不能同时设置"), "{error}");
}

#[test]
fn provider_rejects_credentials_in_base_url() {
    let error = build_provider(
        r#"[llm]
provider = "custom"

[[llm.providers]]
name = "custom"
base_url = "https://user:pass@example.com/v1"
model = "x"
api_key = "sk-test"
"#,
        "custom",
    )
    .unwrap_err();
    assert!(error.contains("用户名或密码"), "{error}");
}

#[test]
fn web_search_deepseek_section_parses() {
    let cfg = Config::parse_str(
        r#"[web_search]
enabled = true
order = ["deepseek"]

[web_search.deepseek]
api_key = "sk-test"
need_content = true
"#,
    )
    .unwrap();
    let runtime = cfg.web_search_runtime_config().unwrap().unwrap();
    let deepseek = runtime.deepseek.expect("deepseek 子表应被构建");
    assert!(deepseek.need_content);
    assert_eq!(runtime.order, vec![rclaw_tools::BackendId::DeepSeek]);
}

// ── 启动迁移：全部默认付费 provider（DeepSeek/千问/Kimi/混元）─────────────────

#[test]
fn default_providers_migration_seeds_all_four_and_is_idempotent() {
    let text = migration_fixture();
    let (next, keys) = ensure_default_providers_config(&text).unwrap();
    for key in [
        "llm.providers.deepseek",
        "llm.providers.qwen",
        "llm.providers.kimi",
        "llm.providers.hunyuan",
        "web_search.deepseek",
    ] {
        assert!(keys.contains(&key), "缺键 {key}: {keys:?}");
    }
    // 迁移结果必须过**完整启动校验**（能力族/档位值域/搜索 order 覆盖——种子值
    // 写错在这里暴露，而不是等用户启动失败）。
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("rclaw.toml"), &next).unwrap();
    let cfg = Config::load_from_dir_for_startup(dir.path()).unwrap();
    let qwen = cfg
        .llm
        .providers
        .iter()
        .find(|p| p.name == "qwen")
        .expect("迁移后应有 qwen 条目");
    assert_eq!(
        qwen.base_url,
        "https://dashscope.aliyuncs.com/compatible-mode/v1"
    );
    assert_eq!(qwen.model.as_deref(), Some("qwen4-max"));
    assert_eq!(qwen.flavor.as_deref(), Some("qwen"));
    let kimi = cfg
        .llm
        .providers
        .iter()
        .find(|p| p.name == "kimi")
        .expect("迁移后应有 kimi 条目");
    assert_eq!(kimi.model.as_deref(), Some("kimi-k3.1-pro"));
    assert_eq!(kimi.max_tokens_key.as_str(), "max_completion_tokens");
    let hunyuan = cfg
        .llm
        .providers
        .iter()
        .find(|p| p.name == "hunyuan")
        .expect("迁移后应有 hunyuan 条目");
    assert_eq!(hunyuan.base_url, "https://tokenhub.tencentmaas.com/v1");
    assert_eq!(hunyuan.model.as_deref(), Some("hy4"));
    // 开关型 hy3 不写档位；qwen4 / kimi / hy4 有档位（在 deepseek/qwen/kimi/hunyuan
    // 四条默认条目里 hy3 不存在——默认条目是 hy4，档位 high）。
    // 幂等：对迁移结果再跑一次不再有改动。
    assert!(ensure_default_providers_config(&next).is_none());
}

#[test]
fn default_providers_migration_keeps_existing_entries_and_switchable_models() {
    // 用户已有同名条目（自定义端点）：迁移不覆盖。fixture 自带 zhipu 条目，
    // llm.provider 引用自洽。
    let text = "[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\n\
                base_url = \"https://open.bigmodel.cn/api/coding/paas/v4\"\nmodel = \"glm-5.3\"\n\
                api_key = \"sk-z\"\n\n[[llm.providers]]\nname = \"qwen\"\n\
                base_url = \"https://qwen.example.com/v1\"\nmodel = \"my-qwen\"\n\
                api_key = \"sk-user\"\n";
    let (next, keys) = ensure_default_providers_config(text).unwrap();
    assert!(keys.contains(&"llm.providers.kimi"), "{keys:?}");
    assert!(
        !keys.contains(&"llm.providers.qwen"),
        "已有 qwen 条目不补: {keys:?}"
    );
    assert!(
        next.contains("https://qwen.example.com/v1") && next.contains("my-qwen"),
        "用户自定义条目必须原样保留:\n{next}"
    );
    parse_config_text(&next).unwrap();
}

#[test]
fn check_thinking_effort_covers_new_provider_rules_in_cli_layer() {
    // Kimi K3 思考常开：条目直接写 thinking=disabled 被拒。
    let kimi = "[llm]\nprovider = \"kimi\"\n\n[[llm.providers]]\nname = \"kimi\"\n\
                base_url = \"https://api.moonshot.cn/v1\"\nmodel = \"kimi-k3.1-pro\"\n\
                api_key = \"sk\"\nthinking = \"disabled\"\n";
    for effort in ["medium", "xhigh"] {
        let flash = kimi.replace("kimi-k3.1-pro", "kimi-k3.2-flash").replace(
            "thinking = \"disabled\"",
            &format!("reasoning_effort = \"{effort}\""),
        );
        let provider = Config::from_toml(&flash)
            .unwrap()
            .build_provider_config()
            .unwrap();
        assert_eq!(provider.reasoning.effort.as_deref(), Some(effort));
    }
    let cfg = Config::from_toml(kimi).unwrap();
    let err = cfg.build_provider_config().unwrap_err().to_string();
    assert!(err.contains("思考常开"), "{err}");
    // profile 整组覆盖路径（thinking=disabled）同样拒绝（不再只在 entry_thinking_values）。
    let err = cfg
        .build_provider_config_for_profile(
            "kimi",
            &crate::config::ProviderProfileParams {
                model: "kimi-k3.1-pro",
                media_wire: "openai",
                thinking: "disabled",
                reasoning_effort: "",
                reasoning_field: "reasoning_content",
                max_tokens_key: "max_completion_tokens",
                max_tokens: 131_072,
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("思考常开"), "{err}");

    // 旧千问模型不认 enable_thinking：显式 thinking 被拒。
    let qwen = "[llm]\nprovider = \"qwen\"\n\n[[llm.providers]]\nname = \"qwen\"\n\
                base_url = \"https://dashscope.aliyuncs.com/compatible-mode/v1\"\n\
                model = \"qwen-vl-max\"\napi_key = \"sk\"\nthinking = \"disabled\"\n";
    let cfg = Config::from_toml(qwen).unwrap();
    let err = cfg.build_provider_config().unwrap_err().to_string();
    assert!(err.contains("enable_thinking"), "{err}");

    // 混元 hy4 档位值域：high 合法，max 越界；hy3 不接受档位。
    let hunyuan = "[llm]\nprovider = \"hunyuan\"\n\n[[llm.providers]]\nname = \"hunyuan\"\n\
                   base_url = \"https://tokenhub.tencentmaas.com/v1\"\nmodel = \"hy4\"\n\
                   api_key = \"sk\"\nthinking = \"enabled\"\nreasoning_effort = \"max\"\n";
    let cfg = Config::from_toml(hunyuan).unwrap();
    let err = cfg.build_provider_config().unwrap_err().to_string();
    assert!(err.contains("超出模型"), "{err}");
    let ok = hunyuan.replace("reasoning_effort = \"max\"", "reasoning_effort = \"high\"");
    let cfg = Config::from_toml(&ok).unwrap();
    assert_eq!(
        cfg.build_provider_config()
            .unwrap()
            .reasoning
            .effort
            .as_deref(),
        Some("high")
    );
    let hy4_flash = ok.replace("model = \"hy4\"", "model = \"hy4-flash\"");
    let cfg = Config::from_toml(&hy4_flash).unwrap();
    assert_eq!(
        cfg.build_provider_config()
            .unwrap()
            .reasoning
            .effort
            .as_deref(),
        Some("high")
    );
    let hy3 = ok.replace("model = \"hy4\"", "model = \"hy3\"");
    let cfg = Config::from_toml(&hy3).unwrap();
    let err = cfg.build_provider_config().unwrap_err().to_string();
    assert!(err.contains("超出模型"), "{err}");
}
