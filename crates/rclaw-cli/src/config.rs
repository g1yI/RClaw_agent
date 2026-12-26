//! 配置加载：`rclaw.toml`。
//!
//! 优先级：`rclaw.toml` > 编译期默认。
//! DeepSeek、智谱等 OpenAI 兼容 provider 只需在 `[[llm.providers]]`
//! 加一段配置即可接入，无需改协议代码。

use anyhow::{Context, Result};
use secrecy::Secret;
use serde::Deserialize;

use rclaw_channels::{NapCatConfig, WeixinConfig, WxbotConfig};
use rclaw_llm::{
    is_hunyuan_effort_model, is_kimi_k2_model, is_kimi_k3_model, is_qwen_effort_model,
    qwen_supports_enable_thinking, AuthScheme, Dialect, MaxTokensKey, MediaWire, ProtocolKind,
    ProviderConfig, ProviderFlavor, ReasoningConfig, ReasoningField,
};
pub use rclaw_runtime::options::WorkflowActivation;

// ---------------------------------------------------------------------------
// 文件配置结构
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Default)]
// P3：拒绝未知字段——rclaw.toml 里出现任何未声明的顶层键（如把 [weixin] 误写成 [weixn]）
// 将直接解析失败，而非被静默忽略。各子节（AgentSection / LlmSection / ProviderEntry /
// CronSection / HeartbeatSection / WeixinSection）同样启用 deny_unknown_fields，保证
// 「拼错字段 → 配置项失效且无提示」这类隐患在启动期就暴露。
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub agent: AgentSection,
    #[serde(default)]
    pub llm: LlmSection,
    #[serde(default)]
    pub weixin: WeixinSection,
    #[serde(default)]
    pub napcat: NapCatSection,
    #[serde(default)]
    pub wxbot: WxbotSection,
    #[serde(default)]
    pub cron: CronSection,
    #[serde(default)]
    pub heartbeat: HeartbeatSection,
    /// 运行期日志控制：控制台/文件各自等级 + 输出独立开关。详见 [`LogSection`]。
    /// 缺省（无 `[log]` 段）= 写文件 info、不输出到控制台（适合常驻 / 守护进程）。
    #[serde(default)]
    pub log: LogSection,
    /// MCP（Model Context Protocol）服务器配置：标量默认值 + `[mcp.servers.<name>]` 表。
    /// 缺省（无 `[mcp]` 段）时不接入任何 MCP 服务器。详见 `rclaw-tools::mcp::config`。
    #[serde(default)]
    pub mcp: rclaw_tools::mcp::config::McpConfig,
    /// 可扩展的 web_search provider pool。缺省关闭。
    #[serde(default)]
    pub web_search: WebSearchSection,
    /// `[skills]` 段：技能入口执行参数。缺省（无该段）时全部取默认值，
    /// 行为与历史版本一致。
    #[serde(default)]
    pub skills: SkillsSection,
    /// `[sync]` 段：多端同步（`docs/multi-device-sync.md`）。缺省关闭。存储的密码、同步
    /// 空间的密钥不在这里，存于 `<rclaw.toml 所在目录>/sync/secrets.json`。
    #[serde(default)]
    pub sync: rclaw_sync::SyncConfig,
    /// `[web_models]` 段：免费网页模型总开关（设计稿 §12 回滚开关）。
    /// 缺省 enabled=true；写 false 后模型选择器不展示免费分组，已保存的 web 会话
    /// 选择加载时明确报错（不静默回落付费）。
    #[serde(default)]
    pub web_models: WebModelsSection,
}

/// `[web_models]`：免费网页模型开关。
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebModelsSection {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for WebModelsSection {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSection {
    #[serde(default = "default_base_dir")]
    pub base_dir: String,
    /// 是否把 `config/SOUL.md` 注入 system prompt（默认开启）。关闭后人格文件仍会
    /// 被播种/保留，只是不再进提示词；改动需重启生效。
    #[serde(default = "default_true")]
    pub soul_enabled: bool,
    /// 可同时执行的顶层 turn 数量；同一普通会话仍保持串行。缺省 8，0 在运行时按 1 处理。
    #[serde(default = "default_max_concurrent_turns")]
    pub max_concurrent_turns: usize,
    #[serde(default = "default_true")]
    pub session_compression: bool,
    #[serde(default = "default_compression_protect_first")]
    pub compression_protect_first: usize,
    #[serde(default = "default_compression_keep_recent")]
    pub compression_keep_recent: usize,
    #[serde(default = "default_compression_threshold_tokens")]
    pub compression_threshold_tokens: usize,
    #[serde(default = "default_compression_tail_token_budget")]
    pub compression_tail_token_budget: usize,
    #[serde(default = "default_compression_tail_min_floor")]
    pub compression_tail_min_floor: usize,
    #[serde(default = "default_compression_summary_max_tokens")]
    pub compression_summary_max_tokens: u32,
    #[serde(default = "default_false")]
    pub auto_memory: bool,
    #[serde(default = "default_false")]
    pub auto_evolve: bool,
    /// 用带工具的 fork agent 做后台 review。
    ///
    /// 三态语义：缺省 `None` = 由 [`AgentSection::auto_evolve`] 派生——
    /// `auto_evolve=true` 时**默认强制走 tooled review**（`skills_list`/`read`/`skill_manage`
    /// fork，把自进化建议落地为真实技能改动，而非只写进 MEMORY.md）；`auto_evolve=false`
    /// 时沿用单次无工具 JSON 提取。显式写 `true`/`false` 则覆盖该派生——旧的无工具 JSON
    /// 路径仅作为**显式 legacy 模式**保留（`auto_review_tooled = false`）。
    #[serde(default)]
    pub auto_review_tooled: Option<bool>,
    /// 带工具 review 的最大工具迭代数。缺省 32。
    #[serde(default = "default_auto_review_max_iters")]
    pub auto_review_max_iters: usize,
    /// 带工具 review 的聚合输入 token 预算（跨迭代累计）。缺省 600_000；0 = 不限。
    #[serde(default = "default_auto_review_max_input_tokens")]
    pub auto_review_max_input_tokens: u64,
    /// 自动记忆 review 的 nudge 间隔：按成功用户 turn 计数。缺省 10。
    #[serde(default = "default_memory_review_nudge_interval")]
    pub memory_review_nudge_interval: u32,
    /// 自动自进化 review 的 nudge 间隔：按 ReAct/API 迭代计数。缺省 10。
    #[serde(default = "default_skill_review_nudge_interval")]
    pub skill_review_nudge_interval: u32,
    /// Deterministic Skill Curator (usage-based active/stale/archive lifecycle).
    #[serde(default = "default_true")]
    pub skill_curator: bool,
    #[serde(default = "default_skill_curator_interval_hours")]
    pub skill_curator_interval_hours: u64,
    #[serde(default = "default_skill_stale_after_days")]
    pub skill_stale_after_days: u64,
    #[serde(default = "default_skill_archive_after_days")]
    pub skill_archive_after_days: u64,
    /// candidate_patch 编码子代理完成后跑一次只读交叉验证（read/list/grep mini 循环
    /// 核实结构化交接，结论附在 handoff 后）。默认 false——每个编码子代理最多多出
    /// 4 次小推理，追求交付质量时开启。
    #[serde(default = "default_false")]
    pub verify_candidate_patches: bool,
    /// MEMORY.md 总字符上限（含 legacy / 高层工作方式的 `[自进化]` 条目）。超限写入被拒，
    /// 迫使模型 replace/remove 旧条目。
    /// 缺省 2200（≈800 token）。
    #[serde(default = "default_memory_char_limit")]
    pub memory_char_limit: usize,
    /// USER.md 总字符上限。缺省 1375（≈500 token）。
    #[serde(default = "default_user_char_limit")]
    pub user_char_limit: usize,
    /// `/goal` 目标的完成审计：有活动目标的会话成功收尾后，用一次无工具的小推理核对
    /// 汇报证据，确认达成即自动清除目标。缺省开启；关闭后只剩提醒 + 手动 `/goal clear`。
    #[serde(default = "default_true")]
    pub goal_audit_enabled: bool,
    /// 目标单次执行的总迭代窗口上限（1..=8）。只有通过审计的阶段切换才可续期。
    #[serde(default = "default_goal_max_windows")]
    pub goal_max_windows: usize,
    /// 超长工具结果落盘为 artifact（`agent/artifacts/<会话键>/`），模型只看首尾预览 +
    /// 文件路径。缺省开启；关闭后工具结果按原有截断口径进上下文。
    #[serde(default = "default_true")]
    pub tool_result_artifact_enabled: bool,
    /// 工具结果落盘阈值（字节）：超过即落盘。缺省 32768（32 KiB）。
    #[serde(default = "default_tool_result_artifact_bytes")]
    pub tool_result_artifact_bytes: usize,
    /// 工作流后台执行（默认 true）。false = 同步契约（Create 等调用返回时已终态），
    /// 但仍写 v3 投影表与快照。
    #[serde(default = "default_true")]
    pub workflow_background: bool,
    /// 是否注册 deprecated 的 `WorkflowRun` 旧工具（默认 false；仅工具面回滚用）。
    #[serde(default = "default_false")]
    pub workflow_legacy_tool: bool,
    /// 同时持有执行许可的工作流 run 上限（桌面默认 4、Android 默认 2）。
    #[serde(default = "default_max_active_workflow_runs")]
    pub max_active_workflow_runs: usize,
    /// `world.run` 是否逐命令确认（P5；默认 false = 仅 ToolAccess，与 shell 同权）。
    #[serde(default = "default_false")]
    pub workflow_command_confirm: bool,
    /// ask_user（docs/ask-user-design.md v3）：等待时长（秒）。0 = 禁用向用户提问；
    /// 上限 86400（构造时钳制）。缺省 1800。
    #[serde(default = "default_ask_user_wait_secs")]
    pub ask_user_wait_secs: u64,
    /// ask_user 每会话并发 pending 上限。缺省 2。
    #[serde(default = "default_ask_user_max_per_chat")]
    pub ask_user_max_per_chat: usize,
    /// ask_user 全局并发 pending 上限（装配期与 max_concurrent_turns 联动钳制）。
    /// 缺省 4。
    #[serde(default = "default_ask_user_max_global")]
    pub ask_user_max_global: usize,
    /// 动态工作流的启用方式：`"command"` = 只能由 `/workflow` 命令触发；`"always"`（默认）=
    /// 命令与对话里的明确要求都启用，模型也可按用户意图主动启动。非法取值在解析期拒绝。
    #[serde(default)]
    pub workflow_activation: WorkflowActivation,
}
impl Default for AgentSection {
    fn default() -> Self {
        AgentSection {
            base_dir: default_base_dir(),
            soul_enabled: true,
            max_concurrent_turns: default_max_concurrent_turns(),
            session_compression: true,
            compression_protect_first: default_compression_protect_first(),
            compression_keep_recent: default_compression_keep_recent(),
            compression_threshold_tokens: default_compression_threshold_tokens(),
            compression_tail_token_budget: default_compression_tail_token_budget(),
            compression_tail_min_floor: default_compression_tail_min_floor(),
            compression_summary_max_tokens: default_compression_summary_max_tokens(),
            auto_memory: false,
            auto_evolve: false,
            auto_review_tooled: None,
            auto_review_max_iters: default_auto_review_max_iters(),
            auto_review_max_input_tokens: default_auto_review_max_input_tokens(),
            memory_review_nudge_interval: default_memory_review_nudge_interval(),
            skill_review_nudge_interval: default_skill_review_nudge_interval(),
            skill_curator: true,
            skill_curator_interval_hours: default_skill_curator_interval_hours(),
            skill_stale_after_days: default_skill_stale_after_days(),
            skill_archive_after_days: default_skill_archive_after_days(),
            verify_candidate_patches: false,
            memory_char_limit: default_memory_char_limit(),
            user_char_limit: default_user_char_limit(),
            goal_audit_enabled: true,
            goal_max_windows: default_goal_max_windows(),
            tool_result_artifact_enabled: true,
            tool_result_artifact_bytes: default_tool_result_artifact_bytes(),
            workflow_background: true,
            workflow_legacy_tool: false,
            max_active_workflow_runs: default_max_active_workflow_runs(),
            workflow_command_confirm: false,
            ask_user_wait_secs: default_ask_user_wait_secs(),
            ask_user_max_per_chat: default_ask_user_max_per_chat(),
            ask_user_max_global: default_ask_user_max_global(),
            workflow_activation: WorkflowActivation::default(),
        }
    }
}
fn default_base_dir() -> String {
    "agent".into()
}
fn default_max_concurrent_turns() -> usize {
    8
}
fn default_ask_user_wait_secs() -> u64 {
    1800
}
fn default_ask_user_max_per_chat() -> usize {
    2
}
fn default_ask_user_max_global() -> usize {
    4
}
fn default_goal_max_windows() -> usize {
    3
}
fn default_tool_result_artifact_bytes() -> usize {
    32 * 1024
}
fn default_max_active_workflow_runs() -> usize {
    if cfg!(target_os = "android") {
        2
    } else {
        4
    }
}
fn default_compression_protect_first() -> usize {
    3
}
fn default_compression_keep_recent() -> usize {
    80
}
/// 0 = 未显式配置 → 由 `context_length` 派生（见 [`Config::selected_context_length`] 与
/// `rclaw_runtime::options::derive_compression_token_budgets`），使 token 触发条件默认生效。
fn default_compression_threshold_tokens() -> usize {
    0
}
/// 0 = 未显式配置 → 与 token threshold 一起由 `context_length` 派生。
fn default_compression_tail_token_budget() -> usize {
    0
}
fn default_compression_tail_min_floor() -> usize {
    8
}
/// 压缩摘要输出 token 的【绝对上限】默认值：12_000。
///
/// 实际摘要 max_tokens 由 runtime 的 `rclaw_runtime::summary_max_tokens` 按「被压缩内容 × 20%」
/// 动态计算，夹到 `[2000, 本上限]`（且受上下文相关上限与 provider 上限约束）后再 ×1.3——大上下文
/// 压缩时给摘要更多空间、尽量保真。旧默认 2048 会过早截断大上下文摘要并丢失细节。
/// 被 `AgentSection` 的 serde default 与 manual `Default` impl 共用，改这一处即同时覆盖缺省路径。
fn default_compression_summary_max_tokens() -> u32 {
    12_000
}
fn default_auto_review_max_input_tokens() -> u64 {
    600_000
}

fn default_auto_review_max_iters() -> usize {
    32
}
fn default_memory_review_nudge_interval() -> u32 {
    10
}
fn default_skill_review_nudge_interval() -> u32 {
    10
}
fn default_skill_curator_interval_hours() -> u64 {
    168
}
fn default_skill_stale_after_days() -> u64 {
    14
}
fn default_skill_archive_after_days() -> u64 {
    30
}
fn default_memory_char_limit() -> usize {
    2_200
}
fn default_user_char_limit() -> usize {
    1_375
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmSection {
    /// 选中的 provider 名（对应 [[llm.providers]].name）。
    #[serde(default = "default_provider")]
    pub provider: String,
    /// 可覆盖 provider 的默认模型。
    pub model: Option<String>,
    #[serde(default = "default_true")]
    pub stream: bool,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// 单次 LLM HTTP 请求总超时（秒）。深度推理和大工具上下文可能超过两分钟。
    #[serde(default = "default_llm_request_timeout_secs")]
    pub request_timeout_secs: u64,
    /// 单轮允许的最大工具调用数（默认 256）。
    ///
    /// 这是【解析端安全阀】：模型一轮内并行发起的工具调用超过此数即拒绝整轮，
    /// 避免静默截断工具链（截断会让模型预期 N 个结果却只收到 <N 个，破坏配对）。
    /// 批量任务（如一次导入多个文档）若超过此值，可在 `[llm] max_tool_calls` 调大。
    /// 注意：该值不随请求发给模型，仅本地约束解析。
    #[serde(default = "default_max_tool_calls")]
    pub max_tool_calls: usize,
    #[serde(default)]
    pub providers: Vec<ProviderEntry>,
    /// 评审专用辅助 provider 名（对应 [[llm.providers]].name，缺省用主 provider）。
    ///
    /// 后台自进化评审是高频低难度任务（摘要 / 对比 / 小补丁），可指向更便宜的
    /// 模型以省成本；路由到异构模型时评审历史自动改为 digest 重放（无前缀缓存
    /// 收益，全量重放纯浪费）。填未定义的名字会在启动期报错。
    pub review_provider: Option<String>,
}

impl Default for LlmSection {
    fn default() -> Self {
        LlmSection {
            provider: default_provider(),
            model: None,
            stream: default_true(),
            max_tokens: default_max_tokens(),
            request_timeout_secs: default_llm_request_timeout_secs(),
            max_tool_calls: default_max_tool_calls(),
            providers: Vec::new(),
            review_provider: None,
        }
    }
}
/// 未显式配置 `[llm].provider` 时的有效主 provider。
pub const DEFAULT_PROVIDER_NAME: &str = "deepseek";
fn default_provider() -> String {
    DEFAULT_PROVIDER_NAME.to_string()
}
fn default_true() -> bool {
    true
}
fn default_false() -> bool {
    false
}
fn default_max_tokens() -> u32 {
    4096
}
fn default_llm_request_timeout_secs() -> u64 {
    300
}
/// 单轮最大工具调用数默认值。
///
/// 批量多 Agent 任务可能在同一响应中发起数十个调用；默认与 Agent 迭代上限统一为
/// 256，避免解析端先于执行器拒绝合法工具链。该值仍只是本地解析安全阀，可在
/// rclaw.toml 的 `[llm] max_tool_calls` 显式覆盖。
fn default_max_tool_calls() -> usize {
    256
}

#[derive(Deserialize, Clone)]
// P3：拒绝未知字段——例如把 supports_tool_choice 误写成 supports_tool_choices 会被
// 静默忽略并回退默认 true，导致「关闭 tool_choice」的配置失效（这正是上一轮修复的能力）。
// 启用后拼错字段会在启动期直接报错。
#[serde(deny_unknown_fields)]
pub struct ProviderEntry {
    pub name: String,
    pub base_url: String,
    pub model: Option<String>,
    /// 该 provider 的 API key。直接从配置文件读取（不再从环境变量获取）。
    #[serde(default)]
    pub api_key: Option<String>,
    /// "bearer" 或 "apikey:<header>"。
    #[serde(default = "default_auth")]
    pub auth: String,
    #[serde(default = "default_reasoning")]
    pub reasoning_field: String,
    #[serde(default = "default_max_tokens_key")]
    pub max_tokens_key: String,
    /// 该 provider 是否支持 `tool_choice` 字段（默认 true）。
    ///
    /// **修复 P2「Provider 配置无法关闭 tool_choice」**：`Dialect` 早已支持 `supports_tool_choice`，
    /// 但旧实现对配置文件 provider 一律硬编码为 `true`；而 `openai_compat` 在 tools 存在时会
    /// 发送 `tool_choice`——部分 OpenAI 兼容服务会拒绝该字段，用户却无法通过 rclaw.toml 关闭。
    /// 现在把它做成可配置字段（默认 true 保持兼容），并在 `build_provider_config` 透传到 Dialect。
    #[serde(default = "default_true")]
    pub supports_tool_choice: bool,
    /// 该 provider/模型的上下文窗口大小（token 数）。
    ///
    /// 用于按 `context_length` 派生会话压缩的 token 触发阈值与尾窗预算。缺省 `0` = 未声明，
    /// 按内置假设窗口（128K）派生——这会让 token 触发条件「默认生效」。在
    /// `[[llm.providers]]` 里按模型实际窗口填写（如 DeepSeek 128K = 131072）可得最准确的预算。
    #[serde(default)]
    pub context_length: usize,
    /// 该 provider 的单轮最大输出 token；缺省沿用 `[llm] max_tokens`。
    ///
    /// 不同模型输出上限不同（GLM-5.3-Flash 131072 / DeepSeek 393216），per-provider
    /// 覆盖让模型选择器切换模型时能同步换掉输出预算，而不影响其它 provider。
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// 思考模式：`enabled` / `disabled`；缺省 = 服务端默认。
    ///
    /// 并非所有模型都允许关闭（glm-5.3-flash 官方强制开启），启动期按能力族校验。
    #[serde(default)]
    pub thinking: Option<String>,
    /// 思考强度。各家值域不同：
    /// - DeepSeek：none / low / high / max
    /// - glm-5.3-flash：max / high / low
    /// - glm-5.4：low / high / max
    /// - qwen4 / qwen3.8（DashScope）：low / medium / xhigh（其余千问模型没有档位，
    ///   只有 enable_thinking 开关）
    /// - Kimi K3 系列：low / high / max（思考常开；K2.x 没有档位）
    /// - 腾讯混元 hy4 / hy4-flash：high（关闭思考用 thinking="disabled" 并删除本键；历史 low 兼容映射 high）
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// 媒体 content part 的 wire 方言：`openai` / `deepseek`；缺省按 base_url 自动判定。
    ///
    /// 代理域名（非 api.deepseek.com）时显式写 `deepseek`，避免媒体 part 用错方言。
    #[serde(default)]
    pub media_wire: Option<String>,
    /// 能力族覆盖：`zhipu` / `deepseek` / `qwen` / `moonshot` / `hunyuan` / `generic`。
    ///
    /// 缺省只按官方域名判定；自定义代理端点必须显式写这里，才能获得对应的
    /// 媒体方言/工具链推理校验/结束原因分类。
    #[serde(default)]
    pub flavor: Option<String>,
}

/// 安全 Debug：API key 只显示是否设置，避免 `Config` 被日志/`{:?}` 打印时泄露明文。
impl std::fmt::Debug for ProviderEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderEntry")
            .field("name", &self.name)
            .field("base_url", &safe_debug_url(&self.base_url))
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("auth", &self.auth)
            .field("reasoning_field", &self.reasoning_field)
            .field("max_tokens_key", &self.max_tokens_key)
            .field("supports_tool_choice", &self.supports_tool_choice)
            .field("context_length", &self.context_length)
            .field("max_tokens", &self.max_tokens)
            .field("thinking", &self.thinking)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("media_wire", &self.media_wire)
            .field("flavor", &self.flavor)
            .finish()
    }
}

/// Debug 输出的端点标签：去掉凭据/query/fragment；非法 URL 只给占位。
fn safe_debug_url(value: &str) -> String {
    match url::Url::parse(value.trim()) {
        Ok(mut parsed) if matches!(parsed.scheme(), "http" | "https") => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        _ => "<invalid-url>".to_string(),
    }
}

fn default_auth() -> String {
    "bearer".into()
}
fn default_reasoning() -> String {
    "reasoning_content".into()
}
fn default_max_tokens_key() -> String {
    "max_tokens".into()
}

/// `[web_search]` 及其 provider 子表。provider 表存在即代表已配置；`enabled=false`
/// 只在运行时跳过，仍会构建客户端，以便 `/search en <provider>` 无需重启即可恢复。
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchSection {
    #[serde(default = "default_false")]
    pub enabled: bool,
    /// 有序搜索链。空数组时按 doubao-custom → tavily → deepseek → zhipu → doubao-global
    /// 过滤出已配置的 provider。
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default = "default_true")]
    pub fallback: bool,
    #[serde(default = "default_web_search_read_top")]
    pub read_top: usize,
    #[serde(default = "default_web_search_max_results")]
    pub max_results: usize,
    #[serde(default = "default_web_search_total_timeout")]
    pub total_timeout_secs: u64,
    #[serde(default = "default_web_search_circuit_threshold")]
    pub circuit_failure_threshold: usize,
    #[serde(default = "default_web_search_circuit_cooldown")]
    pub circuit_cooldown_secs: u64,
    #[serde(default)]
    pub zhipu: Option<ZhipuSearchSection>,
    #[serde(default)]
    pub tavily: Option<TavilySearchSection>,
    #[serde(default)]
    pub deepseek: Option<DeepSeekSearchSection>,
    #[serde(default)]
    pub doubao_custom: Option<DoubaoSearchSection>,
    #[serde(default)]
    pub doubao_global: Option<DoubaoSearchSection>,
}

impl std::fmt::Debug for WebSearchSection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WebSearchSection")
            .field("enabled", &self.enabled)
            .field("order", &self.order)
            .field("fallback", &self.fallback)
            .field("read_top", &self.read_top)
            .field("max_results", &self.max_results)
            .field("total_timeout_secs", &self.total_timeout_secs)
            .field("circuit_failure_threshold", &self.circuit_failure_threshold)
            .field("circuit_cooldown_secs", &self.circuit_cooldown_secs)
            .field("zhipu_configured", &self.zhipu.is_some())
            .field("tavily_configured", &self.tavily.is_some())
            .field("deepseek_configured", &self.deepseek.is_some())
            .field("doubao_custom_configured", &self.doubao_custom.is_some())
            .field("doubao_global_configured", &self.doubao_global.is_some())
            .finish()
    }
}

impl Default for WebSearchSection {
    fn default() -> Self {
        WebSearchSection {
            enabled: false,
            order: Vec::new(),
            fallback: true,
            read_top: default_web_search_read_top(),
            max_results: default_web_search_max_results(),
            total_timeout_secs: default_web_search_total_timeout(),
            circuit_failure_threshold: default_web_search_circuit_threshold(),
            circuit_cooldown_secs: default_web_search_circuit_cooldown(),
            zhipu: None,
            tavily: None,
            deepseek: None,
            doubao_custom: None,
            doubao_global: None,
        }
    }
}

fn default_web_search_read_top() -> usize {
    1
}
fn default_web_search_max_results() -> usize {
    10
}
fn default_web_search_total_timeout() -> u64 {
    25
}
fn default_web_search_circuit_threshold() -> usize {
    3
}
fn default_web_search_circuit_cooldown() -> u64 {
    60
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZhipuSearchSection {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub api_key: String,
    #[serde(default = "default_zhipu_search_url")]
    pub search_url: String,
    #[serde(default = "default_zhipu_reader_url")]
    pub reader_url: String,
    #[serde(default = "default_zhipu_startup_timeout")]
    pub startup_timeout_secs: u64,
    #[serde(default = "default_zhipu_call_timeout")]
    pub call_timeout_secs: u64,
}

fn default_zhipu_search_url() -> String {
    "https://open.bigmodel.cn/api/mcp/web_search_prime/mcp".into()
}
fn default_zhipu_reader_url() -> String {
    "https://open.bigmodel.cn/api/mcp/web_reader/mcp".into()
}
fn default_zhipu_startup_timeout() -> u64 {
    10
}
fn default_zhipu_call_timeout() -> u64 {
    10
}

/// DeepSeek 搜索（客户端直连 `/v1/tools/search` + `/v1/tools/fetch`）。
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeepSeekSearchSection {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_deepseek_search_base_url")]
    pub base_url: String,
    #[serde(default = "default_deepseek_search_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_deepseek_search_max_results")]
    pub max_results: usize,
    /// 搜索时是否直接返回正文。
    ///
    /// 默认 true：一次搜索就带回正文（省一次 fetch 请求）；聚合路径只把 `read_top`
    /// 条正文送进渲染，`read_top=0` 时正文会被丢弃。置 false 则退回「搜索只拿摘要、
    /// 需要时再 fetch」。
    #[serde(default = "default_true")]
    pub need_content: bool,
}

impl Default for DeepSeekSearchSection {
    fn default() -> Self {
        DeepSeekSearchSection {
            enabled: true,
            api_key: String::new(),
            base_url: default_deepseek_search_base_url(),
            timeout_secs: default_deepseek_search_timeout(),
            max_results: default_deepseek_search_max_results(),
            need_content: true,
        }
    }
}

fn default_deepseek_search_base_url() -> String {
    "https://api.deepseek.com".into()
}
fn default_deepseek_search_timeout() -> u64 {
    20
}
fn default_deepseek_search_max_results() -> usize {
    10
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TavilySearchSection {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub api_keys: Vec<String>,
    #[serde(default = "default_tavily_base_url")]
    pub base_url: String,
    #[serde(default = "default_tavily_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_tavily_max_results")]
    pub max_results: usize,
    #[serde(default = "default_tavily_depth")]
    pub search_depth: String,
    #[serde(default)]
    pub include_answer: bool,
}

impl Default for TavilySearchSection {
    fn default() -> Self {
        TavilySearchSection {
            enabled: true,
            api_keys: Vec::new(),
            base_url: default_tavily_base_url(),
            timeout_secs: default_tavily_timeout(),
            max_results: default_tavily_max_results(),
            search_depth: default_tavily_depth(),
            include_answer: false,
        }
    }
}

fn default_tavily_base_url() -> String {
    "https://api.tavily.com".into()
}
fn default_tavily_timeout() -> u64 {
    20
}
fn default_tavily_max_results() -> usize {
    5
}
fn default_tavily_depth() -> String {
    "basic".into()
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DoubaoSearchSection {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub api_key: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default = "default_doubao_timeout")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub max_results: Option<usize>,
    /// 仅豆包 Global 支持；Custom 子表显式配置会在启动期报错。
    #[serde(default)]
    pub max_snippet_tokens: Option<usize>,
}

fn default_doubao_timeout() -> u64 {
    8
}

/// 启动期完成校验后的 web_search 配置。API Key 仅向各后端构造函数传递，
/// 不实现 `Debug`，避免被启动日志意外展开。
pub struct WebSearchRuntimeConfig {
    pub tool: rclaw_tools::WebSearchConfig,
    pub order: Vec<rclaw_tools::BackendId>,
    pub enabled: Vec<(rclaw_tools::BackendId, bool)>,
    pub fallback: bool,
    pub circuit_failure_threshold: usize,
    pub circuit_cooldown_secs: u64,
    pub zhipu: Option<rclaw_tools::ZhipuSearchConfig>,
    pub tavily: Option<rclaw_tools::TavilySearchConfig>,
    pub deepseek: Option<rclaw_tools::DeepSeekSearchConfig>,
    pub doubao_custom: Option<rclaw_tools::DoubaoSearchConfig>,
    pub doubao_global: Option<rclaw_tools::DoubaoSearchConfig>,
}

#[derive(Clone, Debug, Deserialize)]
// deny_unknown_fields：修复 P3「Weixin 重试相关字段不可从 TOML 配置」的配套防御。
// 现已把 WeixinConfig 的全部运行时调优项都暴露到本结构（见下方字段），任何【未识别】的
// TOML 键（如把 retry_sec 误写成 retry_secs）将直接解析失败，而非被静默忽略。
#[serde(deny_unknown_fields)]
pub struct WeixinSection {
    #[serde(default)]
    pub enabled: Option<bool>,
    pub token: Option<String>,
    pub allow_from: Option<String>,
    #[serde(default = "default_weixin_base")]
    pub api_base: String,
    /// 媒体 CDN 基座（图片/文件/视频上传下载）。默认官方 novac2c CDN。
    #[serde(default = "default_weixin_cdn_base")]
    pub cdn_base: String,
    /// 单分片最大字节数（UTF-8 安全分段）。下限保护在 [`Config::weixin_channel_config`] 中做（>=1）。
    #[serde(default = "default_chunk")]
    pub chunk_bytes: usize,
    /// 长轮询单次超时（秒）。对应 [`WeixinConfig::poll_timeout_sec`]。
    #[serde(default = "default_weixin_poll_timeout")]
    pub poll_timeout_sec: u64,
    /// 两次重试之间的基础间隔（秒）。对应 [`WeixinConfig::retry_sec`]。
    #[serde(default = "default_weixin_retry")]
    pub retry_sec: u64,
    /// 连续失败达阈值后的退避时长（秒）。对应 [`WeixinConfig::backoff_sec`]。
    #[serde(default = "default_weixin_backoff")]
    pub backoff_sec: u64,
    /// 单分片最大重试次数 / 连续失败阈值。对应 [`WeixinConfig::max_failures`]。
    /// 下限保护在 [`Config::weixin_channel_config`] 中做（>=1）。
    #[serde(default = "default_weixin_max_failures")]
    pub max_failures: u32,
}
impl Default for WeixinSection {
    fn default() -> Self {
        WeixinSection {
            enabled: None,
            token: None,
            allow_from: None,
            api_base: default_weixin_base(),
            cdn_base: default_weixin_cdn_base(),
            chunk_bytes: default_chunk(),
            poll_timeout_sec: default_weixin_poll_timeout(),
            retry_sec: default_weixin_retry(),
            backoff_sec: default_weixin_backoff(),
            max_failures: default_weixin_max_failures(),
        }
    }
}
fn default_weixin_base() -> String {
    "https://ilinkai.weixin.qq.com".into()
}
fn default_weixin_cdn_base() -> String {
    "https://novac2c.cdn.weixin.qq.com/c2c".into()
}
fn default_chunk() -> usize {
    2000
}
// 微信调优项默认值——与 [`WeixinConfig::default`] 保持一致，保证「未在 TOML 显式配置」时
// 行为与旧实现（恒用 Default）完全相同，不引入回归。
fn default_weixin_poll_timeout() -> u64 {
    35
}
fn default_weixin_retry() -> u64 {
    2
}
fn default_weixin_backoff() -> u64 {
    30
}
fn default_weixin_max_failures() -> u32 {
    3
}

// ---------------------------------------------------------------------------
// wxbot（VA + WCX 容器内个人微信）
// ---------------------------------------------------------------------------

/// `[wxbot]` 段：个人微信通道配置（VA + WCX 容器内微信，经本机 REST/webhook 交互）。
/// 与 [`WeixinSection`] 一样启用 deny_unknown_fields，拼错字段（如把 api_token 误写成
/// apitoken）将在启动期直接解析失败，而非静默忽略。设计契约见 docs/wxbot-channel.md。
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WxbotSection {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// wcx ApiServer 基址（必须 loopback：127.0.0.1 / [::1] / localhost）。
    #[serde(default = "default_wxbot_api_base")]
    pub api_base: String,
    /// wcx「API + MCP 服务器」的认证令牌；启用时必须非空。
    pub api_token: Option<String>,
    /// webhook 监听地址（必须 loopback）。
    #[serde(default = "default_wxbot_webhook_listen")]
    pub webhook_listen: String,
    #[serde(default = "default_wxbot_webhook_path")]
    pub webhook_path: String,
    /// webhook secret（与 wcx WebhookPush 一致）；启用时必须非空。
    pub webhook_secret: Option<String>,
    /// 逗号分隔的允许私聊 wxid；空 = 放行全部。
    pub allow_from: Option<String>,
    /// 逗号分隔的允许群 id（xxx@chatroom）；空 = 所有群不响应。
    pub allow_groups: Option<String>,
    /// 群消息触发策略：mention(仅精确 @ 本账号) / all。
    #[serde(default = "default_wxbot_group_reply_policy")]
    pub group_reply_policy: String,
    /// 兜底长轮询开关（webhook 主路之外的 fallback）。
    #[serde(default = "default_wxbot_poll_fallback")]
    pub poll_fallback_enabled: bool,
    /// 长轮询单次超时（秒）。
    #[serde(default = "default_wxbot_poll_timeout")]
    pub poll_timeout_sec: u64,
    /// 两次重试之间的基础间隔（秒）。
    #[serde(default = "default_wxbot_retry")]
    pub retry_sec: u64,
    /// 连续失败达阈值后的退避时长（秒）。
    #[serde(default = "default_wxbot_backoff")]
    pub backoff_sec: u64,
    /// 单分片最大重试次数 / 连续失败阈值。下限保护在 [`Config::wxbot_channel_config`] 中做（>=1）。
    #[serde(default = "default_wxbot_max_failures")]
    pub max_failures: u32,
    /// 单分片最大字节数（UTF-8 安全分段）。下限保护在 [`Config::wxbot_channel_config`] 中做（>=1）。
    #[serde(default = "default_chunk")]
    pub chunk_bytes: usize,
    /// 出站相邻发送基础间隔（秒）。
    #[serde(default = "default_wxbot_send_min_gap")]
    pub send_min_gap_sec: u64,
    /// 出站发送随机抖动上限（秒）。
    #[serde(default = "default_wxbot_send_jitter")]
    pub send_jitter_sec: u64,
    /// 60s 滑动窗口内最大发送条数；0 = 关闭窗口限制。
    #[serde(default = "default_wxbot_send_window_max")]
    pub send_window_max: usize,
    /// 连续发送失败熔断阈值；0 = 关闭熔断。
    #[serde(default = "default_wxbot_send_failure_fuse")]
    pub send_failure_fuse: u32,
    /// 拟人化分段总开关（默认关）。
    #[serde(default = "default_wxbot_humanize_enabled")]
    pub humanize_enabled: bool,
    /// 首条前的“思考”停顿（毫秒）。
    #[serde(default = "default_wxbot_humanize_think_ms")]
    pub humanize_think_ms: u64,
    /// 单段目标字符数（软上限；硬上限仍是 chunk_bytes）。
    #[serde(default = "default_wxbot_humanize_segment_chars")]
    pub humanize_segment_chars: usize,
    /// 期望段数（软上限；超长文本允许更多）。
    #[serde(default = "default_wxbot_humanize_segment_max")]
    pub humanize_segment_max: usize,
    /// 段间停顿下限（毫秒）。
    #[serde(default = "default_wxbot_humanize_interval_min_ms")]
    pub humanize_segment_interval_min_ms: u64,
    /// 段间停顿上限（毫秒）。
    #[serde(default = "default_wxbot_humanize_interval_max_ms")]
    pub humanize_segment_interval_max_ms: u64,
}

impl Default for WxbotSection {
    fn default() -> Self {
        WxbotSection {
            enabled: None,
            api_base: default_wxbot_api_base(),
            api_token: None,
            webhook_listen: default_wxbot_webhook_listen(),
            webhook_path: default_wxbot_webhook_path(),
            webhook_secret: None,
            allow_from: None,
            allow_groups: None,
            group_reply_policy: default_wxbot_group_reply_policy(),
            poll_fallback_enabled: default_wxbot_poll_fallback(),
            poll_timeout_sec: default_wxbot_poll_timeout(),
            retry_sec: default_wxbot_retry(),
            backoff_sec: default_wxbot_backoff(),
            max_failures: default_wxbot_max_failures(),
            chunk_bytes: default_chunk(),
            send_min_gap_sec: default_wxbot_send_min_gap(),
            send_jitter_sec: default_wxbot_send_jitter(),
            send_window_max: default_wxbot_send_window_max(),
            send_failure_fuse: default_wxbot_send_failure_fuse(),
            humanize_enabled: default_wxbot_humanize_enabled(),
            humanize_think_ms: default_wxbot_humanize_think_ms(),
            humanize_segment_chars: default_wxbot_humanize_segment_chars(),
            humanize_segment_max: default_wxbot_humanize_segment_max(),
            humanize_segment_interval_min_ms: default_wxbot_humanize_interval_min_ms(),
            humanize_segment_interval_max_ms: default_wxbot_humanize_interval_max_ms(),
        }
    }
}
fn default_wxbot_api_base() -> String {
    "http://127.0.0.1:3001".into()
}
fn default_wxbot_webhook_listen() -> String {
    "127.0.0.1:38081".into()
}
fn default_wxbot_webhook_path() -> String {
    "/wxbot/webhook".into()
}
fn default_wxbot_group_reply_policy() -> String {
    "mention".into()
}
fn default_wxbot_poll_fallback() -> bool {
    true
}
// wxbot 调优项默认值——与 [`WxbotConfig::default`] 保持一致。
fn default_wxbot_poll_timeout() -> u64 {
    60
}
fn default_wxbot_retry() -> u64 {
    2
}
fn default_wxbot_backoff() -> u64 {
    30
}
fn default_wxbot_max_failures() -> u32 {
    3
}
fn default_wxbot_send_min_gap() -> u64 {
    2
}
fn default_wxbot_send_jitter() -> u64 {
    3
}
fn default_wxbot_send_window_max() -> usize {
    10
}
fn default_wxbot_send_failure_fuse() -> u32 {
    5
}
fn default_wxbot_humanize_enabled() -> bool {
    false
}
fn default_wxbot_humanize_think_ms() -> u64 {
    600
}
fn default_wxbot_humanize_segment_chars() -> usize {
    60
}
fn default_wxbot_humanize_segment_max() -> usize {
    3
}
fn default_wxbot_humanize_interval_min_ms() -> u64 {
    700
}
fn default_wxbot_humanize_interval_max_ms() -> u64 {
    1500
}

// ---------------------------------------------------------------------------
// NapCatQQ（OneBot 11 over WebSocket）
// ---------------------------------------------------------------------------

/// `[napcat]` 段：NapCatQQ 通道配置。与 [`WeixinSection`] 一样启用 deny_unknown_fields，
/// 拼错字段（如把 ws_url 误写成 wsurl）将在启动期直接解析失败，而非静默忽略。
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NapCatSection {
    #[serde(default)]
    pub enabled: Option<bool>,
    /// NapCat WebSocket 地址，如 `ws://127.0.0.1:3001`。
    pub ws_url: Option<String>,
    /// access_token（与 NapCat 配置一致）；留空表示不鉴权。
    pub access_token: Option<String>,
    /// 逗号分隔的允许用户 QQ，空=放行全部，支持 `*`。
    pub allow_from: Option<String>,
    /// 逗号分隔的允许群号，空=放行全部群，支持 `*`。
    pub allow_groups: Option<String>,
    /// 逗号分隔的拉黑用户 QQ，优先级高于 allow_from，支持 `*`。
    pub block_from: Option<String>,
    /// 逗号分隔的「max 权限」用户 QQ：这些 QQ 的私聊消息可让 read/write/edit/list/grep/shell
    /// 操作 agent 目录外任意路径；其它消息仍被限制在 agent 目录内。空=无人拥有 max 权限，支持 `*`。
    pub max_from: Option<String>,
    /// 群消息响应模式：`none` / `at_only` / `all`。对应 [`NapCatConfig::group_response_mode`]。
    #[serde(default = "default_napcat_group_response_mode")]
    pub group_response_mode: String,
    /// 心跳间隔（秒）。对应 [`NapCatConfig::heartbeat_interval_sec`]。
    #[serde(default = "default_napcat_heartbeat_interval")]
    pub heartbeat_interval_sec: u64,
    /// 重连基础退避（秒，指数翻倍上限 60）。对应 [`NapCatConfig::reconnect_delay_sec`]。
    #[serde(default = "default_napcat_reconnect_delay")]
    pub reconnect_delay_sec: u64,
    /// 单条出站文本的最大字节数（按 UTF-8 边界安全分段）。超过该值的回复改走合并转发卡片。
    /// 对应 [`rclaw_channels::NapCatConfig::send_chunk_bytes`]。
    #[serde(default = "default_napcat_send_chunk_bytes")]
    pub send_chunk_bytes: usize,
}
impl Default for NapCatSection {
    fn default() -> Self {
        NapCatSection {
            enabled: None,
            ws_url: None,
            access_token: None,
            allow_from: None,
            allow_groups: None,
            block_from: None,
            max_from: None,
            group_response_mode: default_napcat_group_response_mode(),
            heartbeat_interval_sec: default_napcat_heartbeat_interval(),
            reconnect_delay_sec: default_napcat_reconnect_delay(),
            send_chunk_bytes: default_napcat_send_chunk_bytes(),
        }
    }
}
fn default_napcat_group_response_mode() -> String {
    "all".into()
}
fn default_napcat_heartbeat_interval() -> u64 {
    30
}
fn default_napcat_reconnect_delay() -> u64 {
    5
}
fn default_napcat_send_chunk_bytes() -> usize {
    NapCatConfig::default().send_chunk_bytes
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CronSection {
    #[serde(default = "default_cron_interval")]
    pub check_interval_sec: u64,
}
impl Default for CronSection {
    fn default() -> Self {
        CronSection {
            check_interval_sec: default_cron_interval(),
        }
    }
}
fn default_cron_interval() -> u64 {
    60
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatSection {
    #[serde(default = "default_heartbeat_interval")]
    pub interval_sec: u64,
}
impl Default for HeartbeatSection {
    fn default() -> Self {
        HeartbeatSection {
            interval_sec: default_heartbeat_interval(),
        }
    }
}
fn default_heartbeat_interval() -> u64 {
    1800
}

// ---------------------------------------------------------------------------
// 技能执行
// ---------------------------------------------------------------------------

/// `[skills]` 段：skill 入口（skill.toml 声明式动态工具）执行参数。
///
/// 缺省（无 `[skills]` 段）时 `max_output_bytes = None`，运行期取
/// `rclaw-tools` 内置默认 64 KiB，与历史行为逐字节一致（Android 移植 D7）。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsSection {
    /// 技能 stdout/stderr 单流字节截断上限（两流各自限额）。可选；不写即默认。
    /// 注意真正的硬上限是 LLM 上下文窗口——64 KiB 中文已折合约 3–6 万 token，
    /// 调大只会把截断转嫁给会话压缩并增加成本。
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
}

// ---------------------------------------------------------------------------
// 日志
// ---------------------------------------------------------------------------

/// `[log]` 段：运行期日志控制。
///
/// - `console_level`：控制台日志等级（error/warn/info/debug/trace）。
/// - `file_level`：文件日志等级（error/warn/info/debug/trace）。两者【各自独立】——
///   例如可控制台 debug、文件 info。
/// - `console`：是否输出到控制台（stdout）。
/// - `file`：是否输出到文件（按日轮转，写入 `dir/file_name.YYYY-MM-DD`）。
///
/// `console` 与 `file` 互相独立——四种组合（仅控制台 / 仅文件 / 两者都开 / 两者都关）
/// 均合法，开关其一不影响另一个。`RUST_LOG` 环境变量若设置则【同时覆盖】两者（运维逃生通道）。
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogSection {
    /// 控制台日志等级字符串。启动期经 [`parse_log_level`] 校验，拼错会直接 fail-fast。
    #[serde(default = "default_log_level")]
    pub console_level: String,
    /// 文件日志等级字符串。启动期经 [`parse_log_level`] 校验，拼错会直接 fail-fast。
    #[serde(default = "default_log_level")]
    pub file_level: String,
    /// 是否输出到控制台（stdout）。缺省 `false`——默认仅写文件，避免常驻进程刷屏控制台。
    #[serde(default = "default_false")]
    pub console: bool,
    /// 是否输出到文件（按日轮转，写入 `dir/file_name.YYYY-MM-DD`）。缺省 `true`。
    #[serde(default = "default_true")]
    pub file: bool,
    /// 日志文件目录（相对 CWD 或绝对路径）。留空（默认）则写入 agent/logs（与 config/skills 平级）；
    /// 仅 `file = true` 时使用，不存在则自动创建。
    #[serde(default = "default_log_dir")]
    pub dir: String,
    /// 日志文件名前缀；实际按日轮转为 `<file_name>.YYYY-MM-DD`。
    #[serde(default = "default_log_file_name")]
    pub file_name: String,
}

impl Default for LogSection {
    fn default() -> Self {
        LogSection {
            console_level: default_log_level(),
            file_level: default_log_level(),
            // 默认：写文件 info、不输出到控制台。适合常驻 / 守护进程——日志落盘可追溯，
            // 控制台不被刷屏。需要控制台输出时在 [log] 设 console = true。
            console: false,
            file: true,
            dir: default_log_dir(),
            file_name: default_log_file_name(),
        }
    }
}

fn default_log_level() -> String {
    "info".into()
}
fn default_log_dir() -> String {
    // 留空 → init_tracing 回退到 agent/logs（与 config/skills 平级）。
    String::new()
}
fn default_log_file_name() -> String {
    "rclaw.log".into()
}

// ---------------------------------------------------------------------------
// 加载
// ---------------------------------------------------------------------------

/// 已从 schema 整节删除、但旧版本可能写进 `rclaw.toml` 的顶层配置键。
/// 顶层 [`Config`] 启用 `deny_unknown_fields`：这些键若不剥离，旧配置在升级后
/// 会被当「拼错的键」拒绝，应用启动即「解析 rclaw.toml 失败」（实例：v2.8.0
/// 删除 `[web_browser]`，v2.7.x 的配置在其上无法启动）。只收录确认退役的键，
/// 现存键的拼写错误防护不受影响。
pub const REMOVED_LEGACY_TOP_LEVEL_KEYS: &[&str] = &["web_browser"];

/// 剥离 [`REMOVED_LEGACY_TOP_LEVEL_KEYS`] 中的遗留顶层键，返回 (清理后文本,
/// 被移除的键)。经 toml_edit 保真往返：其余内容的注释与格式逐字节不动，
/// 后续严格解析的报错行号仍指向原文。文本本身有语法错误时原样返回——
/// 让严格解析报出原始错误。
pub fn strip_removed_legacy_sections(text: &str) -> (String, Vec<&'static str>) {
    let mut doc = match text.parse::<toml_edit::DocumentMut>() {
        Ok(doc) => doc,
        Err(_) => return (text.to_string(), Vec::new()),
    };
    let mut removed = Vec::new();
    for key in REMOVED_LEGACY_TOP_LEVEL_KEYS.iter().copied() {
        if doc.remove(key).is_some() {
            removed.push(key);
        }
    }
    if removed.is_empty() {
        return (text.to_string(), removed);
    }
    (doc.to_string(), removed)
}

/// 启动迁移要补的默认 DeepSeek provider 条目：与会话页模型选择器自动补条目用的
/// deepseek-flash 档同参（1M 上下文 / 128K 输出 / 思考默认开），`api_key` 留空待
/// 用户填写。条目已存在时迁移不动它（用户自定义的 model / 代理端点一律保留）。
const DEFAULT_DEEPSEEK_ENTRY: rclaw_store::toml_file::NewProviderEntry<'static> =
    rclaw_store::toml_file::NewProviderEntry {
        name: "deepseek",
        base_url: "https://api.deepseek.com/v1",
        model: "deepseek-flash",
        context_length: 1_048_576,
        max_tokens: 128_000,
        thinking: "enabled",
        reasoning_effort: "high",
        media_wire: "deepseek",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_tokens",
        flavor: Some("deepseek"),
    };

/// 迁移补进的新 provider 条目的注释前缀（与模型选择器的文案区分开）。
const DEFAULT_DEEPSEEK_TABLE_PREFIX: &str =
    "# 启动时自动补齐的默认 DeepSeek 条目：填入 api_key 后即可在会话页选择 DeepSeek 模型\n";

/// 启动迁移要补的默认千问（阿里云百炼 DashScope）条目：qwen4-max 档（1M / 128K /
/// 思考默认开），`api_key` 留空待用户填写。条目已存在时迁移不动它。
const DEFAULT_QWEN_ENTRY: rclaw_store::toml_file::NewProviderEntry<'static> =
    rclaw_store::toml_file::NewProviderEntry {
        name: "qwen",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        model: "qwen4-max",
        context_length: 1_000_000,
        max_tokens: 128_000,
        thinking: "enabled",
        reasoning_effort: "xhigh",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_tokens",
        flavor: Some("qwen"),
    };

const DEFAULT_QWEN_TABLE_PREFIX: &str =
    "# 启动时自动补齐的默认千问条目：填入 api_key 后即可在会话页选择 Qwen 模型\n";

/// 启动迁移要补的默认 Kimi（Moonshot）条目：kimi-k3.1-pro 档（1M / 128K 输出 /
/// 思考常开 effort=high）。国际站 key 把 base_url 换成 api.moonshot.ai/v1。
const DEFAULT_KIMI_ENTRY: rclaw_store::toml_file::NewProviderEntry<'static> =
    rclaw_store::toml_file::NewProviderEntry {
        name: "kimi",
        base_url: "https://api.moonshot.cn/v1",
        model: "kimi-k3.1-pro",
        context_length: 1_048_576,
        max_tokens: 131_072,
        thinking: "enabled",
        reasoning_effort: "high",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_completion_tokens",
        flavor: Some("moonshot"),
    };

const DEFAULT_KIMI_TABLE_PREFIX: &str =
    "# 启动时自动补齐的默认 Kimi 条目：填入 api_key 后即可在会话页选择 Kimi 模型\n";

/// 启动迁移要补的默认腾讯混元条目：hy4 档（TokenHub 网关，1M / 64K 输出 / 多模态 /
/// 深度思考默认 high；同族 hy4-flash 可在模型选择器直接切换）。
const DEFAULT_HUNYUAN_ENTRY: rclaw_store::toml_file::NewProviderEntry<'static> =
    rclaw_store::toml_file::NewProviderEntry {
        name: "hunyuan",
        base_url: "https://tokenhub.tencentmaas.com/v1",
        model: "hy4",
        context_length: 1_000_000,
        max_tokens: 65_536,
        thinking: "enabled",
        reasoning_effort: "high",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_completion_tokens",
        flavor: Some("hunyuan"),
    };

const DEFAULT_HUNYUAN_TABLE_PREFIX: &str =
    "# 启动时自动补齐的默认混元条目：填入 api_key 后即可在会话页选择混元模型\n";

/// 启动迁移补齐的全部默认 provider 条目（条目 + 注释前缀 + 变更键名）。
const DEFAULT_PROVIDER_SEEDS: [(
    &rclaw_store::toml_file::NewProviderEntry<'static>,
    &str,
    &str,
); 4] = [
    (
        &DEFAULT_DEEPSEEK_ENTRY,
        DEFAULT_DEEPSEEK_TABLE_PREFIX,
        "llm.providers.deepseek",
    ),
    (
        &DEFAULT_QWEN_ENTRY,
        DEFAULT_QWEN_TABLE_PREFIX,
        "llm.providers.qwen",
    ),
    (
        &DEFAULT_KIMI_ENTRY,
        DEFAULT_KIMI_TABLE_PREFIX,
        "llm.providers.kimi",
    ),
    (
        &DEFAULT_HUNYUAN_ENTRY,
        DEFAULT_HUNYUAN_TABLE_PREFIX,
        "llm.providers.hunyuan",
    ),
];

/// 按模型窗口派生安全的输出上限：窗口的一半（另一半留给含工具结果的提示词），封顶
/// 128000；窗口 0（未声明）取 32768 的保守值。向导生成、启动修复、导入修复共用，
/// 保证每条写路径的口径一致。
pub fn safe_output_for_window(context_length: u64) -> u64 {
    const OUTPUT_CAP: u64 = 128_000;
    if context_length == 0 {
        return 32_768;
    }
    (context_length / 2).clamp(1, OUTPUT_CAP)
}

/// 旧版对未写 `model` 的 provider 实际使用的模型（当时是无条件兜底）。
const LEGACY_DEFAULT_MODEL: &str = "deepseek-v4-pro";

/// 一条 provider 条目需要的补齐。
#[derive(Debug, Default, PartialEq, Eq)]
struct EntryRepair {
    /// 补上旧版实际使用的 model。
    model: bool,
    /// 补上按窗口派生的输出上限。
    max_tokens: Option<i64>,
}

/// 旧版配置里 provider 条目的两种「靠隐式兜底才成立」的形态，升级后都不再静默兜底，
/// 必须显式补上（保持行为不变）：
/// - 没写 `model` 且没有全局 `[llm].model` 覆盖：旧版一律按 [`LEGACY_DEFAULT_MODEL`]
///   构造（包括 DeepSeek 代理、智谱、自定义端点）。不补的话，非默认 provider 会在
///   装配时报「缺少 model」——旧版能用的配置升级后启动失败。
/// - 没写 `max_tokens`、继承的全局 `[llm].max_tokens`（缺省 4096）顶满模型窗口：
///   旧版向导的 custom 预设就是这种形态（窗口 128000 + 全局 128000），按
///   [`validate_provider_output_window`] 会被拒绝启动。补上按窗口派生的值
///   （[`safe_output_for_window`]）。
///
/// 显式写了的键一律不动——那是用户自己的值，不合法由校验报错。
fn entry_repair(
    model_raw: Result<Option<&str>, ()>,
    context_length: Option<i64>,
    has_max_tokens: bool,
    global_model_set: bool,
    global_max_tokens: i64,
) -> EntryRepair {
    let mut repair = EntryRepair::default();
    // 旧版对 model 的 trim 语义：键缺失、空串、纯空白都等于「未设置」，一律走
    // 兜底——升级迁移要按同一语义把旧版实际使用的模型显式补出来。键存在但不是
    // 字符串（数字 / 布尔 / 数组，Err）是非法配置：不修，留给配置解析报错，不能
    // 静默覆盖用户的显式值。
    let model_unset = match model_raw {
        Err(()) => false,
        Ok(None) => true,
        Ok(Some(model)) => model.trim().is_empty(),
    };
    if model_unset && !global_model_set {
        repair.model = true;
    }
    if !has_max_tokens {
        if let Some(context_length) = context_length.filter(|value| *value > 0) {
            if global_max_tokens >= context_length {
                repair.max_tokens = Some(
                    i64::try_from(safe_output_for_window(context_length as u64))
                        .unwrap_or(i64::MAX),
                );
            }
        }
    }
    repair
}

/// 说明注释挂在键的装饰上（值的装饰渲染在 `=` 之后，放注释会产生非法 TOML）。
/// 固定文案 + 纯数字 / 固定模型名：不把配置里的任何原文拼进装饰。
fn repair_table(
    table: &mut toml_edit::Table,
    global_model_set: bool,
    global_max_tokens: i64,
) -> bool {
    let repair = entry_repair(
        // Err = 键存在但值不是字符串（非法配置，不修）。
        match table.get("model") {
            None => Ok(None),
            Some(value) => value.as_str().map(Some).ok_or(()),
        },
        table.get("context_length").and_then(|v| v.as_integer()),
        table.contains_key("max_tokens"),
        global_model_set,
        global_max_tokens,
    );
    let mut changed = false;
    if repair.model {
        match table.get_mut("model") {
            // 键已存在（空白字符串）：保留键与值的装饰（含行尾注释），只换内容。
            Some(existing) => {
                if let Some(value) = existing.as_value_mut() {
                    let decor = value.decor().clone();
                    let mut new_value = toml_edit::Value::from(LEGACY_DEFAULT_MODEL);
                    *new_value.decor_mut() = decor;
                    *value = new_value;
                    changed = true;
                }
            }
            None => {
                let mut key = toml_edit::Key::new("model");
                key.leaf_decor_mut().set_prefix(
                    "\n# 旧版对未写 model 的 provider 一律使用这个模型；升级后不再静默兜底，这里显式写出来（行为不变，可按需修改）\n",
                );
                table.insert_formatted(
                    &key,
                    toml_edit::Item::Value(toml_edit::Value::from(LEGACY_DEFAULT_MODEL)),
                );
                changed = true;
            }
        }
    }
    if let Some(max_tokens) = repair.max_tokens {
        let mut key = toml_edit::Key::new("max_tokens");
        key.leaf_decor_mut().set_prefix(
            "\n# 输出上限必须小于模型窗口（context_length 是含提示词的总窗口）：按窗口一半补齐，可按需调整\n",
        );
        table.insert_formatted(
            &key,
            toml_edit::Item::Value(toml_edit::Value::from(max_tokens)),
        );
        changed = true;
    }
    changed
}

fn repair_inline_table(
    table: &mut toml_edit::InlineTable,
    global_model_set: bool,
    global_max_tokens: i64,
) -> bool {
    let repair = entry_repair(
        // Err = 键存在但值不是字符串（非法配置，不修）。
        match table.get("model") {
            None => Ok(None),
            Some(value) => value.as_str().map(Some).ok_or(()),
        },
        table.get("context_length").and_then(|v| v.as_integer()),
        table.contains_key("max_tokens"),
        global_model_set,
        global_max_tokens,
    );
    if repair.model {
        table.insert("model", toml_edit::Value::from(LEGACY_DEFAULT_MODEL));
    }
    if let Some(max_tokens) = repair.max_tokens {
        table.insert("max_tokens", toml_edit::Value::from(max_tokens));
    }
    repair.model || repair.max_tokens.is_some()
}

/// 修复旧版配置里 provider 条目的隐式兜底（见 [`entry_repair`]）。幂等，注释与键序
/// 保真，保持输入的换行风格；返回 `None` 表示无需改写。
pub fn repair_legacy_provider_entries(text: &str) -> Option<String> {
    let crlf = text.contains("\r\n");
    let mut doc = text.parse::<toml_edit::DocumentMut>().ok()?;
    let (global_model_set, global_max_tokens) = match doc.get("llm") {
        Some(toml_edit::Item::Table(table)) => (
            table
                .get("model")
                .and_then(|v| v.as_str())
                .is_some_and(|model| !model.trim().is_empty()),
            table.get("max_tokens").and_then(|v| v.as_integer()),
        ),
        Some(toml_edit::Item::Value(toml_edit::Value::InlineTable(table))) => (
            table
                .get("model")
                .and_then(|v| v.as_str())
                .is_some_and(|model| !model.trim().is_empty()),
            table.get("max_tokens").and_then(|v| v.as_integer()),
        ),
        _ => (false, None),
    };
    let global_max_tokens = global_max_tokens.unwrap_or_else(|| i64::from(default_max_tokens()));

    let mut changed = false;
    match doc.get_mut("llm") {
        Some(toml_edit::Item::Table(llm)) => match llm.get_mut("providers") {
            Some(toml_edit::Item::ArrayOfTables(tables)) => {
                for table in tables.iter_mut() {
                    changed |= repair_table(table, global_model_set, global_max_tokens);
                }
            }
            Some(toml_edit::Item::Value(toml_edit::Value::Array(array))) => {
                for value in array.iter_mut() {
                    if let Some(table) = value.as_inline_table_mut() {
                        changed |= repair_inline_table(table, global_model_set, global_max_tokens);
                    }
                }
            }
            _ => {}
        },
        Some(toml_edit::Item::Value(toml_edit::Value::InlineTable(llm))) => {
            if let Some(toml_edit::Value::Array(array)) = llm.get_mut("providers") {
                for value in array.iter_mut() {
                    if let Some(table) = value.as_inline_table_mut() {
                        changed |= repair_inline_table(table, global_model_set, global_max_tokens);
                    }
                }
            }
        }
        _ => {}
    }
    if !changed {
        return None;
    }
    let out = doc.to_string();
    // toml_edit 渲染统一用 LF：原文件是 CRLF 时还原（输出若已含 CR 说明渲染保留了
    // 原样，不再转换以免出现 \r\r\n）。
    Some(if crlf && !out.contains('\r') {
        out.replace('\n', "\r\n")
    } else {
        out
    })
}

/// 启动时的配置文本改写（桌面 `load_from_dir*`、APK `from_toml_purging_legacy`、
/// 整文件导入共用，保证三处迁移语义一致）：先归一化 Windows 路径字面量（`\U` 等
/// 非法转义会让 toml_edit 解析失败，不归一化迁移就会静默跳过），再剥离已退役遗留
/// 节、补默认 provider 条目（DeepSeek/千问/Kimi/混元）、修复 provider 条目的隐式兜底。返回 `(改写后文本, 本次
/// 改动的键)`；键列表为空表示无需写盘（磁盘字节保持不动，调用方按改写后文本解析）。
///
/// 各步都经 toml_edit 渲染（统一 LF）：原文件是 CRLF 时在最后统一还原，不让一次
/// 迁移把整份配置的换行风格改掉。
pub fn prepare_config_startup_writes(text: &str) -> (String, Vec<&'static str>) {
    let crlf = text.contains("\r\n");
    let normalized = normalize_windows_path_basic_strings(text);
    // 归一化本身改了文本（非法 `\U` 等转义已修复）也要写回：文件保持原样的话，
    // 配置面板 / 结构化保存按原始文本严格解析仍会失败。其余步骤没改时归一化改动
    // 单独记一个键，保证写回发生。
    let normalized_changed = normalized != text;
    let (stripped, removed) = strip_removed_legacy_sections(&normalized);
    let (mut current, mut changed) = match ensure_default_providers_config(&stripped) {
        Some((mutated, keys)) => {
            let mut changed = removed;
            changed.extend(keys);
            (mutated, changed)
        }
        None => (stripped, removed),
    };
    if let Some(repaired) = repair_legacy_provider_entries(&current) {
        current = repaired;
        changed.push("llm.providers");
    }
    if normalized_changed && current != text {
        changed.push("path-normalization");
    }
    if crlf && !current.contains('\r') {
        current = current.replace('\n', "\r\n");
    }
    (current, changed)
}

/// 面板保存的第一步：只做「让编辑能寻址」的结构性迁移（路径字面量归一化、
/// 剥离已退役节、补默认 provider 条目与搜索子表、换行风格保持），**不做**按旧值
/// 派生的修复（旧版 model 兜底、条目输出上限）。派生修复必须在用户编辑之后再做：
/// 否则会按旧全局值把条目级上限写死，把用户本批调低的全局上限盖掉。
pub fn prepare_config_for_editing(text: &str) -> String {
    let crlf = text.contains("\r\n");
    let normalized = normalize_windows_path_basic_strings(text);
    let (stripped, _) = strip_removed_legacy_sections(&normalized);
    let mut current = match ensure_default_providers_config(&stripped) {
        Some((mutated, _)) => mutated,
        None => stripped,
    };
    if crlf && !current.contains('\r') {
        current = current.replace('\n', "\r\n");
    }
    current
}

/// 面板保存用：只做启动期同一条 web_search 语义校验（显式 order 覆盖所有已配置子表、
/// 无未知方式…），不做其余启动校验——面板不追咎与本批编辑无关的既有问题。
pub fn check_web_search_for_startup(text: &str) -> Result<()> {
    let normalized = normalize_windows_path_basic_strings(text);
    let (stripped, _) = strip_removed_legacy_sections(&normalized);
    let cfg: Config = toml::from_str(&stripped)
        .map_err(|error| anyhow::anyhow!("解析 rclaw.toml 失败: {}", toml_error_summary(&error)))?;
    cfg.web_search_runtime_config()
        .map(|_| ())
        .map_err(|error| anyhow::anyhow!("web_search 配置非法: {error:#}"))
}

/// 启动迁移：把默认 DeepSeek provider 条目与 `[web_search]` 的 deepseek 项补进配置
/// 文本。幂等（已有同名 provider / order 已含 deepseek 时不重复写），注释与键序
/// 保真。返回 `(迁移后文本, 本次补齐的键)`；无需迁移时返回 `None`。
///
/// 背景：模型选择器只在用户切到 DeepSeek 时才自动补 provider 条目，旧版本生成的
/// 配置既没有条目，显式的 `web_search.order` 里也没有 deepseek——用户在「模型与
/// 配置」里找不到可编辑的 deepseek 项，搜索链里同样没有 deepseek。
///
/// 解析失败时原样返回 `None`：启动的严格解析随后会给出明确报错，迁移不在中间
/// 半改文本。`web_search` 子表只补不删：显式 `order` 必须覆盖所有已配置子表
/// （启动校验），所以补 order 项与补 `[web_search.deepseek]` 子表要么同时做、
/// 要么都不做；子表默认停用，占位 key 只为通过启动校验。
pub fn ensure_default_deepseek_config(text: &str) -> Option<(String, Vec<&'static str>)> {
    let mut keys = Vec::new();
    let mut current = match rclaw_store::toml_file::ensure_provider_entry_in_text(
        text,
        &DEFAULT_DEEPSEEK_ENTRY,
        DEFAULT_DEEPSEEK_TABLE_PREFIX,
    ) {
        Ok(Some(next)) => {
            keys.push("llm.providers.deepseek");
            next
        }
        Ok(None) => text.to_string(),
        Err(_) => return None,
    };
    if let Some(next) = ensure_web_search_deepseek_in_text(&current) {
        keys.push("web_search.deepseek");
        current = next;
    }
    if keys.is_empty() {
        None
    } else {
        // toml_edit 渲染统一用 LF；原文件是 CRLF 时把迁移输出还原为 CRLF，
        // 不让一次迁移把整份配置的换行风格改掉（防御性检查：输出若已含 CR
        // 说明渲染保留了原样，不再转换以免 \r\r\n）。
        let out = if text.contains("\r\n") && !current.contains('\r') {
            current.replace('\n', "\r\n")
        } else {
            current
        };
        Some((out, keys))
    }
}

/// 启动迁移：把全部默认付费 provider 条目（DeepSeek / 千问 / Kimi / 混元）与
/// `[web_search]` 的 deepseek 项补进配置文本。幂等（已有同名 provider 时不重复
/// 写），注释与键序保真。返回 `(迁移后文本, 本次补齐的键)`；无需迁移时返回
/// `None`；解析失败时原样返回 `None`（启动的严格解析随后给出明确报错）。
///
/// 与 [`ensure_default_deepseek_config`] 同语义，但覆盖全部内置 provider：用户
/// 升级到带三家新 provider 的版本后，`rclaw.toml` 里会自动出现 api_key 留空的
/// 条目，「配置」面板里填上 key 即可在会话页选择对应模型。
pub fn ensure_default_providers_config(text: &str) -> Option<(String, Vec<&'static str>)> {
    let mut keys: Vec<&'static str> = Vec::new();
    let mut current = text.to_string();
    for (entry, prefix, key) in DEFAULT_PROVIDER_SEEDS {
        match rclaw_store::toml_file::ensure_provider_entry_in_text(&current, entry, prefix) {
            Ok(Some(next)) => {
                current = next;
                keys.push(key);
            }
            Ok(None) => {}
            Err(_) => return None,
        }
    }
    if let Some(next) = ensure_web_search_deepseek_in_text(&current) {
        keys.push("web_search.deepseek");
        current = next;
    }
    if keys.is_empty() {
        None
    } else {
        // CRLF 还原（同 ensure_default_deepseek_config 的防御性检查）。
        let out = if text.contains("\r\n") && !current.contains('\r') {
            current.replace('\n', "\r\n")
        } else {
            current
        };
        Some((out, keys))
    }
}

/// 把 `[web_search]` 的 deepseek 项补进文本：显式 `order` 缺 deepseek（按
/// `BackendId::parse` 判定，大小写/下划线变体不产生重复项）时插入 order 项
/// （canonical 顺序 deepseek 在 zhipu 之前），子表缺失时补一个停用的
/// `[web_search.deepseek]`。`[web_search]` 段（常规表或内联表）缺失、order 缺失
/// /为空时不做任何事（order 空时启动按已配置子表派生顺序，无需显式列表）。
fn ensure_web_search_deepseek_in_text(text: &str) -> Option<String> {
    let mut doc = text.parse::<toml_edit::DocumentMut>().ok()?;
    let changed = match doc.get_mut("web_search")? {
        toml_edit::Item::Table(web) => ensure_web_search_deepseek_in_table(web),
        toml_edit::Item::Value(toml_edit::Value::InlineTable(web)) => {
            ensure_web_search_deepseek_in_inline(web)
        }
        _ => false,
    };
    changed.then(|| doc.to_string())
}

/// order 数组里解析为 `BackendId` 的项（无法解析的项保持跳过；启动校验会报它们）。
fn order_ids(array: &toml_edit::Array) -> Vec<rclaw_tools::BackendId> {
    array
        .iter()
        .filter_map(|value| {
            value
                .as_str()
                .and_then(|s| s.parse::<rclaw_tools::BackendId>().ok())
        })
        .collect()
}

/// 第一个解析为 `targets` 中任一 id 的元素下标（插入锚点）。
fn order_anchor(array: &toml_edit::Array, targets: &[rclaw_tools::BackendId]) -> Option<usize> {
    array.iter().position(|value| {
        value
            .as_str()
            .and_then(|s| s.parse::<rclaw_tools::BackendId>().ok())
            .is_some_and(|id| targets.contains(&id))
    })
}

/// 常规表形态的迁移；返回是否发生改写。
fn ensure_web_search_deepseek_in_table(web: &mut toml_edit::Table) -> bool {
    let Some(order) = web.get("order").and_then(|item| item.as_array()) else {
        return false;
    };
    let ids = order_ids(order);
    if ids.is_empty() {
        return false;
    }
    let has_deepseek = ids.contains(&rclaw_tools::BackendId::DeepSeek);
    let sub_missing = !web.contains_key("deepseek");
    if has_deepseek && !sub_missing {
        return false;
    }
    if sub_missing {
        let mut sub = toml_edit::Table::new();
        sub.set_implicit(false);
        sub.insert("enabled", toml_edit::value(false));
        sub.insert("api_key", toml_edit::value("your-deepseek-api-key"));
        sub.decor_mut().set_prefix(
            "# DeepSeek Search / Fetch，与对话 API 共用同一把 key（迁移自动补齐，默认停用）；\n\
             # 填入真实 key 后可把 enabled 改为 true 或用 /search en deepseek 启用\n",
        );
        web.insert("deepseek", toml_edit::Item::Table(sub));
    }
    if !has_deepseek {
        let array = web
            .get_mut("order")
            .and_then(|item| item.as_array_mut())
            .expect("上面刚确认过是数组");
        insert_deepseek_into_order(array);
    }
    true
}

/// 内联表形态（`web_search = { … }`）的迁移；返回是否发生改写。内联值不能带
/// 注释装饰，子表只写真实键。
fn ensure_web_search_deepseek_in_inline(web: &mut toml_edit::InlineTable) -> bool {
    let has_deepseek = {
        let Some(order) = web.get("order").and_then(|value| value.as_array()) else {
            return false;
        };
        let ids = order_ids(order);
        if ids.is_empty() {
            return false;
        }
        ids.contains(&rclaw_tools::BackendId::DeepSeek)
    };
    let sub_missing = web.get("deepseek").is_none();
    if has_deepseek && !sub_missing {
        return false;
    }
    if sub_missing {
        let mut sub = toml_edit::InlineTable::new();
        sub.insert("enabled", toml_edit::Value::from(false));
        sub.insert("api_key", toml_edit::Value::from("your-deepseek-api-key"));
        web.insert("deepseek", toml_edit::Value::InlineTable(sub));
    }
    if !has_deepseek {
        let array = web
            .get_mut("order")
            .and_then(|value| value.as_array_mut())
            .expect("上面刚确认过是数组");
        insert_deepseek_into_order(array);
    }
    true
}

/// 把 "deepseek" 插进 order 数组：第一个 zhipu 之前；没有 zhipu 时第一个
/// doubao-global 之前；再没有就追加到末位。
fn insert_deepseek_into_order(array: &mut toml_edit::Array) {
    let anchor = order_anchor(array, &[rclaw_tools::BackendId::Zhipu])
        .or_else(|| order_anchor(array, &[rclaw_tools::BackendId::DoubaoGlobal]));
    match anchor {
        Some(index) => {
            // toml_edit 把行尾注释挂在**后一个值**的 prefix 里（`"a", # 注释\n  "b"`
            // 中 `# 注释\n  ` 属于 `"b"`）。锚点 prefix 的第一行若是上一值的行尾
            // 注释：注释让给新值（渲染在原注释行、新值独占下一行），锚点保留自己
            // 的独立说明行与缩进——独立说明（`# Zhipu only` 整行）不挪到新值上方。
            let anchor_prefix = array
                .get(index)
                .and_then(|value| value.decor().prefix().and_then(|p| p.as_str()))
                .map(str::to_string);
            let mut value = toml_edit::Value::from("deepseek");
            match anchor_prefix.as_deref().and_then(|p| p.find('\n')) {
                Some(first_newline) => {
                    let (trailing_line, rest) =
                        anchor_prefix.as_deref().unwrap().split_at(first_newline);
                    let indent = rest.rfind('\n').map_or("  ", |pos| &rest[pos + 1..]);
                    if trailing_line.contains('#') {
                        value
                            .decor_mut()
                            .set_prefix(format!("{trailing_line}\n{indent}"));
                        array
                            .get_mut(index)
                            .expect("锚点刚读过")
                            .decor_mut()
                            .set_prefix(rest.to_string());
                    } else {
                        // 第一行不是注释（锚点自己的独立说明行在 rest 里）：新值只
                        // 取「换行 + 缩进」独占一行，锚点装饰原样保留。
                        value.decor_mut().set_prefix(format!("\n{indent}"));
                    }
                    array.insert(index, value);
                }
                // 单行数组（值前缀是空格、无换行）：默认插入即可。
                _ => array.insert(index, value),
            }
        }
        None => {
            // 追加到末位。装饰载体二选一（逗号由 toml_edit 结构性重排，decor 里
            // 永远不含逗号）：无尾逗号时全部挂在末值 suffix；有尾逗号时在数组
            // trailing。整体让给新值做 prefix（行尾注释保持在原值那一行、独立说明
            // 保持在 deepseek 之前、闭括号缩进不丢），trailing 只补闭括号前的换行。
            let mut value = toml_edit::Value::from("deepseek");
            let last_index = array.len().saturating_sub(1);
            let value_indent = array
                .get(last_index)
                .and_then(|v| v.decor().prefix().and_then(|p| p.as_str()))
                .and_then(|p| p.rfind('\n').map(|pos| p[pos + 1..].to_string()))
                .unwrap_or_else(|| "  ".to_string());
            let last_suffix = array
                .get(last_index)
                .and_then(|v| v.decor().suffix().and_then(|p| p.as_str()))
                .unwrap_or("")
                .to_string();
            let old_trailing = array.trailing().as_str().unwrap_or("").to_string();
            let suffix_decorated = last_suffix.contains('\n') || last_suffix.contains('#');
            let trailing_decorated = old_trailing.contains('\n') || old_trailing.contains('#');
            if suffix_decorated {
                // suffix = 「行尾注释 / 独立说明 + 换行 + 闭括号前缩进」，整体让给
                // 新值做 prefix（注释渲染在结构逗号之后、仍标注原值那一行；独立说明
                // 保持在 deepseek 之前），suffix 清空。trailing 首行若是行尾注释
                // （逗号另起一行的形态）也一并进 prefix，其余（闭括号缩进）留 trailing。
                let (head, tail) = match last_suffix.rfind('\n') {
                    Some(pos) => (&last_suffix[..pos], Some(last_suffix[pos..].to_string())),
                    None => (last_suffix.as_str(), None),
                };
                let (trailing_first, trailing_rest) = match old_trailing.find('\n') {
                    Some(pos) => (
                        Some(old_trailing[..pos].to_string()),
                        Some(old_trailing[pos..].to_string()),
                    ),
                    None => (None, Some(old_trailing.clone())),
                };
                let mut prefix = String::new();
                if !head.is_empty() {
                    prefix.push_str(head);
                }
                if let Some(comment) = &trailing_first {
                    if comment.contains('#') {
                        // 两段注释之间保留换行边界（各自一整行，不拼成一行）；
                        // 行首缩进随换行丢弃，注释顶格。
                        prefix.push('\n');
                        prefix.push_str(comment.trim_start());
                    }
                }
                prefix.push('\n');
                prefix.push_str(&value_indent);
                value.decor_mut().set_prefix(prefix);
                array
                    .get_mut(last_index)
                    .expect("末值刚读过")
                    .decor_mut()
                    .set_suffix("");
                // trailing：注释已挪走时用它的剩余部分；原 trailing 无注释（逗号另起
                // 一行的闭括号换行）时原样保留；否则用 suffix 的闭括号缩进，再没有
                // 就补一个裸换行。
                let new_trailing = match (&trailing_first, &trailing_rest) {
                    (Some(first), Some(rest)) if first.contains('#') => rest.clone(),
                    _ if !old_trailing.is_empty() => old_trailing.clone(),
                    _ => tail.unwrap_or_else(|| "\n".to_string()),
                };
                array.set_trailing(new_trailing);
            } else if trailing_decorated {
                let (first_line, rest) = match old_trailing.find('\n') {
                    Some(pos) => (
                        old_trailing[..pos].to_string(),
                        old_trailing[pos..].to_string(),
                    ),
                    None => (old_trailing.clone(), String::new()),
                };
                if first_line.contains('#') {
                    value
                        .decor_mut()
                        .set_prefix(format!("{first_line}\n{value_indent}"));
                } else {
                    value.decor_mut().set_prefix(format!("\n{value_indent}"));
                }
                array.set_trailing(rest);
            }
            array.push(value);
        }
    }
}

fn parse_config_text(text: &str) -> std::result::Result<Config, toml::de::Error> {
    let normalized = normalize_windows_path_basic_strings(text);
    let (stripped, removed) = strip_removed_legacy_sections(&normalized);
    if !removed.is_empty() {
        tracing::warn!(
            keys = %removed.join(", "),
            "rclaw.toml 含已退役的配置节，解析时忽略（现存键的拼写错误防护不受影响）"
        );
    }
    toml::from_str(&stripped)
}

/// provider 名称（trim 后）必须唯一：模型切换读路径按 trim 名匹配，写路径也按
/// trim 名定位；重名会让“校验 A、写回 B”发生。加载、面板保存、导入共用这一条。
fn validate_provider_names_unique(cfg: &Config) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for provider in &cfg.llm.providers {
        let name = provider.name.trim();
        if name.is_empty() {
            anyhow::bail!("[[llm.providers]] 存在 name 为空的条目");
        }
        if !seen.insert(name.to_string()) {
            anyhow::bail!("[[llm.providers]] provider 名称重复（trim 后）：{name}");
        }
    }
    Ok(())
}

/// 输出上限必须小于模型窗口：`context_length` 是含提示词的总窗口，输出顶满窗口的
/// 配置请求本身无法完成——压缩预算再高也避免不了远端拒绝。`context_length` = 0
/// （未声明）无法判断，跳过。
fn check_output_window(name: &str, context_length: usize, max_tokens: u32) -> Result<()> {
    if context_length == 0 {
        return Ok(());
    }
    if max_tokens as usize >= context_length {
        anyhow::bail!(
            "provider '{name}' 配置非法：max_tokens ({max_tokens}) 必须小于 context_length ({context_length})——\
             context_length 是含提示词的总窗口，输出顶满窗口的请求无法完成；\
             请调小该 provider 的 max_tokens（未显式配置时继承 [llm].max_tokens）或调大 context_length"
        );
    }
    Ok(())
}

/// 启动装配与面板保存（`finish_load` / `parse_str`）的窗口校验：只查**启动时真正
/// 装配的两个条目**——主 provider 与评审 provider。备用条目的同类问题不该拦住整个
/// 应用；它被启用（构造 provider，见 `build_provider_config_inner`）或在面板里被设为
/// 主 / 评审 provider 时再由同一规则报错。
fn validate_provider_output_window(cfg: &Config) -> Result<()> {
    let mut names = vec![cfg.effective_provider_name().trim().to_string()];
    names.extend(cfg.effective_review_provider().map(str::to_string));
    for name in &names {
        if let Some(provider) = cfg
            .llm
            .providers
            .iter()
            .find(|provider| provider.name.trim() == name)
        {
            check_output_window(
                name,
                provider.context_length,
                provider.max_tokens.unwrap_or(cfg.llm.max_tokens),
            )?;
        }
    }
    Ok(())
}

/// 把诊断文本里的双引号字面量整体替换为 `"…"`。
///
/// Serde 的「invalid type: string \"sk-...\", expected ...」会把字段原值带进错误；
/// 字段名/枚举值是单引号或反引号，不受影响。TOML 源码片段另由调用方剔除。
pub fn redact_toml_diagnostic(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '"' {
            out.push(ch);
            continue;
        }
        out.push('"');
        out.push('…');
        out.push('"');
        let mut escaped = false;
        for next in chars.by_ref() {
            if escaped {
                escaped = false;
                continue;
            }
            match next {
                '\\' => escaped = true,
                '"' => break,
                _ => {}
            }
        }
    }
    redact_backtick_numbers(&out)
}

/// 反引号里若是纯数字（无引号凭据漏写引号时 Serde 的原值形态），替换为 `…`；
/// 字段名/类型名（`api_key` / `string`）保持可读。
fn redact_backtick_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '`' {
            out.push(ch);
            continue;
        }
        let mut inner = String::new();
        let mut closed = false;
        for next in chars.by_ref() {
            if next == '`' {
                closed = true;
                break;
            }
            inner.push(next);
        }
        let numeric = !inner.is_empty()
            && inner
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+'));
        if closed && numeric {
            out.push_str("`…`");
        } else {
            out.push('`');
            out.push_str(&inner);
            if closed {
                out.push('`');
            }
        }
    }
    out
}

/// TOML 解析错误的可展示摘要：保留位置与错误消息，去掉含源码行的片段（可能带 key）。
fn toml_error_summary(error: &toml::de::Error) -> String {
    let mut parts = Vec::new();
    for line in error.to_string().lines() {
        let trimmed = line.trim();
        // 源码片段行形如 `  |` / `2 | key = "..."` / `  | ^^^`。
        if trimmed.starts_with('|') {
            continue;
        }
        if let Some((before, _)) = trimmed.split_once('|') {
            if before.trim().parse::<usize>().is_ok() {
                continue;
            }
        }
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }
    if parts.is_empty() {
        "语法错误".to_string()
    } else {
        redact_toml_diagnostic(&parts.join("; "))
    }
}

fn normalize_windows_path_basic_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < text.len() {
        let rest = &text[i..];
        if let Some(stripped) = rest.strip_prefix("'''") {
            let end = stripped.find("'''").map(|pos| i + 3 + pos + 3);
            let next = end.unwrap_or(text.len());
            out.push_str(&text[i..next]);
            i = next;
            continue;
        }
        if rest.starts_with('"') {
            if let Some(stripped) = rest.strip_prefix("\"\"\"") {
                let end = stripped.find("\"\"\"").map(|pos| i + 3 + pos + 3);
                let next = end.unwrap_or(text.len());
                out.push_str(&text[i..next]);
                i = next;
                continue;
            }

            let content_start = i + 1;
            let mut j = content_start;
            while j < text.len() {
                let ch = text[j..].chars().next().expect("valid char boundary");
                if ch == '"' {
                    let slashes = preceding_backslashes(text, j);
                    let raw_windows_path_end = slashes % 2 == 1
                        && looks_like_windows_path_literal(&text[content_start..j])
                        && is_value_terminator_after_quote(text, j + 1);
                    if slashes.is_multiple_of(2) || raw_windows_path_end {
                        break;
                    }
                }
                j += ch.len_utf8();
            }

            if j >= text.len() {
                out.push_str(&text[i..]);
                break;
            }

            let content = &text[content_start..j];
            out.push('"');
            if looks_like_windows_path_literal(content) {
                out.push_str(&escape_windows_path_backslashes(content));
            } else {
                out.push_str(content);
            }
            out.push('"');
            i = j + 1;
            continue;
        }
        if let Some(stripped) = rest.strip_prefix('\'') {
            let end = stripped.find('\'').map(|pos| i + 1 + pos + 1);
            let next = end.unwrap_or(text.len());
            out.push_str(&text[i..next]);
            i = next;
            continue;
        }
        if rest.starts_with('#') {
            let end = rest.find('\n').map(|pos| i + pos + 1).unwrap_or(text.len());
            out.push_str(&text[i..end]);
            i = end;
            continue;
        }

        let ch = rest.chars().next().expect("valid char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn looks_like_windows_path_literal(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes
        .windows(3)
        .any(|w| w[0].is_ascii_alphabetic() && w[1] == b':' && w[2] == b'\\')
        || bytes.iter().take_while(|&&b| b == b'\\').count() >= 2
}

fn escape_windows_path_backslashes(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'\\' {
            let ch = s[i..].chars().next().expect("valid char boundary");
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        let start = i;
        while i < bytes.len() && bytes[i] == b'\\' {
            i += 1;
        }
        let run = i - start;
        let next = bytes.get(i).copied();
        let leading_raw_unc = start == 0 && run == 2 && next.is_some();
        let escaped_quote = next == Some(b'"') && run % 2 == 1;
        let target_run = if escaped_quote {
            run
        } else if leading_raw_unc || run % 2 == 1 {
            run + 1
        } else {
            run
        };
        out.extend(std::iter::repeat_n('\\', target_run));
    }

    out
}

fn preceding_backslashes(s: &str, quote_idx: usize) -> usize {
    s.as_bytes()[..quote_idx]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count()
}

fn is_value_terminator_after_quote(s: &str, quote_end: usize) -> bool {
    let rest = &s[quote_end..];
    let rest = rest.trim_start_matches([' ', '\t']);
    rest.is_empty()
        || rest.starts_with('\n')
        || rest.starts_with('\r')
        || rest.starts_with('#')
        || rest.starts_with(',')
        || rest.starts_with(']')
        || rest.starts_with('}')
}

/// 模型选择器 profile 对 provider 条目的整组覆盖（值来自受控白名单常量）。
/// 一个 provider 条目的 thinking / reasoning_effort 原始值 → 规范化值（构造期与
/// 面板保存共用）：识别值域、按能力族 + 模型约束（含 glm-5.3-flash 强制开启）。
fn entry_thinking_values(
    name: &str,
    flavor: ProviderFlavor,
    default_model: &str,
    entry: &ProviderEntry,
) -> Result<(Option<bool>, Option<String>)> {
    let thinking = match entry.thinking.as_deref().map(str::trim) {
        None | Some("") | Some("auto") => None,
        Some("enabled") => Some(true),
        Some("disabled") => {
            if flavor == ProviderFlavor::Zhipu
                && default_model.eq_ignore_ascii_case("glm-5.3-flash")
            {
                anyhow::bail!(
                    "provider '{}' 配置非法：glm-5.3-flash 官方强制开启思考，不能设置 thinking=\"disabled\"",
                    name
                );
            }
            Some(false)
        }
        Some(other) => {
            anyhow::bail!(
                "provider '{}' thinking 值 '{}' 不识别（支持 auto / enabled / disabled）",
                name,
                other
            );
        }
    };
    let reasoning_effort = entry
        .reasoning_effort
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase());
    Ok((thinking, reasoning_effort))
}

/// 互斥与能力族值域校验（构造期与面板保存共用）：关闭思考时不能带档位；档位必须
/// 在该能力族/模型支持的值域内。
fn check_thinking_effort(
    name: &str,
    flavor: ProviderFlavor,
    default_model: &str,
    thinking: Option<bool>,
    reasoning_effort: Option<&str>,
) -> Result<()> {
    // 关闭思考与档位互斥：`thinking` 会覆盖 `reasoning_effort`，两者同时配置时
    // 语义含糊（用户以为关了、服务端仍按 effort 思考），启动期直接拒绝。
    if thinking == Some(false) && reasoning_effort.is_some() {
        anyhow::bail!(
            "provider '{}' 配置非法：thinking=\"disabled\" 时不能同时设置 reasoning_effort",
            name
        );
    }
    // Kimi K3 系列思考常开：不提供关闭开关（K2.x 才有 thinking 对象开关）。
    // 放在这里（而不是仅在 entry_thinking_values）才能覆盖 profile 整组覆盖路径，
    // 与 rclaw_llm::validate_provider_config 同口径（2026-12-16 dsh r4 P2）。
    if thinking == Some(false)
        && flavor == ProviderFlavor::Moonshot
        && is_kimi_k3_model(default_model)
    {
        anyhow::bail!(
            "provider '{}' 配置非法：{} 官方思考常开，不能设置 thinking=\"disabled\"",
            name,
            default_model
        );
    }
    // 旧千问模型（qwen-vl / qwen-plus 等非 qwen3+/qwen4 系）不认 enable_thinking：
    // 配置层拒绝显式 thinking，与选项 / wire 注入同一份模型判定（dsh r3 P2）。
    if flavor == ProviderFlavor::Qwen
        && !qwen_supports_enable_thinking(default_model)
        && thinking.is_some()
    {
        anyhow::bail!(
            "provider '{}' 配置非法：{} 不支持 enable_thinking 思考开关，不能设置 thinking",
            name,
            default_model
        );
    }
    // 旧 Moonshot 模型（moonshot-v1-* / kimi-for-coding 等非 K3/K2.x）不认
    // thinking 对象开关：配置层拒绝显式 thinking，与选项/wire 门控同一判定
    //（dsh r9 P2）。
    if flavor == ProviderFlavor::Moonshot
        && !is_kimi_k3_model(default_model)
        && !is_kimi_k2_model(default_model)
        && thinking.is_some()
    {
        anyhow::bail!(
            "provider '{}' 配置非法：{} 不支持 thinking 思考开关，不能设置 thinking",
            name,
            default_model
        );
    }
    if let Some(effort) = reasoning_effort {
        let allowed = match flavor {
            // DeepSeek 官方只确认 none/low/high/max 四项；minimal/medium/xhigh
            // 会被映射或拒绝，不能作为配置值透传。
            ProviderFlavor::DeepSeek => matches!(effort, "none" | "low" | "high" | "max"),
            ProviderFlavor::Zhipu
                if default_model.eq_ignore_ascii_case("glm-5.3-flash")
                    || default_model.eq_ignore_ascii_case("glm-5.4") =>
            {
                matches!(effort, "low" | "high" | "max")
            }
            // 千问 qwen4 / qwen3.8：档位直传（low/medium/xhigh）。
            ProviderFlavor::Qwen if is_qwen_effort_model(default_model) => {
                matches!(effort, "low" | "medium" | "xhigh")
            }
            // 其余千问模型只有 enable_thinking 开关、没有档位。
            ProviderFlavor::Qwen => false,
            // Kimi K3：low/high/max；K2.x 只有开关、没有档位。
            ProviderFlavor::Moonshot if is_kimi_k3_model(default_model) => {
                matches!(effort, "low" | "high" | "max")
            }
            ProviderFlavor::Moonshot => false,
            // 腾讯混元 hy4 系列（含 hy4-flash）：官方只收 high / no_think；配置层
            // 保留 none（关闭）与历史 low（wire 映射 high）兼容旧配置；hy3 等开关型
            // 没有档位。
            ProviderFlavor::Hunyuan if is_hunyuan_effort_model(default_model) => {
                matches!(effort, "none" | "low" | "high")
            }
            ProviderFlavor::Hunyuan => false,
            // 其它兼容端点：不代替远端做值域判断，透传。
            _ => true,
        };
        if !allowed {
            anyhow::bail!(
                "provider '{}' reasoning_effort 值 '{}' 超出模型 '{}' 的支持范围",
                name,
                effort,
                default_model
            );
        }
    }
    Ok(())
}

pub struct ProviderProfileParams<'a> {
    pub model: &'a str,
    pub media_wire: &'a str,
    pub thinking: &'a str,
    pub reasoning_effort: &'a str,
    pub reasoning_field: &'a str,
    pub max_tokens_key: &'a str,
    pub max_tokens: u32,
}

impl Config {
    fn validate_skill_curator(&self) -> Result<()> {
        if self.agent.skill_archive_after_days < self.agent.skill_stale_after_days {
            anyhow::bail!(
                "[agent] skill_archive_after_days ({}) must be >= skill_stale_after_days ({})",
                self.agent.skill_archive_after_days,
                self.agent.skill_stale_after_days
            );
        }
        Ok(())
    }

    /// 面板保存用：技能 curator 两个阈值的先后约束（与启动期同一条校验）。本批
    /// 编辑触及这两个键之一时由面板调用，无关编辑不追咎既有问题。
    pub fn check_skill_curator(&self) -> Result<()> {
        self.validate_skill_curator()
    }

    /// `[sync]` 段的取值校验：拼错的存储类型、同步范围、通道名在启动期（和面板保存前）就
    /// 报出来，而不是让同步悄悄不工作。
    fn validate_sync(&self) -> Result<()> {
        self.sync
            .validate()
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

    /// 从 `rclaw.toml`（若存在）加载配置。CLI 启动装配入口：迁移 CAS 写盘前先做
    /// 与装配期一致的 web_search 语义校验（与桌面 [`Self::load_from_dir_for_startup`]
    /// 同一防线——校验失败保持文件原样，不让迁移先改写、装配期才报错）。
    pub fn load() -> Result<Self> {
        Self::load_from_dir_for_startup(std::path::Path::new("."))
    }

    /// 解析一段 TOML 文本为配置（桌面配置面板保存前的校验用；不做缺省 provider
    /// 注入与文件 IO，只做与加载一致的语法/结构校验）。
    ///
    /// 窗口语义校验（输出上限 < 模型窗口）不在这里做：无关编辑（如改日志级别）
    /// 不该被既有 provider 的窗口问题拦截。窗口问题由两层兜住——启动迁移当场
    /// 修复旧版隐式兜底形态；真正构造 provider 时（启动装配 / 面板保存触及 llm
    /// 后的可构造性校验）按同一规则报错。
    pub fn parse_str(text: &str) -> Result<Self> {
        let cfg = parse_config_text(text)
            .map_err(|error| anyhow::anyhow!("配置解析失败: {}", toml_error_summary(&error)))?;
        validate_provider_names_unique(&cfg)?;
        cfg.validate_effective_provider()?;
        cfg.validate_sync().context("配置解析失败")?;
        Ok(cfg)
    }

    /// 从指定目录的 `rclaw.toml` 加载配置。
    ///
    /// 桌面版（rclaw-desktop）从用户数据目录（Windows `%APPDATA%\rclaw`）读取，
    /// 与进程 CWD 解耦——双击 exe 启动时工作目录不可依赖。文件缺失时与
    /// [`Self::load`] 一致：返回编译期默认（含默认 DeepSeek provider 占位）。
    ///
    /// 只做解析 + 收尾校验（web_search 的语义校验在装配期做）：运行中的读取入口
    /// （同步设置热重载等）不能用装配期校验拦自己——面板可以保存一份「语法合法但
    /// web_search 尚未装配通过」的配置，这份配置要能被读到以便修好它。
    ///
    /// **注意**：本入口会做启动迁移的 CAS 写盘。同步设置热重载等「只想知道磁盘上
    /// 现在是什么」的运行中读取请改用 [`Self::load_from_dir_readonly`]，避免触发
    /// 第二次迁移写盘。
    pub fn load_from_dir(dir: &std::path::Path) -> Result<Self> {
        Self::load_from_dir_impl(dir, false)
    }

    /// [`Self::load_from_dir`] 的只读变体：解析 + 校验，**绝不写盘、不做启动迁移**。
    /// 校验范围与引擎读盘路径（`parse_str`）一致——不含窗口语义校验，运行中只想读
    /// 当前磁盘配置的入口（同步热重载等）不会被旧版隐式兜底形态拦住；空白文件按
    /// 「无配置」返回默认值。
    pub fn load_from_dir_readonly(dir: &std::path::Path) -> Result<Self> {
        let path = dir.join("rclaw.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) if text.trim().is_empty() => {
                return Self::finish_load(Config::default());
            }
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Self::finish_load(Config::default());
            }
            Err(error) => {
                return Err(anyhow::anyhow!("读取 {} 失败: {error}", path.display()));
            }
        };
        let cfg = parse_config_text(&text).map_err(|error| {
            anyhow::anyhow!(
                "解析 {} 失败: {}",
                path.display(),
                toml_error_summary(&error)
            )
        })?;
        validate_provider_names_unique(&cfg)?;
        cfg.validate_effective_provider()?;
        cfg.validate_sync().context("配置解析失败")?;
        Ok(cfg)
    }

    /// 启动装配路径（桌面 agent 启动 / APK 装配）：在迁移 CAS 写盘**之前**先做与
    /// 装配期一致的 web_search 语义校验——迁移结果或配置本身不合法时保持文件
    /// 原样、报错指向真实原因，而不是先改写文件、装配期才报错。
    pub fn load_from_dir_for_startup(dir: &std::path::Path) -> Result<Self> {
        Self::load_from_dir_impl(dir, true)
    }

    fn load_from_dir_impl(dir: &std::path::Path, validate_web_search: bool) -> Result<Self> {
        let path = dir.join("rclaw.toml");
        let mut text = match std::fs::read_to_string(&path) {
            Ok(text) if text.trim().is_empty() => {
                if validate_web_search {
                    // 启动装配入口：空白可能是编辑器正截断改写（截断到落盘之间被我们
                    // 读到）。以空白为基线做启动迁移（CAS 会成功），会把编辑器随后
                    // 写回的内容挤掉——直接中止，让用户重试。
                    return Err(anyhow::anyhow!(
                        "rclaw.toml 存在但为空白（{}），疑似正被其它程序改写；为避免覆盖它的后续内容，本次启动中止",
                        path.display()
                    ));
                }
                // 运行中的读取入口：空白文件按「无配置」处理（与 v2.8.46 一致），
                // 返回编译期默认且不做迁移写盘。
                return Self::finish_load(Config::default());
            }
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Self::finish_load(Config::default());
            }
            Err(error) => {
                return Err(anyhow::anyhow!("读取 {} 失败: {error}", path.display()));
            }
        };
        // 遗留节清理 + 默认 provider 条目迁移都是「读取 → 改写 → 校验 → CAS 写回」：CAS
        // 冲突说明文件在读取后被另一进程改过，必须重新读取再用最终快照构建运行态，
        // 不能拿旧配置启动。两项改写合并为一次写回，减少竞态窗口；改写规则与 APK
        // 宿主共用 `prepare_config_startup_writes`（归一化 → 剥离 → 迁移）。
        // 顺序上先按改写后的文本完成解析与收尾校验、再写盘：改写结果本身不合法
        // （如存在未识别的顶层键）时保持文件原样，让启动报错指向真实原因。
        for _ in 0..3 {
            let (final_text, changed_keys) = prepare_config_startup_writes(&text);
            let cfg = toml::from_str(&final_text).map_err(|error| {
                anyhow::anyhow!(
                    "解析 {} 失败: {}",
                    path.display(),
                    toml_error_summary(&error)
                )
            })?;
            let cfg = Self::finish_load(cfg)?;
            // 启动装配路径：与装配期（bootstrap）同一语义校验提前到写盘前，不合法时
            // 保持文件原样（运行中读取入口不做这一步，见 [`Self::load_from_dir`]）。
            if validate_web_search {
                cfg.web_search_runtime_config()
                    .map_err(|error| anyhow::anyhow!("web_search 配置非法: {error:#}"))?;
            }
            if !changed_keys.is_empty() {
                // 原子写 + CAS：截断窗口内被杀会让整份 rclaw.toml（含 API key）归零。
                match rclaw_store::RclawToml::new(&path)
                    .write_text_expecting(&final_text, Some(&text))
                {
                    Ok(()) => tracing::info!(
                        keys = %changed_keys.join(", "),
                        path = %path.display(),
                        "已从 rclaw.toml 物理移除已退役配置节并/或补齐默认 provider 条目（含路径归一化写回）"
                    ),
                    Err(error) if rclaw_store::toml_file::is_cas_conflict(&error) => {
                        tracing::warn!(
                            keys = %changed_keys.join(", "),
                            %error,
                            "rclaw.toml 在启动读取期间被修改，重新读取后重试"
                        );
                        text = std::fs::read_to_string(&path).map_err(|error| {
                            anyhow::anyhow!("重新读取 {} 失败: {error}", path.display())
                        })?;
                        // 冲突重读到空白：编辑器可能正截断文件、还握着旧句柄准备写回。
                        // 启动入口此刻基于空白文本补默认配置再原子替换，会把对方随后
                        // 写回的内容挤掉——直接中止；普通读取入口按「无配置」返回默认
                        // （与首次读取同一分级）。
                        if text.trim().is_empty() {
                            if validate_web_search {
                                return Err(anyhow::anyhow!(
                                    "rclaw.toml 在启动读取期间被清空，本次启动中止"
                                ));
                            }
                            return Self::finish_load(Config::default());
                        }
                        continue;
                    }
                    Err(error) => {
                        // 写失败不等于快照仍有效：文件读不出或已被改写时中止，
                        // 不能用旧文本完成启动。
                        match std::fs::read_to_string(&path) {
                            Ok(current) if current == text => tracing::warn!(
                                keys = %changed_keys.join(", "),
                                %error,
                                "rclaw.toml 启动改写失败（内容未变，按本次迁移结果加载）"
                            ),
                            _ => {
                                return Err(anyhow::anyhow!(
                                    "rclaw.toml 在启动读取期间变得不可读或已被修改，本次启动中止"
                                ));
                            }
                        }
                    }
                }
            }
            return Ok(cfg);
        }
        Err(anyhow::anyhow!(
            "rclaw.toml 在启动读取期间被反复修改，遗留节清理无法取得稳定快照，本次启动中止"
        ))
    }

    /// 解析一段完整的 `rclaw.toml` 文本为配置，不触碰文件系统。
    ///
    /// 与 [`Self::load_from_dir`] 走同一条收尾路径（缺省 provider 注入 + 校验），
    /// 供 Android APK 等嵌入宿主使用：宿主自行决定配置文本从哪里来（app 私有
    /// 目录 / 向导写入），但接受的键与校验规则与 CLI / 桌面版完全一致。
    pub fn from_toml(text: &str) -> Result<Self> {
        let cfg = parse_config_text(text).map_err(|error| {
            anyhow::anyhow!("解析 rclaw.toml 失败: {}", toml_error_summary(&error))
        })?;
        Self::finish_load(cfg)
    }

    /// 加载收尾：缺省 provider 注入 + 依赖交叉校验（`load_from_dir` / `from_toml` 共用）。
    fn finish_load(mut cfg: Self) -> Result<Self> {
        // 若配置里没有 providers，注入默认 DeepSeek（保证开箱可用；api_key 留空，
        // 由用户在 rclaw.toml 中填入）。参数与启动迁移写入文件的
        // [`DEFAULT_DEEPSEEK_ENTRY`] 同源：同一种「未配置」状态不能因文件是否存在
        // 而得到不同的默认模型。
        if cfg.llm.providers.is_empty() {
            cfg.llm.providers.push(ProviderEntry {
                name: "deepseek".into(),
                base_url: "https://api.deepseek.com/v1".into(),
                model: Some(DEFAULT_DEEPSEEK_ENTRY.model.into()),
                api_key: None,
                auth: "bearer".into(),
                reasoning_field: "reasoning_content".into(),
                max_tokens_key: "max_tokens".into(),
                supports_tool_choice: true,
                context_length: DEFAULT_DEEPSEEK_ENTRY.context_length,
                max_tokens: Some(DEFAULT_DEEPSEEK_ENTRY.max_tokens),
                thinking: Some(DEFAULT_DEEPSEEK_ENTRY.thinking.into()),
                reasoning_effort: Some(DEFAULT_DEEPSEEK_ENTRY.reasoning_effort.into()),
                media_wire: Some(DEFAULT_DEEPSEEK_ENTRY.media_wire.into()),
                flavor: Some(DEFAULT_DEEPSEEK_ENTRY.flavor.unwrap_or("deepseek").into()),
            });
        }

        validate_provider_names_unique(&cfg)?;
        validate_provider_output_window(&cfg)?;
        let effective = cfg.effective_provider_name().trim().to_string();
        cfg.llm.provider = effective;
        cfg.llm.review_provider = cfg.effective_review_provider().map(str::to_string);
        cfg.validate_effective_provider()?;

        cfg.validate_skill_curator()?;
        cfg.validate_sync()?;

        Ok(cfg)
    }

    /// 有效主 provider 名：显式值 trim 后非空则用之，否则回落到默认 DeepSeek。
    ///
    /// 启动反序列化对缺失键给默认值，但显式空白（`provider = ""`）不会走 serde
    /// default；统一在这里归一，保证启动、导入校验与热切换判定的是同一件事。
    pub fn effective_provider_name(&self) -> &str {
        let trimmed = self.llm.provider.trim();
        if trimmed.is_empty() {
            DEFAULT_PROVIDER_NAME
        } else {
            trimmed
        }
    }

    /// 有效评审 provider：空白/缺失视为未配置。
    pub fn effective_review_provider(&self) -> Option<&str> {
        self.llm
            .review_provider
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }

    /// 有效主 provider 必须存在（providers 为空时启动会注入默认 DeepSeek，放行）。
    pub fn validate_effective_provider(&self) -> Result<()> {
        let main = self.effective_provider_name();
        let review = self.effective_review_provider();
        if self.llm.providers.is_empty() {
            // 空列表启动时只会注入默认 DeepSeek；引用别的名字必然启动失败。
            if main != DEFAULT_PROVIDER_NAME {
                anyhow::bail!(
                    "[[llm.providers]] 为空时只能使用默认主 provider \"{DEFAULT_PROVIDER_NAME}\"（启动会注入），当前为 \"{main}\""
                );
            }
            if let Some(review) = review {
                if review != DEFAULT_PROVIDER_NAME {
                    anyhow::bail!(
                        "[[llm.providers]] 为空时 review_provider 只能是 \"{DEFAULT_PROVIDER_NAME}\" 或留空，当前为 \"{review}\""
                    );
                }
            }
            return Ok(());
        }
        if !self
            .llm
            .providers
            .iter()
            .any(|provider| provider.name.trim() == main)
        {
            anyhow::bail!(
                "[llm].provider = \"{main}\"（含缺省值）不在 [[llm.providers]] 的 name 列表里，启动会失败"
            );
        }
        if let Some(review) = review {
            if !self
                .llm
                .providers
                .iter()
                .any(|provider| provider.name.trim() == review)
            {
                anyhow::bail!(
                    "review_provider = \"{review}\"（trim 后）不在 [[llm.providers]] 的 name 列表里，启动会失败"
                );
            }
        }
        Ok(())
    }

    /// 当前选中 provider 的上下文窗口大小（token）。0 = 该 provider 未声明 `context_length`。
    ///
    /// 供 `rclaw_runtime::options::derive_compression_token_budgets` 派生压缩 token 阈值 /
    /// 尾窗预算。选中名为 [`LlmSection::provider`] 的条目。
    pub fn selected_context_length(&self) -> usize {
        self.llm
            .providers
            .iter()
            .find(|p| p.name.trim() == self.effective_provider_name())
            .map(|p| p.context_length)
            .unwrap_or(0)
    }

    /// 压缩预算派生用的输出上限：选中 provider 显式声明了 `max_tokens` 时用它，
    /// 否则回退全局 `[llm].max_tokens`——1M 窗口 + 128K 输出的小上下文 provider，
    /// 预算若按全局 4096 派生会在远端拒绝请求之后才触发压缩。
    pub fn selected_effective_max_tokens(&self) -> u32 {
        self.llm
            .providers
            .iter()
            .find(|p| p.name.trim() == self.effective_provider_name())
            .and_then(|p| p.max_tokens)
            .filter(|v| *v > 0)
            .unwrap_or(self.llm.max_tokens)
    }

    /// 由选中的 provider 条目 + env key 构造 `ProviderConfig`。
    pub fn build_provider_config(&self) -> Result<ProviderConfig> {
        self.build_provider_config_for(self.effective_provider_name())
    }

    /// 按名字构造 provider 配置（评审辅助 provider 复用同一校验路径）。
    /// 面板保存用：校验一个 provider 条目的思考设置（与构造期同一组规则，但不要求
    /// api_key 已填——默认 DeepSeek 条目在填 key 之前也要能编辑其它字段）。条目不存在
    /// 或模型/能力族无法判定时不做判断（其余校验各自负责）。
    pub fn validate_provider_thinking(&self, provider_name: &str) -> Result<()> {
        let Some(entry) = self
            .llm
            .providers
            .iter()
            .find(|p| p.name.trim() == provider_name.trim())
        else {
            return Ok(());
        };
        let name = entry.name.trim();
        // 与 build_provider_config_inner 同一来源：空白全局 model 视同未设置；
        // [llm].model 覆盖【选中】provider 的默认模型（见 rclaw.toml.example）。
        // 非选中条目先用自己的 model，条目缺 model 时才回退全局 model——旧配置
        // 的 review/备用条目靠全局兜底启动，不能因收窄全局覆盖而报「缺少 model」
        //（2026-12-16 dsh r2 P0）。
        let own_model = entry
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let global_model = self
            .llm
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let default_model = if name == self.effective_provider_name().trim() {
            global_model.or(own_model)
        } else {
            own_model.or(global_model)
        }
        .map(str::to_string)
        .unwrap_or_else(|| {
            if name == DEFAULT_PROVIDER_NAME {
                DEFAULT_DEEPSEEK_ENTRY.model.to_string()
            } else {
                String::new()
            }
        });
        if default_model.is_empty() {
            return Ok(());
        }
        let base_url = entry.base_url.trim().to_string();
        let flavor = match entry.flavor.as_deref().map(str::trim) {
            None | Some("") => ProviderFlavor::detect(&base_url),
            Some(value) => match ProviderFlavor::parse(value) {
                Some(flavor) => flavor,
                None => return Ok(()),
            },
        };
        let (thinking, reasoning_effort) =
            entry_thinking_values(name, flavor, &default_model, entry)?;
        check_thinking_effort(
            name,
            flavor,
            &default_model,
            thinking,
            reasoning_effort.as_deref(),
        )
    }

    pub fn build_provider_config_for(&self, provider_name: &str) -> Result<ProviderConfig> {
        self.build_provider_config_inner(provider_name, None)
    }

    /// 带 profile 覆盖的构造：先把模型选择器要写的整组参数覆盖到条目上，再做
    /// 校验/构造。保存前就能验证**最终**配置（旧条目的模型/档位检查不会阻断
    /// 本会被整组替换的切换）。
    pub fn build_provider_config_for_profile(
        &self,
        provider_name: &str,
        params: &ProviderProfileParams<'_>,
    ) -> Result<ProviderConfig> {
        self.build_provider_config_inner(provider_name, Some(params))
    }

    fn build_provider_config_inner(
        &self,
        provider_name: &str,
        over: Option<&ProviderProfileParams<'_>>,
    ) -> Result<ProviderConfig> {
        let entry = self
            .llm
            .providers
            .iter()
            .find(|p| p.name.trim() == provider_name.trim())
            .with_context(|| format!("未找到 provider '{provider_name}'"))?;

        // P2：统一用 trim 后的规范化字符串做【校验 / api_key / ProviderConfig】。
        // 旧实现用 trim 校验 name/base_url/model，却把【原始（可能带前后空白）】字符串存进
        // ProviderConfig：配置里不小心带空白会通过启动期校验，却在请求阶段拼出非法 URL 或
        // 把带空白的 model 发给 provider。另外旧实现在 name 校验之前就取 api_key，空 name
        // 会先报「缺少 api_key」而非真正的「name 为空」。现在先 trim 三项，再按 trim 后的
        // name 构造报错信息，并把 trim 后的值写进 ProviderConfig。
        let name = entry.name.trim().to_string();
        let base_url = entry.base_url.trim().to_string();
        // 空白全局 model 视同未设置（与持久层的 llm_global_model_override 口径一致）；
        // 否则 CLI 会把 `model = "  "` 当成有效值并拒绝启动，而写回层却当作缺省。
        let global_model = self
            .llm
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let default_model = match over {
            Some(params) => params.model.trim().to_string(),
            None => {
                // [llm].model 的语义是「覆盖【选中】provider 的默认模型」（见
                // rclaw.toml.example）：它只对选中 provider 优先。把它套到每个
                // 条目上，会让备用条目以「别的厂商的模型 + 自己的能力族」去校验/构造
                // ——三家新 provider 落地后（Qwen 条目 × 全局 deepseek 模型）必然
                // 启动失败（2026-12-16 codex r1）。非选中条目先用自己的 model；
                // 条目缺 model 时才回退全局 model，兼容旧配置靠全局兜底的 review/
                // 备用条目（2026-12-16 dsh r2 P0）。空白全局 model 视同未设置。
                let own_model = entry
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty());
                let selected = self.effective_provider_name();
                let chose_model = if name == selected.trim() {
                    global_model.or(own_model)
                } else {
                    own_model.or(global_model)
                };
                chose_model
                    .map(str::to_string)
                    // 默认 DeepSeek 条目缺 model 时与注入/迁移/示例同一模型；其他
                    // provider（自定义端点/其他厂商）缺 model 不能猜测模型——猜错会
                    // 静默把请求发给不存在的模型，直接报错要求显式填写。
                    .unwrap_or_else(|| {
                        if name == DEFAULT_PROVIDER_NAME {
                            DEFAULT_DEEPSEEK_ENTRY.model.to_string()
                        } else {
                            String::new()
                        }
                    })
            }
        };
        if default_model.is_empty() {
            anyhow::bail!("provider '{name}' 缺少 model（自定义 provider 必须显式填写模型名）");
        }

        // name 非空校验必须在构造 api_key 报错之前：否则空 name 会误报「缺少 api_key」，
        // 掩盖真正的「name 配置为空」问题。
        if name.is_empty() {
            anyhow::bail!("provider 配置非法：name 为空");
        }

        // api key 直接从配置文件的 `[[llm.providers]].api_key` 读取（trim 后非空校验）。
        let api_key = entry
            .api_key
            .as_ref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .with_context(|| {
                format!("provider '{name}' 缺少 api_key（请在 rclaw.toml 的 [[llm.providers]] 设置 api_key）")
            })?;
        let api_key = Secret::new(api_key);

        // auth 字段必须显式匹配已知方案，避免配置 typo（如 "apikey" vs "apikey:X-API-Key"）
        // 被静默降级为 Bearer，最终只表现为远端 401/400 难以排查。
        let auth = match entry.auth.as_str() {
            "bearer" | "" => AuthScheme::Bearer,
            s if s.starts_with("apikey:") => {
                let header = &s["apikey:".len()..];
                if header.is_empty() {
                    anyhow::bail!(
                        "provider '{}' auth 为 apikey: 但 header 名为空（应为 apikey:<Header-Name>）",
                        entry.name
                    );
                }
                AuthScheme::ApiKey {
                    header: header.to_string(),
                }
            }
            _ => {
                anyhow::bail!(
                    "provider '{}' auth 值不识别（支持 bearer 或 apikey:<Header-Name>）",
                    entry.name,
                );
            }
        };

        let reasoning_field = match over.map(|params| params.reasoning_field.trim()) {
            Some("reasoning_content") => ReasoningField::ReasoningContent,
            Some("reasoning") => ReasoningField::Reasoning,
            Some("none") => ReasoningField::None,
            Some(other) => anyhow::bail!("profile reasoning_field 值 '{}' 不识别", other),
            None => match entry.reasoning_field.as_str() {
                "reasoning_content" | "" => ReasoningField::ReasoningContent,
                "reasoning" => ReasoningField::Reasoning,
                "none" => ReasoningField::None,
                other => {
                    anyhow::bail!(
                        "provider '{}' reasoning_field 值 '{}' 不识别（支持 reasoning_content / reasoning / none）",
                        entry.name,
                        other,
                    );
                }
            },
        };
        let max_tokens_key = match over.map(|params| params.max_tokens_key.trim()) {
            Some("max_tokens") => MaxTokensKey::MaxTokens,
            Some("max_completion_tokens") => MaxTokensKey::MaxCompletionTokens,
            Some(other) => anyhow::bail!("profile max_tokens_key 值 '{}' 不识别", other),
            None => match entry.max_tokens_key.as_str() {
                "max_tokens" | "" => MaxTokensKey::MaxTokens,
                "max_completion_tokens" => MaxTokensKey::MaxCompletionTokens,
                other => {
                    anyhow::bail!(
                        "provider '{}' max_tokens_key 值 '{}' 不识别（支持 max_tokens / max_completion_tokens）",
                        entry.name,
                        other,
                    );
                }
            },
        };

        // P2：启动期标量校验（修复「Provider 标量配置缺少启动期校验」），全部使用上方 trim
        // 后的 `name` / `base_url` / `default_model`。
        // 旧实现直接把 name/base_url/model/max_tokens 写入 ProviderConfig：
        // - max_tokens = 0 会被请求层原样发送（max_tokens:0），provider 可能返回异常或空响应；
        // - 空 model / 空 base_url 会变成难排查的运行时 HTTP 错误（连接失败 / 404）。
        // 现在在装配前做 fail-fast 校验，失败时返回【带 provider 名】的 anyhow 错误，让误配在
        // 启动期就暴露，而不是等远端返回莫名其妙的 HTTP 错误。
        // （name 非空校验已在上文 env_key 生成前完成，此处不再重复。）
        if self.llm.max_tokens == 0 {
            anyhow::bail!("provider '{}' 配置非法：[llm] max_tokens 必须大于 0", name);
        }
        if self.llm.max_tool_calls == 0 {
            anyhow::bail!(
                "provider '{}' 配置非法：[llm] max_tool_calls 必须大于 0",
                name
            );
        }
        if self.llm.request_timeout_secs == 0 {
            anyhow::bail!(
                "provider '{}' 配置非法：[llm] request_timeout_secs 必须大于 0",
                name
            );
        }
        if base_url.is_empty() {
            anyhow::bail!("provider '{}' 配置非法：base_url 为空", name);
        }
        // base_url 必须可解析为绝对 http(s) URL：否则运行时拼 endpoint 会得到非法地址，
        // 表现为难以排查的连接失败 / 404。用 url crate 做真实解析（而非仅前缀判断），
        // 可捕获诸如非法字符、缺 host 等问题。
        match url::Url::parse(&base_url) {
            Ok(u) if matches!(u.scheme(), "http" | "https") => {
                // 凭据/query/fragment 一律拒绝：base_url 会进入日志与错误文案，
                // 也可能让请求把凭据带到非预期来源。
                if !u.username().is_empty() || u.password().is_some() {
                    anyhow::bail!(
                        "provider '{}' 配置非法：base_url 不允许包含用户名或密码",
                        name
                    );
                }
                if u.query().is_some() || u.fragment().is_some() {
                    anyhow::bail!(
                        "provider '{}' 配置非法：base_url 不允许包含 query 或 fragment",
                        name
                    );
                }
            }
            Ok(u) => {
                anyhow::bail!(
                    "provider '{}' 配置非法：base_url 协议必须为 http/https（实际为 '{}'）",
                    name,
                    u.scheme()
                );
            }
            Err(e) => {
                anyhow::bail!(
                    "provider '{}' 配置非法：base_url 无法解析为 URL（{e}）",
                    name
                );
            }
        }
        if default_model.is_empty() {
            anyhow::bail!(
                "provider '{}' 配置非法：model 为空（请在 [llm] model 或该 provider 的 model 设置有效模型名）",
                name
            );
        }

        // 能力族与媒体方言：默认只按官方域名判定；代理端点可用 flavor/media_wire 显式覆盖。
        let flavor = match entry.flavor.as_deref().map(str::trim) {
            None | Some("") => ProviderFlavor::detect(&base_url),
            Some(value) => ProviderFlavor::parse(value).ok_or_else(|| {
                anyhow::anyhow!(
                    "provider '{}' flavor 值 '{}' 不识别（支持 zhipu / deepseek / qwen / moonshot / hunyuan / generic）",
                    name,
                    value
                )
            })?,
        };
        let media_wire = match over {
            Some(params) => match params.media_wire.trim() {
                "openai" => MediaWire::OpenAiCompat,
                "deepseek" => MediaWire::DeepSeek,
                other => {
                    anyhow::bail!("profile media_wire 值 '{}' 不识别", other);
                }
            },
            None => match entry.media_wire.as_deref().map(str::trim) {
                None | Some("") => flavor.media_wire(),
                Some("openai") => MediaWire::OpenAiCompat,
                Some("deepseek") => MediaWire::DeepSeek,
                Some(other) => {
                    anyhow::bail!(
                        "provider '{}' media_wire 值 '{}' 不识别（支持 openai / deepseek）",
                        name,
                        other
                    );
                }
            },
        };

        // per-provider 输出上限：0 会让每轮输出立即可截断，必须在启动期拒绝。
        let max_tokens = match over {
            Some(params) => params.max_tokens,
            None => match entry.max_tokens {
                Some(0) => anyhow::bail!(
                    "provider '{}' 配置非法：[[llm.providers]].max_tokens 必须大于 0",
                    name
                ),
                Some(value) => value,
                None => self.llm.max_tokens,
            },
        };
        if max_tokens == 0 {
            anyhow::bail!("provider '{}' 配置非法：max_tokens 必须大于 0", name);
        }
        // 窗口校验：任何一个被真正构造的 provider（主 / 评审 / bot 用的备用条目）
        // 都要满足「输出上限 < 模型窗口」——启动期只查主与评审，备用条目在这里
        // 被启用时报错。模型选择器的整组覆盖（`over`）自带 1M 窗口 + 128K 输出并
        // 原子写回这一对，由调用方的会话窗口校验负责；此时条目里还是旧窗口，不查。
        if over.is_none() {
            check_output_window(&name, entry.context_length, max_tokens)?;
        }

        // 思考模式/强度：缺省 = 服务端默认（保持既有行为）；显式值按能力族 + 模型校验。
        // 面板保存（[`Self::validate_provider_thinking`]）复用同一组函数，规则只有一份。
        let (thinking, reasoning_effort) = match over {
            Some(params) => {
                let thinking = match params.thinking.trim() {
                    "enabled" => Some(true),
                    "disabled" => {
                        if flavor == ProviderFlavor::Zhipu
                            && default_model.eq_ignore_ascii_case("glm-5.3-flash")
                        {
                            anyhow::bail!(
                                "provider '{}' 配置非法：glm-5.3-flash 官方强制开启思考，不能关闭",
                                name
                            );
                        }
                        Some(false)
                    }
                    other => {
                        anyhow::bail!("profile thinking 值 '{}' 不识别", other);
                    }
                };
                let reasoning_effort = Some(params.reasoning_effort.trim().to_ascii_lowercase())
                    .filter(|value| !value.is_empty());
                (thinking, reasoning_effort)
            }
            None => entry_thinking_values(&name, flavor, &default_model, entry)?,
        };
        // hy4 系列历史 low 统一归一到 high（与 current_for / wire / session 恢复同
        // 口径）：保证最终 ProviderConfig 不残留超出官方值域的 effort——即使条目是
        // 显式 generic 代理（wire 不进入 Hunyuan 分支）也不会显示 high 实际发 low。
        let reasoning_effort = reasoning_effort
            .map(|effort| rclaw_llm::normalize_effort_for_model(&default_model, &effort));
        check_thinking_effort(
            &name,
            flavor,
            &default_model,
            thinking,
            reasoning_effort.as_deref(),
        )?;

        Ok(ProviderConfig {
            // 全部使用 trim 后的规范化字符串，杜绝「校验过、却把带空白原值发出去」的隐患。
            name,
            base_url,
            auth,
            api_key,
            default_model,
            protocol: ProtocolKind::OpenAiCompat,
            dialect: Dialect {
                reasoning_field,
                // 透传 provider 配置的 supports_tool_choice（默认 true），
                // 让「不支持 tool_choice 的兼容服务」能在 rclaw.toml 里关掉（修复 P2）。
                supports_tool_choice: entry.supports_tool_choice,
                max_tokens_key,
                // 仅 DeepSeek 方言把资源类结束原因归为可重试。
                classify_upstream_busy: flavor == ProviderFlavor::DeepSeek,
            },
            flavor,
            media_wire,
            reasoning: ReasoningConfig {
                thinking,
                effort: reasoning_effort,
            },
            max_tokens,
            request_timeout_secs: self.llm.request_timeout_secs,
            max_tool_calls: self.llm.max_tool_calls,
        })
    }

    /// 构造微信通道配置（融合文件 + env）。
    pub fn weixin_channel_config(&self) -> WeixinConfig {
        // 用结构体字面量显式初始化【全部】字段（修复 P3「Weixin 重试相关字段不可从 TOML 配置」）：
        // 旧实现只透传 chunk_bytes，其余字段恒用 WeixinConfig::default()，用户在 TOML 里写
        // poll_timeout_sec / retry_sec / backoff_sec / max_failures 会被静默忽略。现在全部从
        // WeixinSection 透传；并对两个有「下限语义」的字段做保护：
        //  - send_chunk_bytes：chunk_bytes=0 会让 utf8 分段死循环（utf8_chunks 另有兜底），强制 >=1；
        //  - max_failures：=0 会让 send 的重试循环 `1..=0` 一次都不执行，任何瞬时失败都被当成
        //    最终失败，强制 >=1 以保证至少尝试一次。
        WeixinConfig {
            enabled: self.weixin.enabled.unwrap_or(false),
            token: self.weixin.token.clone().unwrap_or_default(),
            allow_from: self.weixin.allow_from.clone().unwrap_or_default(),
            api_base: self.weixin.api_base.clone(),
            cdn_base: self.weixin.cdn_base.clone(),
            // media_dir 为运行期路径，默认留空；由 main.rs 用 agent 存储根注入（agent/media）。
            media_dir: std::path::PathBuf::new(),
            send_chunk_bytes: self.weixin.chunk_bytes.max(1),
            max_failures: self.weixin.max_failures.max(1),
            poll_timeout_sec: self.weixin.poll_timeout_sec,
            retry_sec: self.weixin.retry_sec,
            backoff_sec: self.weixin.backoff_sec,
        }
    }

    /// 构造 wxbot 通道配置（融合文件配置）。
    ///
    /// 与 [`Self::weixin_channel_config`] 同款下限保护：`send_chunk_bytes`/`max_failures`
    /// 为 0 会导致分段死循环 / 重试循环一次都不执行，强制 >=1。
    pub fn wxbot_channel_config(&self) -> WxbotConfig {
        WxbotConfig {
            enabled: self.wxbot.enabled.unwrap_or(false),
            api_base: self.wxbot.api_base.clone(),
            api_token: self.wxbot.api_token.clone().unwrap_or_default(),
            webhook_listen: self.wxbot.webhook_listen.clone(),
            webhook_path: self.wxbot.webhook_path.clone(),
            webhook_secret: self.wxbot.webhook_secret.clone().unwrap_or_default(),
            allow_from: self.wxbot.allow_from.clone().unwrap_or_default(),
            allow_groups: self.wxbot.allow_groups.clone().unwrap_or_default(),
            group_reply_policy: self.wxbot.group_reply_policy.clone(),
            poll_fallback_enabled: self.wxbot.poll_fallback_enabled,
            poll_timeout_sec: self.wxbot.poll_timeout_sec,
            retry_sec: self.wxbot.retry_sec.max(1),
            backoff_sec: self.wxbot.backoff_sec.max(1),
            max_failures: self.wxbot.max_failures.max(1),
            // UTF-8 最小 4 字节：小于 4 的硬上限无法容纳任意字符。
            send_chunk_bytes: self.wxbot.chunk_bytes.max(4),
            send_min_gap_sec: self.wxbot.send_min_gap_sec,
            send_jitter_sec: self.wxbot.send_jitter_sec,
            send_window_max: self.wxbot.send_window_max,
            send_failure_fuse: self.wxbot.send_failure_fuse,
            humanize_enabled: self.wxbot.humanize_enabled,
            // Hard upper bounds: a stray u64::MAX must not park a send loop in
            // tokio::sleep for weeks.
            humanize_think_ms: self.wxbot.humanize_think_ms.min(10_000),
            humanize_segment_chars: self.wxbot.humanize_segment_chars.clamp(8, 2_000),
            humanize_segment_max: self.wxbot.humanize_segment_max.clamp(1, 32),
            humanize_segment_interval_min_ms: self
                .wxbot
                .humanize_segment_interval_min_ms
                .min(30_000),
            humanize_segment_interval_max_ms: self
                .wxbot
                .humanize_segment_interval_max_ms
                .max(self.wxbot.humanize_segment_interval_min_ms)
                .min(30_000),
            // media_dir 为运行期路径，默认留空；由 main.rs / host_glue 注入（agent/media）。
            media_dir: std::path::PathBuf::new(),
        }
    }

    /// 构造 NapCatQQ 通道配置（融合文件配置）。
    pub fn napcat_channel_config(&self) -> NapCatConfig {
        NapCatConfig {
            enabled: self.napcat.enabled.unwrap_or(false),
            ws_url: self.napcat.ws_url.clone().unwrap_or_default(),
            access_token: self.napcat.access_token.clone().unwrap_or_default(),
            allow_from: self.napcat.allow_from.clone().unwrap_or_default(),
            allow_groups: self.napcat.allow_groups.clone().unwrap_or_default(),
            block_from: self.napcat.block_from.clone().unwrap_or_default(),
            max_from: self.napcat.max_from.clone().unwrap_or_default(),
            group_response_mode: self.napcat.group_response_mode.clone(),
            heartbeat_interval_sec: self.napcat.heartbeat_interval_sec,
            reconnect_delay_sec: self.napcat.reconnect_delay_sec,
            send_chunk_bytes: if self.napcat.send_chunk_bytes == 0 {
                default_napcat_send_chunk_bytes()
            } else {
                self.napcat.send_chunk_bytes
            },
            // media_dir 为运行期路径，默认留空；由 main.rs 用 agent 存储根注入（agent/media）。
            media_dir: std::path::PathBuf::new(),
        }
    }

    /// 构造完整的 provider pool。没有 provider 子表时直接报错；即使某 provider
    /// `enabled=false` 也构建其客户端，使 `/search en` 能在当前进程内立即恢复。
    pub fn web_search_runtime_config(&self) -> Result<Option<WebSearchRuntimeConfig>> {
        if !self.web_search.enabled {
            return Ok(None);
        }
        let tool = rclaw_tools::WebSearchConfig {
            read_top: self.web_search.read_top,
            max_results: self.web_search.max_results,
            total_timeout_secs: self.web_search.total_timeout_secs,
        }
        .normalized()
        .map_err(|error| anyhow::anyhow!("web_search 配置非法: {error}"))?;
        if self.web_search.circuit_failure_threshold == 0
            || self.web_search.circuit_failure_threshold > 20
        {
            anyhow::bail!("web_search circuit_failure_threshold 必须在 1..=20 之间");
        }
        if self.web_search.circuit_cooldown_secs == 0
            || self.web_search.circuit_cooldown_secs > 3_600
        {
            anyhow::bail!("web_search circuit_cooldown_secs 必须在 1..=3600 之间");
        }

        let zhipu = self
            .web_search
            .zhipu
            .as_ref()
            .map(|section| {
                rclaw_tools::ZhipuSearchConfig {
                    api_key: section.api_key.clone(),
                    search_url: section.search_url.clone(),
                    reader_url: section.reader_url.clone(),
                    startup_timeout_secs: section.startup_timeout_secs,
                    call_timeout_secs: section.call_timeout_secs,
                }
                .normalized()
                .map_err(anyhow::Error::msg)
            })
            .transpose()?;
        let tavily = self
            .web_search
            .tavily
            .as_ref()
            .map(|section| {
                rclaw_tools::TavilySearchConfig {
                    api_keys: section.api_keys.clone(),
                    base_url: section.base_url.clone(),
                    timeout_secs: section.timeout_secs,
                    max_results: section.max_results,
                    search_depth: section.search_depth.clone(),
                    include_answer: section.include_answer,
                }
                .normalized()
                .map_err(anyhow::Error::msg)
            })
            .transpose()?;
        let deepseek = self
            .web_search
            .deepseek
            .as_ref()
            .map(|section| {
                rclaw_tools::DeepSeekSearchConfig {
                    api_key: section.api_key.clone(),
                    base_url: section.base_url.clone(),
                    timeout_secs: section.timeout_secs,
                    max_results: section.max_results,
                    need_content: section.need_content,
                }
                .normalized()
                .map_err(anyhow::Error::msg)
            })
            .transpose()?;
        let doubao_custom = self
            .web_search
            .doubao_custom
            .as_ref()
            .map(|section| {
                if section.max_snippet_tokens.is_some() {
                    anyhow::bail!(
                        "web_search.doubao_custom 不支持 max_snippet_tokens；该字段仅用于 doubao_global"
                    );
                }
                rclaw_tools::DoubaoSearchConfig {
                    variant: rclaw_tools::DoubaoVariant::Custom,
                    api_key: section.api_key.clone(),
                    endpoint: section.endpoint.clone().unwrap_or_default(),
                    timeout_secs: section.timeout_secs,
                    max_results: section.max_results.unwrap_or(50),
                    // Custom 请求不会发送该字段；后端公共配置结构仍要求一个合法占位值。
                    max_snippet_tokens: 1_000,
                }
                .normalized()
                .map_err(anyhow::Error::msg)
            })
            .transpose()?;
        let doubao_global = self
            .web_search
            .doubao_global
            .as_ref()
            .map(|section| {
                rclaw_tools::DoubaoSearchConfig {
                    variant: rclaw_tools::DoubaoVariant::Global,
                    api_key: section.api_key.clone(),
                    endpoint: section.endpoint.clone().unwrap_or_default(),
                    timeout_secs: section.timeout_secs,
                    max_results: section.max_results.unwrap_or(20),
                    max_snippet_tokens: section.max_snippet_tokens.unwrap_or(1_000),
                }
                .normalized()
                .map_err(anyhow::Error::msg)
            })
            .transpose()?;

        let configured = [
            (
                rclaw_tools::BackendId::DoubaoCustom,
                doubao_custom.is_some(),
            ),
            (rclaw_tools::BackendId::Tavily, tavily.is_some()),
            (rclaw_tools::BackendId::DeepSeek, deepseek.is_some()),
            (rclaw_tools::BackendId::Zhipu, zhipu.is_some()),
            (
                rclaw_tools::BackendId::DoubaoGlobal,
                doubao_global.is_some(),
            ),
        ];
        if !configured.iter().any(|(_, present)| *present) {
            anyhow::bail!("web_search 已启用，但没有配置任何 provider 子表");
        }
        let order = if self.web_search.order.is_empty() {
            configured
                .iter()
                .filter_map(|(id, present)| present.then_some(*id))
                .collect::<Vec<_>>()
        } else {
            self.web_search
                .order
                .iter()
                .map(|raw| {
                    raw.parse::<rclaw_tools::BackendId>()
                        .map_err(anyhow::Error::msg)
                })
                .collect::<Result<Vec<_>>>()?
        };
        let enabled = [
            self.web_search
                .doubao_custom
                .as_ref()
                .map(|section| (rclaw_tools::BackendId::DoubaoCustom, section.enabled)),
            self.web_search
                .tavily
                .as_ref()
                .map(|section| (rclaw_tools::BackendId::Tavily, section.enabled)),
            self.web_search
                .deepseek
                .as_ref()
                .map(|section| (rclaw_tools::BackendId::DeepSeek, section.enabled)),
            self.web_search
                .zhipu
                .as_ref()
                .map(|section| (rclaw_tools::BackendId::Zhipu, section.enabled)),
            self.web_search
                .doubao_global
                .as_ref()
                .map(|section| (rclaw_tools::BackendId::DoubaoGlobal, section.enabled)),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

        // 复用控制面的严格校验，启动期就拒绝重复、遗漏或未配置的 order 项。
        rclaw_tools::WebSearchControl::new(
            order.clone(),
            &enabled,
            self.web_search.fallback,
            self.web_search.circuit_failure_threshold,
            std::time::Duration::from_secs(self.web_search.circuit_cooldown_secs),
        )
        .map_err(anyhow::Error::msg)?;

        Ok(Some(WebSearchRuntimeConfig {
            tool,
            order,
            enabled,
            fallback: self.web_search.fallback,
            circuit_failure_threshold: self.web_search.circuit_failure_threshold,
            circuit_cooldown_secs: self.web_search.circuit_cooldown_secs,
            zhipu,
            tavily,
            deepseek,
            doubao_custom,
            doubao_global,
        }))
    }
}

// ===========================================================================
// 单元测试：聚焦「`[mcp]` 段经 TOML → Config → McpResolved」这条集成路径。
// 验证 TOML 表/HashMap 映射、默认回退、缺省空配置、deny_unknown_fields。
// ===========================================================================
#[cfg(test)]
mod tests;

#[cfg(test)]
mod device_probe {
    // 真机取证辅助：从设备拉来的 rclaw.toml 解析探针（本地临时）。
    #[test]
    fn device_toml_parse_probe() {
        let path = std::env::var("RCLAW_PROBE_TOML").unwrap_or_default();
        if path.is_empty() {
            return;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        match crate::config::Config::from_toml(&text) {
            Ok(_) => println!("PARSE OK"),
            Err(e) => println!("PARSE ERR: {e:?}"),
        }
    }
}
