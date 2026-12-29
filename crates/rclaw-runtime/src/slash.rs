//! 斜杠命令模块。
//!
//! 在 agent loop 处理每条【用户】消息的最开头拦截：若正文以 `/` 开头则派发给对应命令，
//! 命中即返回回复文本并跳过 LLM；未命中（非斜杠）则原样放行进入正常对话。
//!
//! 设计目标：
//! - **通道无关**：CLI、微信等任意通道发的 `/cmd` 都会被处理，回复按原 `channel`/`chat_id`
//!   经 outbound 回送，agent_loop 中已据此提前 return（不走 LLM、不污染会话历史）。
//! - **可扩展**：不依赖 turn 状态的命令在 [`SlashRegistry::try_handle`] 增加分支；需要
//!   workspace、session 或活动 turn 状态的命令（如 `/skills`、`/tools`、`/context`）由
//!   turn 的命令分发器在进入 LLM 前处理。
//!
//! 当前命令：
//! - `/search [provider]`：把指定 web_search 方式移到优先级首位。
//! - `/search dis|en <provider>`：运行期禁用/启用方式并同步写回 rclaw.toml。
//! - `/searchfallback [on|off]`：开关 `web_search` 的主→辅 fallback（关闭后只用主搜索源，
//!   失败也不回退），同步写回 rclaw.toml。
//! - `/skills`：由 turn 命令分发器列出当前 workspace 可发现的 skill 名称、所属技能包与功能。
//! - `/tools`：由 turn 命令分发器列出当前注册的全部工具名称与说明。
//! - `/log`：由 turn 命令分发器查看 / 发送 / 删除 agent/logs 下的日志文件。
//! - `/help`：列出可用命令。
//!
//! 模型与思考强度切换已迁移到会话页输入框底部的选择器（`SlashRegistry::set_model` /
//! `set_thinking`）；旧 `/llmodel` 只保留一条引导文案，不再修改任何配置。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rclaw_llm::web::{WebModel, WebVendor};
use rclaw_llm::{ProviderConfig, ProviderFlavor, SwappableProvider};
use rclaw_tools::{BackendId, WebSearchControl};

/// 斜杠命令处理结果。
pub enum CommandOutcome {
    /// 命中命令；附带要回送给用户的文本（agent_loop 据此直接 outbound 回复）。
    Handled(String),
    /// 非斜杠命令，放行进入正常 LLM 对话。
    NotACommand,
}

/// 已知模型规格：会话页模型选择器的唯一事实源。
///
/// 切换时按这张表 **整组覆盖** provider / base_url / context_length / max_tokens /
/// thinking / reasoning_effort / media_wire / 字段名，并全部写回 `rclaw.toml`；
/// 不再只改 model/base_url（旧实现会留下与模型不匹配的输出上限与思考参数）。
struct ModelProfile {
    model: &'static str,
    label: &'static str,
    provider: &'static str,
    base_url: &'static str,
    context_length: usize,
    max_tokens: u32,
    thinking: &'static str,
    reasoning_effort: &'static str,
    media_wire: &'static str,
    reasoning_field: &'static str,
    max_tokens_key: &'static str,
}

/// 模型选择器开放切换的白名单（只认这些）。
///
/// - `glm-5.3-flash`：智谱原生多模态，强制思考，effort 只收 max/high/low；
/// - `glm-5.4`：智谱当前旗舰（多模态，1M/128K），effort low/high/max；
/// - `deepseek-flash`：DeepSeek-V4.1-Flash-1017（1M/384K，支持图像），
///   effort none/low/high/max，可关闭思考；
/// - `qwen4-max` / `qwen3.8-flash` / `qwen3.8-omni-flash`：阿里云百炼多模态（1M），
///   档位直传 reasoning_effort（low/medium/xhigh），Omni 支持录音输入；
/// - `kimi-k3.2-flash` / `kimi-k3.1-pro` / `kimi-k3`：Moonshot K3（1M，多模态），思考常开，
///   effort low/high/max（K3.2 Flash 另支持 medium/xhigh）；
/// - `hy4` / `hy4-flash` / `hy3`：腾讯混元 TokenHub（1M），hy4 与 hy4-flash 多模态、
///   思考默认 high（支持高/关闭），hy3 纯文本、思考开关。
///
/// 其它模型（`glm-5.3` / `glm-5.2` / `glm-5v-turbo` / `deepseek-v4-pro` 等）不再映射；
/// 需要时手改 `rclaw.toml` 后重启。
const MODEL_PROFILES: &[ModelProfile] = &[
    ModelProfile {
        model: "glm-5.3-flash",
        label: "GLM-5.3-Flash",
        provider: "zhipu",
        base_url: "https://open.bigmodel.cn/api/coding/paas/v4",
        // token 计数用十进制（行业惯例），不是 1024 进制的字节数。
        context_length: 1_000_000,
        max_tokens: 128_000,
        thinking: "enabled",
        reasoning_effort: "max",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_tokens",
    },
    ModelProfile {
        model: "glm-5.4",
        label: "GLM-5.4",
        provider: "zhipu",
        base_url: "https://open.bigmodel.cn/api/coding/paas/v4",
        context_length: 1_000_000,
        max_tokens: 128_000,
        thinking: "enabled",
        reasoning_effort: "max",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_tokens",
    },
    ModelProfile {
        model: "deepseek-flash",
        label: "DeepSeek Flash",
        provider: "deepseek",
        base_url: "https://api.deepseek.com/v1",
        // DeepSeek 官方 1M = 1,048,576。
        context_length: 1_048_576,
        max_tokens: 128_000,
        thinking: "enabled",
        reasoning_effort: "high",
        media_wire: "deepseek",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_tokens",
    },
    ModelProfile {
        model: "qwen4-max",
        label: "Qwen4-Max",
        provider: "qwen",
        // DashScope OpenAI 兼容模式（中国站；国际站把域名换成
        // dashscope-intl.aliyuncs.com）。
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        // qwen4-max：原生多模态（文本/图像/视频），1M 上下文，思考模式输出上限 256K
        //（本表沿用 128K 的全局输出约定）。
        context_length: 1_000_000,
        max_tokens: 128_000,
        thinking: "enabled",
        reasoning_effort: "xhigh",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_tokens",
    },
    ModelProfile {
        model: "qwen3.8-flash",
        label: "Qwen3.8-Flash",
        provider: "qwen",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        context_length: 1_000_000,
        max_tokens: 128_000,
        thinking: "enabled",
        reasoning_effort: "medium",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_tokens",
    },
    ModelProfile {
        model: "qwen3.8-omni-flash",
        label: "Qwen3.8-Omni-Flash",
        provider: "qwen",
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        context_length: 1_000_000,
        max_tokens: 128_000,
        thinking: "enabled",
        reasoning_effort: "medium",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_tokens",
    },
    ModelProfile {
        model: "kimi-k3.2-flash",
        label: "Kimi K3.2 Flash",
        provider: "kimi",
        base_url: "https://api.moonshot.cn/v1",
        context_length: 1_048_576,
        max_tokens: 131_072,
        thinking: "enabled",
        reasoning_effort: "high",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_completion_tokens",
    },
    ModelProfile {
        model: "kimi-k3.1-pro",
        label: "Kimi K3.1-Pro",
        provider: "kimi",
        // Moonshot 中国站 OpenAI 兼容端点（国际站 api.moonshot.ai/v1；Kimi Code
        // 端点 api.kimi.com/coding/v1，模型名为 k3.1-pro 等，按需手改）。
        base_url: "https://api.moonshot.cn/v1",
        // K3 系列：1M 上下文 / 128K 输出（Kimi 默认 131072），多模态，思考常开。
        context_length: 1_048_576,
        max_tokens: 131_072,
        thinking: "enabled",
        reasoning_effort: "high",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        // max_tokens 已被 Kimi 标记弃用：K3 用 max_completion_tokens。
        max_tokens_key: "max_completion_tokens",
    },
    ModelProfile {
        model: "kimi-k3",
        label: "Kimi K3",
        provider: "kimi",
        base_url: "https://api.moonshot.cn/v1",
        context_length: 1_048_576,
        max_tokens: 131_072,
        thinking: "enabled",
        reasoning_effort: "high",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_completion_tokens",
    },
    ModelProfile {
        model: "hy4",
        label: "混元 Hy4",
        provider: "hunyuan",
        // 腾讯 TokenHub 统一网关（OpenAI 兼容）。经典混元端点
        // api.hunyuan.cloud.tencent.com/v1 的 hunyuan-turbos 等模型名按需手改。
        base_url: "https://tokenhub.tencentmaas.com/v1",
        // hy4：1M 上下文 / 64K 输出，多模态（视觉理解），深度思考默认 high
        //（支持 high / no_think，关闭由 disabled 表达）。
        context_length: 1_000_000,
        max_tokens: 65_536,
        thinking: "enabled",
        reasoning_effort: "high",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        // TokenHub 平台优先使用 max_completion_tokens。
        max_tokens_key: "max_completion_tokens",
    },
    ModelProfile {
        model: "hy4-flash",
        label: "混元 Hy4.1 Flash",
        provider: "hunyuan",
        base_url: "https://tokenhub.tencentmaas.com/v1",
        // 2026-12-24 https://cloud.tencent.com/tokenhub/hy4-flash
        // Hy4.1 flash 沿用 hy4-flash，1M 上下文 / 64K 输出，支持图片理解和深度思考。
        context_length: 1_000_000,
        max_tokens: 65_536,
        thinking: "enabled",
        reasoning_effort: "high",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_completion_tokens",
    },
    ModelProfile {
        model: "hy3",
        label: "混元 Hy3",
        provider: "hunyuan",
        base_url: "https://tokenhub.tencentmaas.com/v1",
        // hy3：1M 上下文，纯文本，思考开关（enabled/disabled）。
        context_length: 1_000_000,
        max_tokens: 128_000,
        thinking: "enabled",
        reasoning_effort: "",
        media_wire: "openai",
        reasoning_field: "reasoning_content",
        max_tokens_key: "max_completion_tokens",
    },
];

fn resolve_model_spec(input: &str) -> Option<&'static ModelProfile> {
    let target = input.trim().to_ascii_lowercase();
    MODEL_PROFILES
        .iter()
        .find(|profile| profile.model.eq_ignore_ascii_case(&target))
}

fn profile_flavor(profile: &ModelProfile) -> ProviderFlavor {
    match profile.provider {
        "zhipu" => ProviderFlavor::Zhipu,
        "deepseek" => ProviderFlavor::DeepSeek,
        "qwen" => ProviderFlavor::Qwen,
        "kimi" => ProviderFlavor::Moonshot,
        "hunyuan" => ProviderFlavor::Hunyuan,
        _ => ProviderFlavor::Generic,
    }
}

/// 该 profile 的官方多区域/域名族允许集合：条目 base_url 命中其中之一时沿用条目
/// URL——API key 与区域绑定（国际站 key 打到中国站必然 401）。域名族与
/// `ProviderFlavor::detect` 的官方域名判定同源（千问 DashScope 中国/国际站与工作区
/// `*.maas.aliyuncs.com`、Kimi Moonshot 中国/国际站与 Kimi Code、混元 TokenHub
/// 中国/国际站与经典混元端点），其余一律强制 profile 的官方端点，防凭据外发非官方
/// 域（2026-12-16 codex r1 / dsh r1：同源检查只对 canonical URL 会误杀用户改成国际站
/// 或官方域名族端点的条目）。
fn same_origin_official(actual: &str, profile: &ModelProfile) -> bool {
    let Ok(url) = url::Url::parse(actual.trim()) else {
        return false;
    };
    if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
        return false;
    }
    let Some(host) = url.host_str().map(|host| host.to_ascii_lowercase()) else {
        return false;
    };
    match profile.provider {
        "qwen" | "kimi" | "hunyuan" => {
            rclaw_llm::official_flavor_host(profile_flavor(profile), &host)
        }
        _ => same_origin(actual, profile.base_url),
    }
}

/// scheme + host + 有效端口相同（路径可不同；显式 `:443`/`:80` 与省略等价）。
///
/// 与配置校验/请求构建共用 `url` crate 的解析结果：手工切字符串会把某些合法
/// URL 的路径内容误判成 authority，导致「同源判断通过、key 实际发往别处」。
fn same_origin(left: &str, right: &str) -> bool {
    fn origin(value: &str) -> Option<(String, String, u16)> {
        let url = url::Url::parse(value.trim()).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        Some((
            url.scheme().to_ascii_lowercase(),
            url.host_str()?.to_ascii_lowercase(),
            url.port_or_known_default()?,
        ))
    }
    match (origin(left), origin(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// 会话模型覆盖的 cache/kv 键（channel 与 chat_id 组合）。
fn session_model_key(channel: &str, chat_id: &str) -> String {
    format!("{channel}\u{1f}{chat_id}")
}

/// 从持久化记录解析 Web 选择。
fn parse_web_selection(value: &serde_json::Value) -> Result<WebSelection, String> {
    let model = value
        .get("model")
        .and_then(|model| model.as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .ok_or_else(|| "会话模型记录缺少 model".to_string())?
        .to_string();
    let effort = value
        .get("effort")
        .and_then(|effort| effort.as_str())
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
        .map(str::to_string);
    let search = value
        .get("search")
        .and_then(|search| search.as_bool())
        .unwrap_or(false);
    Ok(WebSelection {
        model,
        effort,
        search,
    })
}

/// 判断 canonical id 的厂商段。
fn parse_canonical_model(model: &str) -> Option<(WebVendor, String)> {
    rclaw_llm::web::parse_canonical(model)
}

fn check_expected_identity(
    config: &ProviderConfig,
    expected_provider: Option<&str>,
    expected_model: Option<&str>,
) -> Result<(), String> {
    if let Some(expected) = expected_provider {
        if !expected.is_empty() && expected != config.name {
            return Err("模型已切换，请刷新后重试".into());
        }
    }
    if let Some(expected) = expected_model {
        if !expected.is_empty() && expected != config.default_model {
            return Err("模型已切换，请刷新后重试".into());
        }
    }
    Ok(())
}

/// 按 provider 名构造 ProviderConfig 的工厂（跨 provider 切换用）。
///
/// 由宿主（bootstrap）用 `Config::build_provider_config_for` 注入；返回 Err 表示该
/// provider 条目不存在或缺少 api_key。这里用闭包而不是直接依赖 rclaw-cli，避免
/// runtime → cli 的反向依赖。
/// 模型选择器 profile 要覆盖到目标条目上的整组参数。
///
/// 工厂先把这些值覆盖到条目再校验/构造，保证「保存前验证的就是最终生效配置」；
/// 旧条目的模型/档位检查不会阻断本会被整组替换的切换。
#[derive(Clone, Copy, Debug)]
pub struct ProviderProfileOverride<'a> {
    pub model: &'a str,
    pub media_wire: &'a str,
    pub thinking: &'a str,
    pub reasoning_effort: &'a str,
    pub reasoning_field: &'a str,
    pub max_tokens_key: &'a str,
    pub max_tokens: u32,
}

pub type ProviderFactory = Arc<
    dyn Fn(&str, &str, Option<&ProviderProfileOverride<'_>>) -> Result<ProviderConfig, String>
        + Send
        + Sync,
>;

/// 单个会话的模型覆盖（选择器写入；不修改全局 rclaw.toml）。
#[derive(Clone)]
struct SessionModelEntry {
    config: ProviderConfig,
    provider: Arc<dyn rclaw_llm::Provider>,
    /// true = 来自显式模型选择（套 profile 参数）；false = 仅在默认配置上改档位。
    profile_params: bool,
}

/// 会话的免费网页模型选择（§21.2 / §22.2）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSelection {
    /// canonical 模型 id（`vendor/model`）。
    pub model: String,
    pub effort: Option<String>,
    pub search: bool,
}

/// 发送票据的「选择身份」：只读会话选择 KV/缓存，**不取厂商锁**。
///
/// 厂商闸门持有期间（`WebModels::with_credential_gate`）用它复核原始选择未被
/// 并发切换；真正的模型对象由 `WebModels::resolve_at_fingerprint` 按闸门快照解析。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionIdentity {
    /// 免费网页模型：canonical 模型 + 规范化后的档位/搜索。
    Web {
        canonical: String,
        effort: Option<String>,
        search: bool,
    },
    /// 付费 API 模型（会话级覆盖或智能体固定模型）。
    Paid {
        config_name: String,
        model: String,
        route_tag: String,
    },
    /// 未指定模型，跟随主控的 live provider。
    Default,
}

/// 一轮对话实际走哪条路由（`session_route` 的解析结果）。
pub enum SessionRoute {
    /// 未指定模型，跟随主控。
    Default,
    /// 付费 API 模型。
    Paid {
        config: ProviderConfig,
        provider: Arc<dyn rclaw_llm::Provider>,
    },
    /// 免费网页模型。
    Web {
        model: WebModel,
        effort: Option<String>,
        search: bool,
    },
}

/// 斜杠命令注册表。持有一份 provider 热切换句柄、rclaw.toml 路径与当前选中的 provider 名。
pub struct SlashRegistry {
    provider: Arc<SwappableProvider>,
    /// rclaw.toml 路径（与 `Config::load` 读取的相同）。
    config_path: PathBuf,
    /// 当前选中的 `[[llm.providers]]` 名（`[llm].provider`）——持久化时定位要改的 provider 段。
    /// 跨 provider 切换后需要更新；Mutex 让模型切换与思考强度切换共享同一份状态。
    selected_provider: Mutex<String>,
    /// 跨 provider 切换的工厂；None 时只能在当前 provider 内切换。
    provider_factory: Option<ProviderFactory>,
    /// 签票时读取智能体固定模型的实时快照，不能把它当作主控的默认路由。
    bots: std::sync::Weak<crate::bots::BotRegistry>,
    /// web_search 顺序、手动启禁、健康状态及 fallback 开关的共享控制面。
    web_search_control: Option<Arc<WebSearchControl>>,
    /// 串行化运行时切换与 TOML 写回，避免多个会话的斜杠命令相互覆盖。
    config_mutation: Mutex<()>,
    /// 模型/思考状态的单调版本：GET、SET 回执与广播统一用它排序。
    state_revision: AtomicU64,
    /// 会话级模型覆盖（channel + chat_id 组合）；不写全局配置。
    session_models: Mutex<HashMap<String, SessionModelEntry>>,
    /// 会话模型持久化（state.sqlite kv）；None = 纯内存（测试/精简装配）。
    session_store: Option<rclaw_store::SessionStore>,
    /// 每个 chat 独立的状态版本：A 会话切换不会使 B 的菜单提交过期。
    session_revisions: Mutex<HashMap<String, u64>>,
    /// 全清/删除后的版本地板：未登记过 revision 的会话默认从这里开始，保证清理前
    /// 取得的旧版本（含 0）在清理后一定过期。
    session_epoch: AtomicU64,
    /// 启动期压缩预算（threshold, tail）：切到更小窗口的会话模型前必须放得下，
    /// 否则拒绝切换，避免自动压缩永远不触发。
    session_budget: Option<(usize, usize)>,
    /// 免费网页模型运行时（凭据/目录/验证码）；None = 未启用。
    web_models: Option<Arc<crate::web_models::WebModels>>,
    /// 会话的 Web 选择（与 `session_models` 的付费覆盖互斥）。
    session_web: Mutex<HashMap<String, WebSelection>>,
    /// 外发预览/确认的 KV 读改删串行化（原子领取/条件置位）。
    egress_lock: Mutex<()>,
}

impl SlashRegistry {
    pub fn new(
        provider: Arc<SwappableProvider>,
        config_path: PathBuf,
        selected_provider: String,
    ) -> Self {
        SlashRegistry {
            provider,
            config_path,
            selected_provider: Mutex::new(selected_provider),
            provider_factory: None,
            bots: std::sync::Weak::new(),
            web_search_control: None,
            config_mutation: Mutex::new(()),
            state_revision: AtomicU64::new(1),
            session_models: Mutex::new(HashMap::new()),
            session_store: None,
            session_revisions: Mutex::new(HashMap::new()),
            session_epoch: AtomicU64::new(0),
            session_budget: None,
            web_models: None,
            session_web: Mutex::new(HashMap::new()),
            egress_lock: Mutex::new(()),
        }
    }

    /// 当前 live provider 配置的克隆（只读）。
    pub fn current_config(&self) -> Result<ProviderConfig, String> {
        self.provider
            .current_config()
            .map_err(|error| format!("读取当前 provider 失败：{error}"))
    }

    /// 取得会话模型变更锁（`/clear` 用它把「主事务提交 + 缓存/epoch 失效」
    /// 与模型 setter 串起来；调用方必须在同一线程内持有到全清结束）。
    pub fn session_mutation_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        match self.config_mutation.lock() {
            Ok(guard) => Ok(guard),
            Err(poisoned) => {
                let guard = poisoned.into_inner();
                self.config_mutation.clear_poison();
                Ok(guard)
            }
        }
    }

    /// 注入启动期压缩预算：会话模型窗口必须容得下 threshold/tail，否则拒绝切换。
    pub fn with_session_budget(mut self, threshold: usize, tail: usize) -> Self {
        self.session_budget = Some((threshold, tail));
        self
    }

    /// 注入会话存储：会话模型选择按 chat 持久化到 state.sqlite kv。
    pub fn with_session_store(mut self, session: rclaw_store::SessionStore) -> Self {
        self.session_store = Some(session);
        self
    }

    /// 注入免费网页模型运行时。
    pub fn with_web_models(mut self, web: Arc<crate::web_models::WebModels>) -> Self {
        self.web_models = Some(web);
        self
    }

    /// 按配置开关挂载（None = `[web_models] enabled=false`）。
    pub fn with_optional_web_models(
        mut self,
        web: Option<Arc<crate::web_models::WebModels>>,
    ) -> Self {
        self.web_models = web;
        self
    }

    /// 共享的网页模型运行时（宿主命令用）。
    pub fn web_models(&self) -> Option<Arc<crate::web_models::WebModels>> {
        self.web_models.clone()
    }

    /// 某会话当前的状态版本（发送票据绑定用）。
    pub fn session_revision_of(&self, channel: &str, chat_id: &str) -> u64 {
        self.session_revision(&session_model_key(channel, chat_id))
    }

    /// 注入跨 provider 构造工厂（模型选择器跨厂切换需要）。
    pub fn with_provider_factory(mut self, factory: ProviderFactory) -> Self {
        self.provider_factory = Some(factory);
        self
    }

    pub fn with_bot_registry(mut self, bots: &Arc<crate::bots::BotRegistry>) -> Self {
        self.bots = Arc::downgrade(bots);
        self
    }

    /// 当前选中的 provider 名（含跨 provider 切换后的最新值）。
    pub fn selected_provider(&self) -> String {
        self.selected_provider
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// live provider 身份 `(name, model)`：状态条 / UI 不读启动快照。
    /// 付费路由标签：包含端点摘要（桌面与运行时必须用同一算法）。
    pub fn paid_route_tag(config: &rclaw_llm::config::ProviderConfig) -> String {
        config.paid_route_tag()
    }

    /// 当前 live provider 的路由标签（Default 路由的提交身份）。
    pub fn live_route_tag(&self) -> Option<String> {
        self.live_provider_config()
            .map(|config| Self::paid_route_tag(&config))
    }

    /// 当前 live provider 的完整配置快照：Default 端点身份（provider/model/tag）必须
    /// 从**同一次读取**派生，不能多次 live 读取拼装（R15 P2-01）。
    pub fn live_provider_config(&self) -> Option<rclaw_llm::config::ProviderConfig> {
        self.provider.current_config().ok()
    }

    pub fn live_provider_summary(&self) -> Option<(String, String)> {
        self.provider
            .current_config()
            .ok()
            .map(|config| (config.name, config.default_model))
    }

    /// 当前模型的思考强度状态（选项按 live provider 能力族 + 模型判定）。
    pub fn thinking_state(&self) -> crate::thinking::ThinkingState {
        crate::thinking::state_from(&self.provider)
    }

    fn paid_model_options(&self) -> Vec<crate::thinking::ModelOption> {
        MODEL_PROFILES
            .iter()
            .map(|profile| crate::thinking::ModelOption {
                model: profile.model.to_string(),
                label: profile.label.to_string(),
                provider: profile.provider.to_string(),
                tier: "paid".to_string(),
                vendor: None,
                media: false,
                supports_audio: rclaw_llm::config::model_supports_audio_input(profile.model),
                efforts: crate::thinking::options_for_model(profile.model),
                supports_search: self.web_search_control.is_some(),
                catalog_stale: false,
                default_thinking: None,
                refreshable: false,
                credential_present: true,
                app_account: false,
                login_state: "ready".to_string(),
                badge: String::new(),
                color: String::new(),
            })
            .collect()
    }

    fn model_state_of(&self, config: &ProviderConfig) -> crate::thinking::ModelState {
        let mut models = self.paid_model_options();
        models.extend(self.web_model_options());
        crate::thinking::ModelState {
            supported: !models.is_empty(),
            provider: config.name.clone(),
            model: config.default_model.clone(),
            models,
            unavailable_reason: None,
        }
    }

    fn session_model_state(
        &self,
        channel: &str,
        chat_id: &str,
        config: &ProviderConfig,
    ) -> crate::thinking::ModelState {
        let mut state = self.model_state_of(config);
        // 初次打开与切换后的回执应用同一作用域，智能体会话不提供网页模型。
        if !Self::web_scope_allowed(channel, chat_id) {
            state.models.retain(|option| option.tier != "free");
        }
        state
    }

    /// 智能体按显式账户选型，不能因同厂商多个条目而切到主控账户。
    pub fn bot_models(&self, config: &ProviderConfig) -> Vec<crate::thinking::ModelOption> {
        self.paid_model_options()
            .into_iter()
            .filter(|option| {
                resolve_model_spec(&option.model).is_some_and(|profile| {
                    config.flavor == profile_flavor(profile)
                        && same_origin_official(&config.base_url, profile)
                        && matches!(config.auth, rclaw_llm::AuthScheme::Bearer)
                        && self.check_session_window(profile).is_ok()
                })
            })
            .map(|mut option| {
                option.provider = config.name.clone();
                option
            })
            .collect()
    }

    pub fn bot_provider(
        &self,
        name: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<Arc<dyn rclaw_llm::Provider>, String> {
        if let Some(model) = model {
            // 复用会话的档位、上下文预算、能力族、鉴权和官方同源校验。
            return self
                .build_session_from_saved_provider(name, None, model, effort, true)
                .map(|(_, provider)| provider);
        }
        let mut config = self.provider_config_for(name)?;
        if let Some(effort) = effort {
            config = self.apply_session_reasoning(config, effort)?;
        }
        Ok(Arc::from(
            rclaw_llm::build_provider(config).map_err(|error| error.to_string())?,
        ))
    }

    /// 选择器里的免费网页模型（每个厂商的全部 live/内置模型）。
    fn web_model_options(&self) -> Vec<crate::thinking::ModelOption> {
        let Some(web) = self.web_models.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for vendor in WebVendor::ALL {
            let login = web.login_state(vendor);
            for model in web.models(vendor) {
                out.push(crate::thinking::ModelOption {
                    model: model.canonical.clone(),
                    label: model.label.clone(),
                    provider: vendor.id().to_string(),
                    tier: "free".to_string(),
                    vendor: Some(vendor.id().to_string()),
                    media: model.vision,
                    supports_audio: false,
                    efforts: model
                        .thinking_levels
                        .iter()
                        .map(|value| crate::thinking::thinking_option(value))
                        .collect(),
                    supports_search: model.web_search,
                    catalog_stale: web.catalog_stale(vendor),
                    default_thinking: model.default_thinking.clone(),
                    refreshable: vendor.refreshable(),
                    // 用指纹缓存判「有已发布凭据」：本函数常在会话变更锁内调用，
                    // 取厂商锁会与签票/落库形成锁环（B1）。
                    credential_present: web.account_fingerprint(vendor).is_some(),
                    // 同为锁外缓存读（B1）：清言「已登录 app 账号」的标注依据。
                    app_account: web.has_app_account(vendor),
                    login_state: login.as_str().to_string(),
                    badge: vendor.badge().to_string(),
                    color: vendor.color().to_string(),
                });
            }
        }
        out
    }

    /// 「模型 + 思考强度」的完整状态：**同一份 live 配置快照**生成，避免两次读之间
    /// 被另一个窗口切换，返回新旧混合身份。
    pub fn llm_state(&self) -> crate::thinking::LlmState {
        // 与 SET 共用同一把配置锁：GET 不会在“配置已换、版本未递增”之间读到混合状态。
        let _guard = self.config_mutation.lock();
        let revision = self.state_revision.load(Ordering::SeqCst);
        match self.provider.current_config() {
            Ok(config) => crate::thinking::LlmState {
                revision,
                model: self.model_state_of(&config),
                thinking: crate::thinking::state_from_config(&config),
                search: Default::default(),
            },
            Err(_) => crate::thinking::LlmState {
                revision,
                model: crate::thinking::ModelState {
                    supported: false,
                    provider: String::new(),
                    model: String::new(),
                    models: Vec::new(),
                    unavailable_reason: None,
                },
                thinking: crate::thinking::ThinkingState::unsupported(String::new(), String::new()),
                search: Default::default(),
            },
        }
    }

    /// 会话级模型状态：按会话覆盖、智能体固定模型、默认配置的顺序解析。
    pub fn session_llm_state(
        &self,
        channel: &str,
        chat_id: &str,
        fallback: Option<&ProviderConfig>,
    ) -> crate::thinking::LlmState {
        let _guard = self.config_mutation.lock();
        let key = session_model_key(channel, chat_id);
        let revision = self.session_revision(&key);
        if let Some(selection) = self.web_selection_locked(channel, chat_id) {
            return self.web_llm_state(channel, chat_id, revision, selection);
        }
        // kind=web 但记录损坏：显式显示不可用，绝不回落成付费状态。
        if let Ok(Some(raw)) = self.load_session_selection(channel, chat_id) {
            if raw.get("kind").and_then(|kind| kind.as_str()) == Some("web") {
                let model = raw
                    .get("model")
                    .and_then(|model| model.as_str())
                    .unwrap_or("")
                    .to_string();
                let paid = self.paid_model_options();
                return crate::thinking::LlmState {
                    revision,
                    model: crate::thinking::ModelState {
                        supported: !paid.is_empty(),
                        provider: "web".to_string(),
                        model,
                        models: paid,
                        unavailable_reason: None,
                    },
                    thinking: crate::thinking::ThinkingState::unsupported(
                        "web".to_string(),
                        String::new(),
                    ),
                    search: Default::default(),
                };
            }
        }
        let config = self.effective_session_config(channel, chat_id, fallback);
        match config {
            Some(config) => crate::thinking::LlmState {
                revision,
                model: self.session_model_state(channel, chat_id, &config),
                thinking: crate::thinking::state_from_config(&config),
                search: self.paid_search_state(channel, chat_id),
            },
            None => {
                let (provider, model) = self.unavailable_session_identity(channel, chat_id);
                let can_switch = !provider.is_empty();
                let mut models = Vec::new();
                if can_switch {
                    models = self.paid_model_options();
                    if Self::web_scope_allowed(channel, chat_id) {
                        models.extend(self.web_model_options());
                    }
                }
                crate::thinking::LlmState {
                    revision,
                    model: crate::thinking::ModelState {
                        supported: can_switch,
                        provider,
                        model,
                        models,
                        unavailable_reason: can_switch.then(|| "invalid_selection".to_string()),
                    },
                    thinking: crate::thinking::ThinkingState::unsupported(
                        String::new(),
                        String::new(),
                    ),
                    search: Default::default(),
                }
            }
        }
    }

    /// 会话的 Web 选择（缓存优先，其次持久化）。
    ///
    /// 冷读回填与 setter 的缓存/版本发布在同一把会话变更闸门内（R24-07）：
    /// 读取期间不可能插入新选择，旧值也就不会在版本检查之后写回缓存。
    pub fn web_selection(&self, channel: &str, chat_id: &str) -> Option<WebSelection> {
        let _guard = self.session_mutation_guard();
        self.web_selection_locked(channel, chat_id)
    }

    /// 已持会话变更闸门的读取（setter/签票/插队复核沿用这条锁内路径，R24-07）。
    fn web_selection_locked(&self, channel: &str, chat_id: &str) -> Option<WebSelection> {
        let key = session_model_key(channel, chat_id);
        if let Some(selection) = self
            .session_web
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).cloned())
        {
            return Some(selection);
        }
        let value = self
            .load_session_selection(channel, chat_id)
            .ok()
            .flatten()?;
        let kind = value
            .get("kind")
            .and_then(|kind| kind.as_str())
            .unwrap_or("paid");
        if kind != "web" {
            return None;
        }
        let selection = parse_web_selection(&value).ok()?;
        if let Ok(mut cache) = self.session_web.lock() {
            cache.insert(key, selection.clone());
        }
        Some(selection)
    }

    /// 存在 kind=web 记录但解析失败（模型为空等）：调用方必须报错，不得回落付费。
    /// 调用方必须已持会话变更闸门（R24-07）。
    fn invalid_web_selection_locked(&self, channel: &str, chat_id: &str) -> bool {
        if self.web_selection_locked(channel, chat_id).is_some() {
            return false;
        }
        match self.load_session_selection(channel, chat_id) {
            Ok(Some(raw)) => raw.get("kind").and_then(|kind| kind.as_str()) == Some("web"),
            _ => false,
        }
    }

    /// 作用域门（§14.3 / §21.4）：只允许用户普通会话；bot/群成员/后台轮拒绝。
    pub fn web_scope_allowed(channel: &str, chat_id: &str) -> bool {
        let channel_ok = matches!(channel, "desktop" | "cli");
        let chat = chat_id.trim();
        channel_ok
            && !chat.is_empty()
            && !chat.starts_with("bot-")
            && !chat.starts_with("grp-")
            && !chat.starts_with("cron-")
            && !chat.starts_with("heartbeat")
    }

    /// 只读「选择身份」（不取厂商锁、不写库）：签票/落库在厂商闸门内复核用。
    ///
    /// 与 [`Self::session_route`] 的差别：Web 分支不做目录规范化（那需要厂商锁），
    /// 因此调用方应先用 `session_route` 完成规范化并持久化修正，再用本方法复核。
    pub fn session_selection_identity(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<SelectionIdentity, String> {
        let _guard = self.session_mutation_guard();
        self.session_selection_identity_locked(channel, chat_id)
    }

    /// 已持会话变更闸门的身份读取（R24-07）：签票/落库/插队复核沿用锁内路径，
    /// 不能再取同一把锁。
    pub fn session_selection_identity_locked(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<SelectionIdentity, String> {
        if let Some(selection) = self.web_selection_locked(channel, chat_id) {
            if !Self::web_scope_allowed(channel, chat_id) {
                return Err("当前会话不允许使用免费网页模型（仅限普通用户会话）".to_string());
            }
            return Ok(SelectionIdentity::Web {
                canonical: selection.model,
                effort: selection.effort,
                search: selection.search,
            });
        }
        if self.invalid_web_selection_locked(channel, chat_id) {
            return Err("保存的免费模型选择已失效，请重新选择".to_string());
        }
        match self.routed_session_entry(channel, chat_id) {
            Ok(Some(entry)) => Ok(SelectionIdentity::Paid {
                config_name: entry.config.name.clone(),
                model: entry.config.default_model.clone(),
                route_tag: Self::paid_route_tag(&entry.config),
            }),
            Ok(None) => Ok(SelectionIdentity::Default),
            Err(error) => Err(error),
        }
    }

    /// 当前选择的路由标签（与签票同一算法；不取厂商锁、不写库）。
    ///
    /// 插队消息在并入当前轮之前用它复核「点击时的目的地 == 现在仍是同一目的地」。
    pub fn current_route_tag(&self, channel: &str, chat_id: &str) -> Option<String> {
        let _guard = self.session_mutation_guard();
        self.current_route_tag_locked(channel, chat_id)
    }

    /// 已持会话变更闸门的路由标签读取（R24-07：插队复核在闸门内用它）。
    pub fn current_route_tag_locked(&self, channel: &str, chat_id: &str) -> Option<String> {
        match self
            .session_selection_identity_locked(channel, chat_id)
            .ok()?
        {
            SelectionIdentity::Web { canonical, .. } => {
                let (vendor, _) = parse_canonical_model(&canonical)?;
                Some(format!("web:{}:{}", vendor.id(), canonical))
            }
            SelectionIdentity::Paid { route_tag, .. } => Some(route_tag),
            SelectionIdentity::Default => self.live_route_tag(),
        }
    }

    /// 解析一轮的实际路由。Web 选择非法时返回错误（绝不静默回落付费）。
    pub fn session_route(&self, channel: &str, chat_id: &str) -> Result<SessionRoute, String> {
        if let Some(selection) = self.web_selection(channel, chat_id) {
            return self.web_route(channel, chat_id, selection);
        }
        match self.routed_session_entry(channel, chat_id) {
            Ok(Some(entry)) => Ok(SessionRoute::Paid {
                config: entry.config,
                provider: entry.provider,
            }),
            Ok(None) => Ok(SessionRoute::Default),
            Err(error) => Err(error),
        }
    }

    /// 会话覆盖优先；智能体默认模型只取本轮快照，不写入会话缓存，以便编辑后立即生效。
    fn routed_session_entry(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<Option<SessionModelEntry>, String> {
        if let Some(entry) = self.load_session_entry(channel, chat_id)? {
            return Ok(Some(entry));
        }
        self.bot_session_entry(channel, chat_id)
    }

    fn bot_session_entry(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<Option<SessionModelEntry>, String> {
        let Some(provider) = self
            .bots
            .upgrade()
            .and_then(|bots| bots.persona_for_chat(channel, chat_id))
            .and_then(|persona| persona.provider.clone())
        else {
            return Ok(None);
        };
        let config = provider
            .config_snapshot()
            .ok_or("智能体固定模型不可用，请在设置中检查模型和思考档位")?;
        Ok(Some(SessionModelEntry {
            config,
            provider,
            profile_params: false,
        }))
    }

    fn web_route(
        &self,
        channel: &str,
        chat_id: &str,
        mut selection: WebSelection,
    ) -> Result<SessionRoute, String> {
        let web = self
            .web_models
            .as_ref()
            .ok_or_else(|| "免费网页模型未启用".to_string())?;
        if !Self::web_scope_allowed(channel, chat_id) {
            return Err("当前会话不允许使用免费网页模型（仅限普通用户会话）".to_string());
        }
        let model = web.resolve(&selection.model).ok_or_else(|| {
            format!(
                "免费模型「{}」已不可用，请重新选择",
                rclaw_store::redact::safe_display_text(&selection.model, "未知模型")
            )
        })?;
        // 过期凭据不在这里硬拒绝：执行前由 WebModels 先尝试 refresh（已知到期先续期，
        // 失败才引导重登）；这里只拦「完全没有凭据」。
        // 用指纹缓存判定（不取厂商锁）：本函数常在会话变更锁内被调用，取厂商锁会成环。
        // 清言游客可聊（r1-P0-2）：Glm 无账号指纹也放行（发送身份走游客）；
        // 其余厂商保持「无凭据即拒绝」。
        if model.vendor() != WebVendor::Glm && web.account_fingerprint(model.vendor()).is_none() {
            return Err(format!("{} 尚未登录，请先完成登录", model.vendor().label()));
        }
        let effort = model.normalize_effort(selection.effort.as_deref());
        // §24.3 / §22.4：发送前按当前目录复核能力；保存值失效时**持久化修正**
        // （不是只在本次路由里掩盖），revision 递增会推动 UI 显示真实档位/开关。
        let search = selection.search && model.web_search;
        let effort_changed =
            selection.effort.is_some() && selection.effort.as_deref() != effort.as_deref();
        let search_changed = selection.search != search;
        // 规范化写入的结局（R21-07）：失配/写失败时不能继续返回**旧选择**算出的
        // 路由——签票/提交会拿到与 KV 不一致的候选。
        enum NormalizeOutcome {
            Applied,
            Skipped,
            Conflict,
        }
        let mut normalize_outcome = NormalizeOutcome::Applied;
        if effort_changed || search_changed {
            let observed = selection.clone();
            selection.effort = effort.clone();
            selection.search = search;
            // R19-10：CAS、缓存与 revision 必须在**同一把会话变更闸门**内完成。
            // 否则显式 setter 可以插在「写 KV 后、写缓存/版本前」：旧规范化恢复后
            // 覆盖缓存，又单独读写 revision，数据库/缓存/版本三者互相不一致。
            // 闸门内先复核 KV 仍是 observed；显式 setter 先赢则放弃本次修正。
            match self.session_mutation_guard() {
                Ok(_freeze) => {
                    // 闸门内读权威记录：既用于 observed 复核，也在失配时用最新值
                    // 纠正内存缓存（R22-07：旧缓存不能在下一次路由继续抢先生效）。
                    let latest_result = self.load_session_selection(channel, chat_id);
                    let latest = latest_result.as_ref().ok().cloned().flatten();
                    let still_observed = latest
                        .as_ref()
                        .map(|value| {
                            value.get("kind").and_then(|kind| kind.as_str()) == Some("web")
                                && value.get("model").and_then(|model| model.as_str())
                                    == Some(observed.model.as_str())
                                && value.get("effort").and_then(|effort| effort.as_str())
                                    == observed.effort.as_deref()
                                && value.get("search").and_then(|search| search.as_bool())
                                    == Some(observed.search)
                        })
                        .unwrap_or(false);
                    if !still_observed {
                        // 用权威值纠正缓存（R23-09）：只有**读成功**且明确非 web
                        // 才删除缓存；读失败不能据此删。
                        if latest_result.is_ok() {
                            let key = session_model_key(channel, chat_id);
                            let fresh = latest.as_ref().and_then(|value| {
                                (value.get("kind").and_then(|kind| kind.as_str()) == Some("web"))
                                    .then(|| parse_web_selection(value).ok())
                                    .flatten()
                            });
                            if let Ok(mut cache) = self.session_web.lock() {
                                match fresh {
                                    Some(selection) => {
                                        cache.insert(key, selection);
                                    }
                                    None => {
                                        cache.remove(&key);
                                    }
                                }
                            }
                        }
                        normalize_outcome = NormalizeOutcome::Conflict;
                    } else {
                        let persist_result =
                            self.persist_web_selection_if(channel, chat_id, &observed, &selection);
                        // revision 在**同一把闸门内**推进（R20-08）：CAS 成功即更新。
                        // 只在**实际写入成功**时推进（R15-05）。
                        match persist_result {
                            Ok(true) => {
                                let key = session_model_key(channel, chat_id);
                                let revision = self.session_revision(&key);
                                self.set_session_revision(&key, revision + 1);
                            }
                            // 无 store = 纯内存运行：没有可竞争的 setter，按跳过处理。
                            Ok(false) => {
                                if self.session_store.is_some() {
                                    normalize_outcome = NormalizeOutcome::Conflict;
                                } else {
                                    normalize_outcome = NormalizeOutcome::Skipped;
                                }
                            }
                            Err(error) => {
                                tracing::warn!(
                                    channel,
                                    chat_id,
                                    %error,
                                    "修正失效的模型档位/搜索开关失败"
                                );
                                normalize_outcome = NormalizeOutcome::Conflict;
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(channel, chat_id, %error, "会话变更闸门不可用，本次不修正档位");
                    normalize_outcome = NormalizeOutcome::Conflict;
                }
            }
            if search_changed {
                tracing::info!(
                    channel,
                    chat_id,
                    "联网搜索能力已撤销，本次按关闭发送并持久化修正"
                );
            }
            if effort_changed {
                tracing::info!(channel, chat_id, "思考档位已失效，回退默认档位并持久化修正");
            }
        }
        // 规范化没写成（期间被显式 setter 抢先/写入失败）：本次选择已不可信，
        // 让调用方重试，而不是返回旧快照算出的路由（R21-07）。
        if matches!(normalize_outcome, NormalizeOutcome::Conflict) {
            return Err("会话模型状态已更新，请重试".to_string());
        }
        Ok(SessionRoute::Web {
            search,
            model,
            effort,
        })
    }

    // 保留不可用账户的身份用于显示和显式切换，不暴露主控身份或思考档位。
    fn unavailable_session_identity(&self, channel: &str, chat_id: &str) -> (String, String) {
        if let Ok(Some(raw)) = self.load_session_selection(channel, chat_id) {
            let field = |name: &str, fallback: &str| {
                let value = raw[name]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .unwrap_or(fallback);
                rclaw_store::redact::safe_display_text(value, fallback).into_owned()
            };
            return (field("provider", "未知账户"), field("model", "未知模型"));
        }
        self.bots
            .upgrade()
            .and_then(|bots| bots.persona_for_chat(channel, chat_id))
            .and_then(|bot| {
                let provider = bot.def.provider.clone()?;
                let model = bot.def.model.clone().unwrap_or_else(|| "默认模型".into());
                Some((provider, model))
            })
            .unwrap_or_default()
    }

    /// 会话当前身份 `(provider, model)`（web 选择时 provider 是厂商 id）。
    fn session_identity(
        &self,
        channel: &str,
        chat_id: &str,
        fallback: Option<&ProviderConfig>,
    ) -> (String, String) {
        if let Some(selection) = self.web_selection_locked(channel, chat_id) {
            if let Some((vendor, _)) = parse_canonical_model(&selection.model) {
                return (vendor.id().to_string(), selection.model);
            }
        }
        match self.effective_session_config(channel, chat_id, fallback) {
            Some(config) => (config.name, config.default_model),
            None => self.unavailable_session_identity(channel, chat_id),
        }
    }

    fn web_llm_state(
        &self,
        channel: &str,
        chat_id: &str,
        revision: u64,
        selection: WebSelection,
    ) -> crate::thinking::LlmState {
        let web = self.web_models.as_ref();
        let Some(model) = web.and_then(|web| web.resolve(&selection.model)) else {
            // 免费功能关闭/模型下架：保留当前 Web 身份（厂商/模型/reason），
            // 同时仍列出真实付费选项，用户可从同一选择器切回付费（§12/§14.1）。
            let paid = self.paid_model_options();
            let parsed = rclaw_llm::web::catalog::parse_canonical(&selection.model);
            let (provider, reason) = match (&parsed, web.is_some()) {
                (Some((vendor, _)), true) => (vendor.id().to_string(), "model_removed"),
                (Some((vendor, _)), false) => (vendor.id().to_string(), "disabled"),
                (None, true) => (String::new(), "invalid_selection"),
                (None, false) => (String::new(), "disabled"),
            };
            return crate::thinking::LlmState {
                revision,
                model: crate::thinking::ModelState {
                    supported: !paid.is_empty(),
                    provider,
                    model: selection.model,
                    models: paid,
                    unavailable_reason: Some(reason.to_string()),
                },
                thinking: crate::thinking::ThinkingState::unsupported(String::new(), String::new()),
                search: Default::default(),
            };
        };
        let vendor = model.vendor();
        let current = model.normalize_effort(selection.effort.as_deref());
        let search = selection.search && model.web_search;
        let mut options = self.paid_model_options();
        if Self::web_scope_allowed(channel, chat_id) {
            options.extend(self.web_model_options());
        }
        // 清言游客可聊（方案 B）：桌面普通会话的清言选择不标 needs_login。
        let needs_login = web
            .map(|web| {
                !crate::web_models::chat_scope(vendor, channel)
                    && matches!(
                        web.login_state(vendor),
                        crate::web_models::LoginState::NeedsLogin
                    )
            })
            .unwrap_or(false);
        crate::thinking::LlmState {
            revision,
            model: crate::thinking::ModelState {
                supported: true,
                provider: vendor.id().to_string(),
                model: model.canonical.clone(),
                models: options,
                unavailable_reason: needs_login.then(|| "needs_login".to_string()),
            },
            thinking: crate::thinking::ThinkingState {
                supported: !model.thinking_levels.is_empty(),
                provider: vendor.id().to_string(),
                model: model.canonical.clone(),
                current,
                options: model
                    .thinking_levels
                    .iter()
                    .map(|value| crate::thinking::thinking_option(value))
                    .collect(),
            },
            search: crate::thinking::SearchState {
                supported: model.web_search,
                current: search,
            },
        }
    }

    fn load_session_selection(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<Option<serde_json::Value>, String> {
        let Some(store) = self.session_store.as_ref() else {
            return Ok(None);
        };
        store
            .journal()
            .kv_get(&rclaw_store::session::session_model_key(channel, chat_id))
            .map_err(|error| format!("读取会话模型失败: {error}"))
    }

    /// 无条件写入（调用方已持有会话变更闸门：`set_model`/`set_web_search` 等显式用户操作）。
    fn persist_web_selection(
        &self,
        channel: &str,
        chat_id: &str,
        selection: &WebSelection,
    ) -> Result<(), String> {
        let Some(store) = self.session_store.as_ref() else {
            return Ok(());
        };
        store
            .journal()
            .kv_set(
                &rclaw_store::session::session_model_key(channel, chat_id),
                &serde_json::json!({
                    "kind": "web",
                    "model": selection.model,
                    "effort": selection.effort,
                    "search": selection.search,
                }),
            )
            .map_err(|error| format!("保存会话模型失败: {error}"))?;
        if let Ok(mut cache) = self.session_web.lock() {
            cache.insert(
                rclaw_store::session::session_model_key(channel, chat_id),
                selection.clone(),
            );
        }
        Ok(())
    }

    /// 条件规范化写入（R15-05）：**原子 CAS**——比较与写入同一事务；期间
    /// 显式用户设置先赢则放弃。返回是否实际写入（调用方据此决定是否推进版本）。
    fn persist_web_selection_if(
        &self,
        channel: &str,
        chat_id: &str,
        expected: &WebSelection,
        corrected: &WebSelection,
    ) -> Result<bool, String> {
        let Some(store) = self.session_store.as_ref() else {
            return Ok(false);
        };
        let expected_json = serde_json::json!({
            "kind": "web",
            "model": expected.model,
            "effort": expected.effort,
            "search": expected.search,
        });
        let corrected_json = serde_json::json!({
            "kind": "web",
            "model": corrected.model,
            "effort": corrected.effort,
            "search": corrected.search,
        });
        let wrote = store
            .journal()
            .kv_compare_and_set(
                &rclaw_store::session::session_model_key(channel, chat_id),
                &expected_json,
                &corrected_json,
            )
            .map_err(|error| format!("保存会话模型失败: {error}"))?;
        if wrote {
            if let Ok(mut cache) = self.session_web.lock() {
                cache.insert(
                    rclaw_store::session::session_model_key(channel, chat_id),
                    corrected.clone(),
                );
            }
        }
        Ok(wrote)
    }

    /// 付费模型沿用已配置的搜索工具。开关按会话保存，切换模型或档位时不重置。
    pub(crate) fn paid_search_state(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> crate::thinking::SearchState {
        let supported =
            self.web_search_control.is_some() && Self::web_scope_allowed(channel, chat_id);
        let current = supported
            && self.session_store.as_ref().is_some_and(|store| {
                match store
                    .journal()
                    .kv_get(&format!("session-search/{channel}/{chat_id}"))
                {
                    Ok(None) => true,
                    Ok(Some(value)) => value.as_bool().unwrap_or(false),
                    Err(_) => false,
                }
            });
        crate::thinking::SearchState { supported, current }
    }

    /// 网页模型使用厂商原生搜索，付费模型控制当前会话的搜索工具。
    #[allow(clippy::too_many_arguments)]
    pub fn set_session_web_search_at(
        &self,
        channel: &str,
        chat_id: &str,
        enabled: bool,
        expected_provider: Option<&str>,
        expected_model: Option<&str>,
        expected_revision: Option<u64>,
        fallback: Option<&ProviderConfig>,
    ) -> Result<crate::thinking::LlmState, String> {
        let _mutation = self
            .config_mutation
            .lock()
            .map_err(|_| "配置修改锁已损坏，未修改搜索开关。".to_string())?;
        let key = session_model_key(channel, chat_id);
        let current_revision = self.session_revision(&key);
        if let Some(expected) = expected_revision {
            if expected != current_revision {
                return Err("状态已更新，请刷新后重试".into());
            }
        }
        let (current_provider, current_model) = self.session_identity(channel, chat_id, fallback);
        if let Some(expected) = expected_provider {
            if !expected.is_empty() && expected != current_provider {
                return Err("模型已切换，请刷新后重试".into());
            }
        }
        if let Some(expected) = expected_model {
            if !expected.is_empty() && expected != current_model {
                return Err("模型已切换，请刷新后重试".into());
            }
        }
        if self.invalid_web_selection_locked(channel, chat_id) {
            return Err("免费模型选择已失效，请重新选择模型".to_string());
        }
        let Some(mut selection) = self.web_selection_locked(channel, chat_id) else {
            if !self.paid_search_state(channel, chat_id).supported {
                return Err("当前会话未启用搜索服务".into());
            }
            let config = self
                .effective_session_config(channel, chat_id, fallback)
                .ok_or("读取当前模型失败")?;
            let store = self.session_store.as_ref().ok_or("会话存储不可用")?;
            store
                .journal()
                .kv_set(
                    &format!("session-search/{channel}/{chat_id}"),
                    &serde_json::json!(enabled),
                )
                .map_err(|error| format!("保存搜索设置失败: {error}"))?;
            let revision = self.set_session_revision(&key, current_revision + 1);
            return Ok(crate::thinking::LlmState {
                revision,
                model: self.session_model_state(channel, chat_id, &config),
                thinking: crate::thinking::state_from_config(&config),
                search: crate::thinking::SearchState {
                    supported: true,
                    current: enabled,
                },
            });
        };
        let model = self
            .web_models
            .as_ref()
            .and_then(|web| web.resolve(&selection.model))
            .ok_or_else(|| "免费模型已不可用".to_string())?;
        if enabled && !model.web_search {
            return Err(format!("{} 未声明联网搜索能力", model.label));
        }
        selection.search = enabled && model.web_search;
        self.persist_web_selection(channel, chat_id, &selection)?;
        if let Ok(mut cache) = self.session_web.lock() {
            cache.insert(key.clone(), selection.clone());
        }
        let revision = self.set_session_revision(&key, current_revision + 1);
        Ok(self.web_llm_state(channel, chat_id, revision, selection))
    }

    /// 首次向某厂商外发本会话历史前的一次性确认（按 chat × vendor × 账号指纹）。
    pub fn web_egress_fingerprint(
        &self,
        channel: &str,
        chat_id: &str,
        vendor: WebVendor,
    ) -> Option<String> {
        let store = self.session_store.as_ref()?;
        let key = format!("web_egress/{channel}/{chat_id}/{}", vendor.id());
        let value = store.journal().kv_get(&key).ok().flatten()?;
        value
            .get("fingerprint")
            .and_then(|fingerprint| fingerprint.as_str())
            .map(str::to_string)
    }

    /// 写入某会话的「首次外发」预览（含实际投影范围与账号代际）。
    pub fn set_egress_preview(
        &self,
        channel: &str,
        chat_id: &str,
        value: &serde_json::Value,
    ) -> Result<(), String> {
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| "会话存储未启用".to_string())?;
        let key = format!("web_egress_preview/{channel}/{chat_id}");
        let _guard = self.egress_lock.lock().ok();
        store
            .journal()
            .kv_set(&key, value)
            .map_err(|error| format!("保存外发预览失败: {error}"))
    }

    /// 条件发布预览（R25 P1）：单聊按票面会话见证（有行要求同一行；首发行要求
    /// 仍无行）在同一事务里写入，防止核过旧行后覆盖新预览。
    pub fn set_egress_preview_checked(
        &self,
        channel: &str,
        chat_id: &str,
        value: &serde_json::Value,
        expected_session: Option<i64>,
        must_be_absent: bool,
    ) -> Result<bool, String> {
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| "会话存储未启用".to_string())?;
        let key = format!("web_egress_preview/{channel}/{chat_id}");
        let _guard = self.egress_lock.lock().ok();
        store
            .journal()
            .kv_set_if_session(
                &key,
                value,
                channel,
                chat_id,
                expected_session,
                must_be_absent,
            )
            .map_err(|error| format!("保存外发预览失败: {error}"))
    }

    pub fn egress_preview(&self, channel: &str, chat_id: &str) -> Option<serde_json::Value> {
        let store = self.session_store.as_ref()?;
        let key = format!("web_egress_preview/{channel}/{chat_id}");
        store
            .journal()
            .kv_get(&key)
            .ok()
            .flatten()
            .filter(|value| !value.is_null())
            .filter(|value| value.get("taken").is_none())
    }

    /// 原子领取预览（读取并删除）：确认只允许发生一次。
    pub fn take_egress_preview(
        &self,
        channel: &str,
        chat_id: &str,
        expected_id: &str,
    ) -> Option<serde_json::Value> {
        let store = self.session_store.as_ref()?;
        let key = format!("web_egress_preview/{channel}/{chat_id}");
        // 领取 = 读预览 + 核会话行 + 写墓碑，在 store 的**同一事务**里完成
        //（R24 P1）：并发的会话删除/重建不能插在领取与墓碑之间。
        let _guard = self.egress_lock.lock().ok()?;
        if channel == "group" {
            // 群聊 scope 没有 SQLite session 行：按房间预览键原子领取（R25 P1）。
            store
                .journal()
                .kv_take_preview_if_key(&key, expected_id)
                .ok()
                .flatten()
        } else {
            store
                .journal()
                .kv_take_preview_if_session(&key, channel, chat_id, expected_id)
                .ok()
                .flatten()
        }
    }

    /// 当前会话行主键（预览冻结用）。`Ok(None)` = 会话不存在（首发前）；
    /// `Err` = 存储不可用/读失败（调用方必须 fail closed，不能当成「无会话」）。
    pub fn session_row_id(&self, channel: &str, chat_id: &str) -> Result<Option<i64>, String> {
        let Some(store) = self.session_store.as_ref() else {
            return Ok(None);
        };
        store
            .session_watermark(channel, chat_id)
            .map(|watermark| watermark.map(|watermark| watermark.row_id))
            .map_err(|error| format!("读取会话身份失败: {error}"))
    }

    /// 恢复被领取的预览（授权写失败/厂商闸门未通过时回滚）。
    ///
    /// 会话存在性 / 会话行身份 / 当前预览值 / 写回在 store 的**同一事务**里复核
    ///（R22 P1-04）：删除会话、同键重建、已有更新预览都不会被旧 JSON 覆盖；
    /// 读库失败向上返回，不再折叠成「会话已删除」。
    pub fn restore_egress_preview(
        &self,
        channel: &str,
        chat_id: &str,
        expected_id: &str,
        value: &serde_json::Value,
    ) -> Result<bool, String> {
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| "会话存储未启用".to_string())?;
        let key = format!("web_egress_preview/{channel}/{chat_id}");
        if value.get("preview_id").and_then(|id| id.as_str()) != Some(expected_id) {
            return Err("外发预览标识不一致".to_string());
        }
        let expected_session = value.get("session_row_id").and_then(|id| id.as_i64());
        let _guard = self.egress_lock.lock().ok();
        store
            .journal()
            .kv_restore_preview_if_session(
                &key,
                value,
                channel,
                chat_id,
                expected_session,
                expected_id,
            )
            .map_err(|error| format!("恢复外发预览失败: {error}"))
    }

    pub fn clear_egress_preview(&self, channel: &str, chat_id: &str) {
        let Some(store) = self.session_store.as_ref() else {
            return;
        };
        let key = format!("web_egress_preview/{channel}/{chat_id}");
        let _ = store.journal().kv_set(&key, &serde_json::Value::Null);
    }

    /// 完整确认：绑定账号指纹、凭据代际与实际投影摘要（§15.3/§17.3）。
    #[allow(clippy::too_many_arguments)]
    pub fn confirm_web_egress_full(
        &self,
        channel: &str,
        chat_id: &str,
        vendor: WebVendor,
        authorization_id: &str,
        fingerprint: &str,
        generation: u64,
        history_digest: &str,
        history_len: usize,
        payload_digest: &str,
        projection_digest: &str,
        history_seq: Option<&[i64]>,
        question_seq: Option<i64>,
        // 群聊拟发正文的摘要：发送入口按它判断「这条正文是否已被确认」（R6）。
        // 单聊/总结传空串。
        draft_digest: &str,
        // 群聊每席冻结的精确投影摘要（member_id → payload digest）：派发时逐席核对
        // 「发给这家厂商的到底是哪份字节」（R6）。单聊/总结传 None。
        seats: Option<&[(String, String)]>,
        // 首轮发送票据的 send_id（B06）：绑定后「内容相同的另一张票」不能再借用
        // 未建立授权。单聊必填；群聊/总结传空串。
        send_id: &str,
        // 确认时凭据的发布身份（R19-03）：跨重启接管历史授权时，用它证明
        // 「仍是同一份持久凭据」（代际数字在重启后重置，不能单独作证）。
        credential_publish_id: &str,
        // 群总结的目标席位（R3 P1-02）：同一厂商的另一个席位不能共用这次确认；
        // 单聊/成员轮传空串。
        member_id: &str,
        // 预览冻结的会话行身份（R24 P1）：授权写入与会话行在同一事务里复核，
        // 会话被删除/重建后不能再写授权。None = 首发前尚无会话行。
        expected_session: Option<i64>,
    ) -> Result<(), String> {
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| "会话存储未启用".to_string())?;
        let key = format!("web_egress/{channel}/{chat_id}/{}", vendor.id());
        // 确认写入与建立/代际推进共用 egress 锁：三者对同一份授权的更新互斥。
        let _guard = self.egress_lock.lock().ok();
        // 群聊预览 scope 尾部带 vendor（与 take 的 scope 一致），单聊不带
        //（R26 P1：群聊确认曾因查错墓碑键而必然失败）。
        let preview_key = if channel == "group" {
            format!("web_egress_preview/{channel}/{chat_id}/{}", vendor.id())
        } else {
            format!("web_egress_preview/{channel}/{chat_id}")
        };
        let session_scope = if channel == "group" {
            None
        } else {
            Some((channel, chat_id))
        };
        let written = store
            .journal()
            .kv_confirm_after_take(
                &key,
                &serde_json::json!({
                    "authorization_id": authorization_id,
                    "fingerprint": fingerprint,
                    "credential_publish_id": credential_publish_id,
                    "generation": generation,
                    "history_digest": history_digest,
                    "history_len": history_len,
                    "history_seq": history_seq,
                    "question_seq": question_seq,
                    "draft_digest": draft_digest,
                    "send_id": send_id,
                    "payload_digest": payload_digest,
                    "projection_digest": projection_digest,
                    "member_id": member_id,
                    "seats": seats.map(|entries| {
                        entries.iter().cloned().collect::<std::collections::BTreeMap<_, _>>()
                    }),
                    "established": false,
                }),
                &preview_key,
                authorization_id,
                session_scope,
                expected_session,
            )
            .map_err(|error| format!("保存外发确认失败: {error}"))?;
        if !written {
            return Err("会话记录已变化，请重新发送".to_string());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    /// 读取完整确认（groups 的旧确认只有 fingerprint，其余字段为 None）。
    /// 首个确认轮成功发送后置位：之后新增的历史属于后续轮次，无需再次确认。
    pub fn mark_web_egress_established(
        &self,
        channel: &str,
        chat_id: &str,
        vendor: WebVendor,
        expected_authorization_id: &str,
        expected_payload_digest: &str,
        expected_generation: u64,
        expected_fingerprint: &str,
    ) -> Result<(), String> {
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| "会话存储未启用".to_string())?;
        let key = format!("web_egress/{channel}/{chat_id}/{}", vendor.id());
        let _guard = self.egress_lock.lock().ok();
        let Some(original) = store.journal().kv_get(&key).ok().flatten() else {
            return Ok(());
        };
        let mut value = original.clone();
        if value.is_null() {
            return Ok(());
        }
        // 只标「本轮实际使用的这份授权」：并发新确认不被旧轮回执置位。
        let same_authorization = value.get("authorization_id").and_then(|id| id.as_str())
            == Some(expected_authorization_id);
        let same_payload = value
            .get("payload_digest")
            .and_then(|digest| digest.as_str())
            == Some(expected_payload_digest);
        let same_generation = value
            .get("generation")
            .and_then(|generation| generation.as_u64())
            == Some(expected_generation);
        let same_fingerprint = value
            .get("fingerprint")
            .and_then(|fingerprint| fingerprint.as_str())
            == Some(expected_fingerprint);
        if !same_authorization
            || expected_authorization_id.is_empty()
            || !same_payload
            || expected_payload_digest.is_empty()
            || !same_generation
            || !same_fingerprint
        {
            return Ok(());
        }
        if let Some(object) = value.as_object_mut() {
            object.insert("established".into(), serde_json::Value::Bool(true));
        }
        // CAS 写回（同前）：读改之间键被批删/并发改动则失败，不复活旧键。
        match store.journal().kv_compare_and_set(&key, &original, &value) {
            Ok(true) => Ok(()),
            Ok(false) => Err("保存外发确认状态失败: 授权状态已变化".to_string()),
            Err(error) => Err(format!("保存外发确认状态失败: {error}")),
        }
    }

    /// 同账号续期后推进授权代际：只有仍是原授权且代际未变时才 CAS。
    /// 返回 false 表示授权已被替换/清除，本次发送必须拒绝。
    #[allow(clippy::too_many_arguments)]
    pub fn advance_egress_generation(
        &self,
        channel: &str,
        chat_id: &str,
        vendor: WebVendor,
        authorization_id: &str,
        expected_generation: u64,
        new_generation: u64,
        // 已验证的同账号续期要在同一 CAS 里更新发布身份（R20-02）：只改数字
        // 会让绑定保留旧发布身份，下次重启把合法续期误判成「另一份凭据」。
        new_publish_id: Option<&str>,
    ) -> bool {
        let Some(store) = self.session_store.as_ref() else {
            return false;
        };
        let key = format!("web_egress/{channel}/{chat_id}/{}", vendor.id());
        let _guard = match self.egress_lock.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };
        let Some(original) = store.journal().kv_get(&key).ok().flatten() else {
            return false;
        };
        let mut value = original.clone();
        if value.is_null() {
            return false;
        }
        let same_id =
            value.get("authorization_id").and_then(|id| id.as_str()) == Some(authorization_id);
        let same_generation = value
            .get("generation")
            .and_then(|generation| generation.as_u64())
            == Some(expected_generation);
        if !same_id || !same_generation {
            return false;
        }
        if let Some(object) = value.as_object_mut() {
            object.insert("generation".into(), serde_json::Value::from(new_generation));
            if let Some(publish) = new_publish_id.filter(|publish| !publish.is_empty()) {
                object.insert(
                    "credential_publish_id".into(),
                    serde_json::Value::from(publish),
                );
            }
        }
        // CAS 写回：读取与写回之间批删可能已把键清掉——按整值比较原子写回，
        // 键消失 / 被改一律失败，已删除会话的授权键不再被迟到的写入复活。
        store
            .journal()
            .kv_compare_and_set(&key, &original, &value)
            .unwrap_or(false)
    }

    /// 跨重启接管历史授权（R19-03）：持久代际数字在重启后从启动值重新登记，
    /// 与绑定里上一进程的代际必然不等。只有「授权 ID 未替换 + 账号指纹一致 +
    /// 持久凭据发布身份一致」才把绑定的代际改写为当前代际；换号/轮换/替换都拒绝。
    #[allow(clippy::too_many_arguments)]
    pub fn takeover_egress_generation(
        &self,
        channel: &str,
        chat_id: &str,
        vendor: WebVendor,
        authorization_id: &str,
        expected_generation: u64,
        new_generation: u64,
        expected_fingerprint: &str,
        expected_publish_id: &str,
    ) -> bool {
        let Some(store) = self.session_store.as_ref() else {
            return false;
        };
        if expected_publish_id.is_empty() {
            return false;
        }
        let key = format!("web_egress/{channel}/{chat_id}/{}", vendor.id());
        let _guard = match self.egress_lock.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };
        let Some(original) = store.journal().kv_get(&key).ok().flatten() else {
            return false;
        };
        let mut value = original.clone();
        if value.is_null() {
            return false;
        }
        let same = |field: &str, expected: &str| {
            value.get(field).and_then(|value| value.as_str()) == Some(expected)
        };
        if !same("authorization_id", authorization_id)
            || !same("fingerprint", expected_fingerprint)
            || !same("credential_publish_id", expected_publish_id)
            || expected_fingerprint.is_empty()
            || value.get("generation").and_then(|value| value.as_u64()) != Some(expected_generation)
        {
            return false;
        }
        if let Some(object) = value.as_object_mut() {
            object.insert("generation".into(), serde_json::Value::from(new_generation));
        }
        // CAS 写回：读取与写回之间批删可能已把键清掉——按整值比较原子写回，
        // 键消失 / 被改一律失败，已删除会话的授权键不再被迟到的写入复活。
        store
            .journal()
            .kv_compare_and_set(&key, &original, &value)
            .unwrap_or(false)
    }

    pub fn web_egress_binding(
        &self,
        channel: &str,
        chat_id: &str,
        vendor: WebVendor,
    ) -> Option<serde_json::Value> {
        let store = self.session_store.as_ref()?;
        let key = format!("web_egress/{channel}/{chat_id}/{}", vendor.id());
        store.journal().kv_get(&key).ok().flatten()
    }

    /// 记录确认（保存账号指纹；换号/清除凭据后指纹变化会再次要求确认）。
    pub fn confirm_web_egress(
        &self,
        channel: &str,
        chat_id: &str,
        vendor: WebVendor,
        fingerprint: &str,
    ) -> Result<(), String> {
        let store = self
            .session_store
            .as_ref()
            .ok_or_else(|| "会话存储未启用".to_string())?;
        let key = format!("web_egress/{channel}/{chat_id}/{}", vendor.id());
        store
            .journal()
            .kv_set(&key, &serde_json::json!({ "fingerprint": fingerprint }))
            .map_err(|error| format!("保存外发确认失败: {error}"))
    }

    /// 普通 chat 的独立 provider（没有覆盖时 None，调用方回落到主 provider）。
    /// 智能体会话必须用 [`Self::bot_session_override`] 区分没有覆盖和覆盖失效。
    ///
    /// 只读缓存/持久化；构建失败（例如旧模型已从配置删除）记录告警并返回 None，
    /// 不让一轮对话因为过期的会话选择而失败。
    pub fn session_provider(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Option<Arc<dyn rclaw_llm::Provider>> {
        let key = session_model_key(channel, chat_id);
        if let Ok(cache) = self.session_models.lock() {
            if let Some(entry) = cache.get(&key) {
                return Some(entry.provider.clone());
            }
        }
        // Web 选择不走付费 provider：后台/辅助轮由调用方使用各自路由。
        if self.web_selection(channel, chat_id).is_some() {
            return None;
        }
        let _guard = match self.config_mutation.lock() {
            Ok(guard) => guard,
            Err(_) => return None,
        };
        match self.load_session_entry(channel, chat_id) {
            Ok(Some(entry)) => {
                let provider = entry.provider.clone();
                if let Ok(mut cache) = self.session_models.lock() {
                    cache.insert(key, entry);
                }
                Some(provider)
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(
                    channel,
                    chat_id,
                    %error,
                    "会话模型覆盖不可用，回退到默认 provider"
                );
                None
            }
        }
    }

    /// 智能体交接没有普通用户提交票据。直接读取已保存的覆盖，失败时让本轮明确拒绝，
    /// 绝不能把「覆盖失效」当作「跟随智能体」而改投另一账户。
    pub(crate) fn bot_session_override(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<Option<Arc<dyn rclaw_llm::Provider>>, String> {
        let _guard = self.session_mutation_guard()?;
        self.load_session_entry(channel, chat_id)
            .map(|entry| entry.map(|entry| entry.provider))
            .map_err(|_| "智能体会话模型不可用，请重新选择模型。".to_string())
    }

    /// 设置某会话的模型（不写 rclaw.toml，不影响其它会话）。
    #[allow(clippy::too_many_arguments)]
    pub fn set_session_model_at(
        &self,
        channel: &str,
        chat_id: &str,
        model: &str,
        expected_provider: Option<&str>,
        expected_model: Option<&str>,
        expected_revision: Option<u64>,
        fallback: Option<&ProviderConfig>,
    ) -> Result<crate::thinking::LlmState, String> {
        let _mutation = self
            .config_mutation
            .lock()
            .map_err(|_| "配置修改锁已损坏，未切换模型。".to_string())?;
        let key = session_model_key(channel, chat_id);
        let current_revision = self.session_revision(&key);
        if let Some(expected) = expected_revision {
            if expected != current_revision {
                return Err("状态已更新，请刷新后重试".into());
            }
        }
        // 预期身份校验统一在两条路由之前：web 选择时身份是（厂商 id, canonical），
        // 付费会话时是（provider 名, 模型名）——否则「web 选择切付费」会拿付费
        // 兜底配置去比厂商身份，必然失配拒绝（12-09 用户实测：无法选付费模型）。
        let (current_provider, current_model) = self.session_identity(channel, chat_id, fallback);
        if let Some(expected) = expected_provider {
            if !expected.is_empty() && expected != current_provider {
                return Err("模型已切换，请刷新后重试".into());
            }
        }
        if let Some(expected) = expected_model {
            if !expected.is_empty() && expected != current_model {
                return Err("模型已切换，请刷新后重试".into());
            }
        }
        // 免费网页模型：与付费 provider 完全独立的路由。
        if let Some(web) = self.web_models.as_ref() {
            if let Some(entry) = web.resolve(model) {
                if !Self::web_scope_allowed(channel, chat_id) {
                    return Err("当前会话不允许使用免费网页模型（仅限普通用户会话）".to_string());
                }
                // 清言游客可聊（方案 B）：桌面普通会话未登录也能选清言（发送
                // 走 glm.rs 游客 token）；登录是增强而非门槛。其余厂商照旧。
                let glm_guest_ok = crate::web_models::chat_scope(entry.vendor(), channel);
                if !glm_guest_ok
                    && web.login_state(entry.vendor()) != crate::web_models::LoginState::Ready
                {
                    return Err(format!(
                        "{} 尚未登录：请先在模型菜单里点「登录」，完成后再选择",
                        entry.vendor().label()
                    ));
                }
                let selection = WebSelection {
                    model: entry.canonical.clone(),
                    effort: entry.default_thinking.clone(),
                    search: false,
                };
                self.persist_web_selection(channel, chat_id, &selection)?;
                if let Ok(mut cache) = self.session_models.lock() {
                    cache.remove(&key);
                }
                if let Ok(mut cache) = self.session_web.lock() {
                    cache.insert(key.clone(), selection.clone());
                }
                let revision = self.set_session_revision(&key, current_revision + 1);
                return Ok(self.web_llm_state(channel, chat_id, revision, selection));
            }
        }
        // 只有显式换模型可从失效的固定账户恢复；调档仍必须拿到当前真实配置。
        let current = self.effective_session_config(channel, chat_id, fallback);
        let (config, provider) = self.build_session_provider(model, None, current.as_ref())?;
        self.persist_session_selection(
            channel,
            chat_id,
            &config.name,
            &config.base_url,
            model,
            None,
            true,
        )?;
        if let Ok(mut cache) = self.session_web.lock() {
            cache.remove(&key);
        }
        if let Ok(mut cache) = self.session_models.lock() {
            cache.insert(
                key.clone(),
                SessionModelEntry {
                    config: config.clone(),
                    provider,
                    profile_params: true,
                },
            );
        }
        let revision = self.set_session_revision(&key, current_revision + 1);
        Ok(crate::thinking::LlmState {
            revision,
            model: self.session_model_state(channel, chat_id, &config),
            thinking: crate::thinking::state_from_config(&config),
            search: self.paid_search_state(channel, chat_id),
        })
    }

    /// 设置某会话的思考强度（不写 rclaw.toml，不影响其它会话）。
    #[allow(clippy::too_many_arguments)]
    pub fn set_session_thinking_at(
        &self,
        channel: &str,
        chat_id: &str,
        value: &str,
        expected_provider: Option<&str>,
        expected_model: Option<&str>,
        expected_revision: Option<u64>,
        fallback: Option<&ProviderConfig>,
    ) -> Result<crate::thinking::LlmState, String> {
        let _mutation = self
            .config_mutation
            .lock()
            .map_err(|_| "配置修改锁已损坏，未修改思考强度。".to_string())?;
        let key = session_model_key(channel, chat_id);
        let current_revision = self.session_revision(&key);
        if let Some(expected) = expected_revision {
            if expected != current_revision {
                return Err("状态已更新，请刷新后重试".into());
            }
        }
        if self.invalid_web_selection_locked(channel, chat_id) {
            return Err("免费模型选择已失效，请重新选择模型".to_string());
        }
        if let Some(mut selection) = self.web_selection_locked(channel, chat_id) {
            let (current_provider, current_model) =
                self.session_identity(channel, chat_id, fallback);
            if let Some(expected) = expected_provider {
                if !expected.is_empty() && expected != current_provider {
                    return Err("模型已切换，请刷新后重试".into());
                }
            }
            if let Some(expected) = expected_model {
                if !expected.is_empty() && expected != current_model {
                    return Err("模型已切换，请刷新后重试".into());
                }
            }
            let entry = self
                .web_models
                .as_ref()
                .and_then(|web| web.resolve(&selection.model))
                .ok_or_else(|| "免费模型已不可用".to_string())?;
            let next = if matches!(value, "default" | "") {
                entry.default_thinking.clone()
            } else {
                if !entry.accepts_effort(value) {
                    return Err(format!("模型「{}」不支持思考强度「{value}」", entry.label));
                }
                Some(value.to_string())
            };
            selection.effort = next;
            self.persist_web_selection(channel, chat_id, &selection)?;
            if let Ok(mut cache) = self.session_web.lock() {
                cache.insert(key.clone(), selection.clone());
            }
            let revision = self.set_session_revision(&key, current_revision + 1);
            return Ok(self.web_llm_state(channel, chat_id, revision, selection));
        }
        let current = self
            .effective_session_config(channel, chat_id, fallback)
            .ok_or_else(|| "读取当前模型失败".to_string())?;
        check_expected_identity(&current, expected_provider, expected_model)?;
        // 旧窗口/旧排队 IPC 可能仍传 hy4 系列的 low：与恢复路径同口径归一到 high。
        let normalized_value =
            crate::thinking::normalize_effort_for_model(&current.default_model, value);
        let value = normalized_value.as_str();
        let options = crate::thinking::options_for(&current);
        if !options.iter().any(|option| option.value == value) {
            return Err(format!(
                "当前模型「{}」不支持思考强度「{value}」",
                current.default_model
            ));
        }
        // 调档只保留**当前 live** 的 provider 配置、凭据与端点，仅覆盖思考字段；
        // 不再从磁盘重读条目（否则配置迁移后会用新凭据请求旧地址）。
        let profile_params = self
            .session_models
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).map(|entry| entry.profile_params))
            .unwrap_or_else(|| {
                self.bots
                    .upgrade()
                    .and_then(|bots| bots.persona_for_chat(channel, chat_id))
                    .is_some_and(|bot| bot.def.model.is_some())
            });
        let model = current.default_model.clone();
        let config = self.apply_session_reasoning(current.clone(), value)?;
        let provider: Arc<dyn rclaw_llm::Provider> = Arc::from(
            rclaw_llm::build_provider(config.clone())
                .map_err(|error| format!("切换思考强度失败（未改动）：{error}"))?,
        );
        self.persist_session_selection(
            channel,
            chat_id,
            &config.name,
            &config.base_url,
            &model,
            Some(value),
            profile_params,
        )?;
        if let Ok(mut cache) = self.session_models.lock() {
            cache.insert(
                key.clone(),
                SessionModelEntry {
                    config: config.clone(),
                    provider,
                    profile_params,
                },
            );
        }
        let revision = self.set_session_revision(&key, current_revision + 1);
        Ok(crate::thinking::LlmState {
            revision,
            model: self.session_model_state(channel, chat_id, &config),
            thinking: crate::thinking::state_from_config(&config),
            search: self.paid_search_state(channel, chat_id),
        })
    }

    /// 会话删除/清空后丢弃进程内缓存并删除持久化 kv。与基线一致：缓存失效、
    /// revision 推进与 kv 删除在**同一把** `config_mutation` 锁内完成——若分两段，
    /// 两段之间并发保存的同键模型设置会被随后的 kv_delete 删掉，而缓存还留着它。
    pub fn forget_session_model(&self, channel: &str, chat_id: &str) {
        let _guard = self.config_mutation.lock();
        self.forget_session_model_cached_only_locked(channel, chat_id);
        let key = rclaw_store::session::session_model_key(channel, chat_id);
        if let Some(store) = self.session_store.as_ref() {
            if let Err(error) = store
                .journal()
                .kv_delete(&format!("session-search/{channel}/{chat_id}"))
            {
                tracing::warn!(%error, "删除会话搜索设置失败");
            }
            if let Err(error) = store.journal().kv_delete(&key) {
                tracing::warn!(%error, "删除会话模型 kv 失败");
            }
        }
    }

    /// 只丢弃进程内缓存并推进 revision，不动持久化 kv。批量清空的级联用：删除事务
    /// 已把模型 kv 随会话一并删除，逐键 `kv_delete` 是无条件的——批量期间同键重建
    /// 的新记录可能刚写了自己的模型选择，再删一次会误删。
    pub fn forget_session_model_cached_only(&self, channel: &str, chat_id: &str) {
        let _guard = self.config_mutation.lock();
        self.forget_session_model_cached_only_locked(channel, chat_id);
    }

    /// [`Self::forget_session_model_cached_only`] 的持锁版（调用方已持
    /// `config_mutation`）。
    fn forget_session_model_cached_only_locked(&self, channel: &str, chat_id: &str) {
        let key = session_model_key(channel, chat_id);
        if let Ok(mut cache) = self.session_models.lock() {
            cache.remove(&key);
        }
        if let Ok(mut cache) = self.session_web.lock() {
            cache.remove(&key);
        }
        // 删除后保留一个更高的 revision：已打开的窗口下一次 GET 能应用默认状态，
        // 而不是被旧的更大 revision 拦住。
        let current = self.session_revision(&key);
        if let Ok(mut revisions) = self.session_revisions.lock() {
            revisions.insert(key.clone(), current + 1);
        }
    }

    pub fn forget_all_session_models(&self) {
        let _guard = self.config_mutation.lock();
        self.forget_all_session_models_locked();
    }

    /// 全清路径：调用方已持 `config_mutation`（见 [`Self::session_mutation_guard`]）。
    pub fn forget_all_session_models_locked(&self) {
        self.invalidate_all_session_models_locked();
        if let Some(store) = self.session_store.as_ref() {
            if let Err(error) = store.delete_all_session_models() {
                tracing::warn!(%error, "清空会话模型 kv 失败");
            }
        }
    }

    /// 全清路径的「提交状态未知」分支：只丢弃进程内缓存并推进 epoch，让下一次
    /// 冷读按数据库实际状态恢复；**不删**持久化 KV——主事务可能没有提交，删了
    /// 会丢掉仍然有效的模型设置。调用方已持 `config_mutation`。
    pub fn invalidate_all_session_models_locked(&self) {
        if let Ok(mut cache) = self.session_models.lock() {
            cache.clear();
        }
        if let Ok(mut cache) = self.session_web.lock() {
            cache.clear();
        }
        let next_epoch = self
            .session_revisions
            .lock()
            .map(|revisions| {
                revisions
                    .values()
                    .copied()
                    .max()
                    .unwrap_or(0)
                    .max(self.session_epoch.load(Ordering::SeqCst))
                    + 1
            })
            .unwrap_or_else(|_| self.session_epoch.load(Ordering::SeqCst) + 1);
        self.session_epoch.store(next_epoch, Ordering::SeqCst);
        if let Ok(mut revisions) = self.session_revisions.lock() {
            revisions.clear();
        }
    }

    /// 读取某个 provider 条目的配置（不写盘、不构造 live provider）；供会话页
    /// 在 bot 固定 provider 上显示默认模型/档位。
    pub fn provider_config_for(&self, name: &str) -> Result<ProviderConfig, String> {
        let snapshot = std::fs::read_to_string(&self.config_path).map_err(|error| {
            format!(
                "读取 rclaw.toml 失败（{}）：{error}",
                self.config_path.display()
            )
        })?;
        let factory = self
            .provider_factory
            .as_ref()
            .ok_or_else(|| "配置事务未启用，无法读取 provider".to_string())?;
        factory(name, &snapshot, None)
    }

    fn session_revision(&self, key: &str) -> u64 {
        self.session_revisions
            .lock()
            .ok()
            .and_then(|revisions| revisions.get(key).copied())
            .unwrap_or_else(|| self.session_epoch.load(Ordering::SeqCst))
    }

    fn set_session_revision(&self, key: &str, revision: u64) -> u64 {
        if let Ok(mut revisions) = self.session_revisions.lock() {
            revisions.insert(key.to_string(), revision);
        }
        revision
    }

    fn effective_session_config(
        &self,
        channel: &str,
        chat_id: &str,
        fallback: Option<&ProviderConfig>,
    ) -> Option<ProviderConfig> {
        let key = session_model_key(channel, chat_id);
        let bot = self
            .bots
            .upgrade()
            .and_then(|bots| bots.persona_for_chat(channel, chat_id))
            .is_some();
        if !bot || self.session_store.is_none() {
            if let Ok(cache) = self.session_models.lock() {
                if let Some(entry) = cache.get(&key) {
                    return Some(entry.config.clone());
                }
            }
        }
        match self.load_session_entry(channel, chat_id) {
            Ok(Some(entry)) => {
                let config = entry.config.clone();
                if let Ok(mut cache) = self.session_models.lock() {
                    cache.insert(key, entry);
                }
                return Some(config);
            }
            Ok(None) => {}
            // 例如同步来的账户在本机不存在。发送会拒绝该选择，界面也只允许明确改选。
            Err(_) => return None,
        }
        // 与发送使用同一份 live provider。固定模型失效时不能调档并写入主控账户。
        match self.bot_session_entry(channel, chat_id) {
            Ok(Some(entry)) => Some(entry.config),
            Ok(None) => fallback
                .cloned()
                .or_else(|| self.provider.current_config().ok()),
            Err(_) => None,
        }
    }

    fn load_session_entry(
        &self,
        channel: &str,
        chat_id: &str,
    ) -> Result<Option<SessionModelEntry>, String> {
        let Some(store) = self.session_store.as_ref() else {
            return Ok(None);
        };
        let Some(value) = store
            .journal()
            .kv_get(&rclaw_store::session::session_model_key(channel, chat_id))
            .map_err(|error| format!("读取会话模型失败: {error}"))?
        else {
            return Ok(None);
        };
        if value.get("kind").and_then(|kind| kind.as_str()) == Some("web") {
            return Err("该会话使用免费网页模型，不是付费 provider".to_string());
        }
        let model = value
            .get("model")
            .and_then(|model| model.as_str())
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| "会话模型记录缺少 model".to_string())?;
        let effort = value
            .get("effort")
            .and_then(|effort| effort.as_str())
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
            .map(str::to_string);
        let provider_name = value
            .get("provider")
            .and_then(|provider| provider.as_str())
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
            .ok_or_else(|| "会话模型记录缺少 provider".to_string())?;
        let base_url = if value["use_local_endpoint"] == true {
            None
        } else {
            Some(
                value
                    .get("base_url")
                    .and_then(|url| url.as_str())
                    .map(str::trim)
                    .filter(|url| !url.is_empty())
                    .ok_or_else(|| "会话模型记录缺少 base_url".to_string())?,
            )
        };
        let profile_params = value
            .get("profile")
            .and_then(|flag| flag.as_bool())
            .ok_or_else(|| "会话模型记录缺少 profile".to_string())?;
        let (config, provider) = self.build_session_from_saved_provider(
            provider_name,
            base_url,
            model,
            effort.as_deref(),
            profile_params,
        )?;
        // 历史会话 KV 里的旧档位（如 hy4 系列的 low）在恢复时归一为当前值域，
        // 并 CAS 写回 KV——load_session_entry 被多处只读路径（锁外 session_route /
        // 身份复核）调用，不能用无条件 kv_set 覆盖并发 set_session_thinking_at
        // 或删除后复活的旧记录（dsh hyflash r1 P0 / r2 P2）。
        let normalized_effort = effort
            .as_deref()
            .map(|value| crate::thinking::normalize_effort_for_model(model, value));
        if normalized_effort != effort {
            let mut updated = value.clone();
            if let Some(object) = updated.as_object_mut() {
                object.insert(
                    "effort".into(),
                    match normalized_effort.as_deref() {
                        Some(effort) => serde_json::Value::String(effort.to_string()),
                        None => serde_json::Value::Null,
                    },
                );
            }
            let key = rclaw_store::session::session_model_key(channel, chat_id);
            match store.journal().kv_compare_and_set(&key, &value, &updated) {
                Ok(true) => {}
                Ok(false) => {
                    tracing::debug!("历史会话档位归一写回跳过：KV 已被并发修改或删除");
                }
                Err(error) => {
                    tracing::warn!(%error, "归一化历史会话档位后写回失败（仍按归一值恢复）");
                }
            }
        }
        Ok(Some(SessionModelEntry {
            config,
            provider,
            profile_params,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn persist_session_selection(
        &self,
        channel: &str,
        chat_id: &str,
        provider: &str,
        base_url: &str,
        model: &str,
        effort: Option<&str>,
        profile_params: bool,
    ) -> Result<(), String> {
        let Some(store) = self.session_store.as_ref() else {
            return Ok(());
        };
        store
            .journal()
            .kv_set(
                &rclaw_store::session::session_model_key(channel, chat_id),
                &serde_json::json!({
                    "kind": "paid",
                    "provider": provider,
                    "base_url": base_url,
                    "model": model,
                    "effort": effort,
                    "profile": profile_params
                }),
            )
            .map_err(|error| format!("保存会话模型失败: {error}"))
    }

    fn check_session_window(&self, profile: &ModelProfile) -> Result<(), String> {
        let Some((threshold, tail)) = self.session_budget else {
            return Ok(());
        };
        let usable = profile
            .context_length
            .saturating_sub(profile.max_tokens as usize);
        if threshold > usable || tail > usable {
            return Err(format!(
                "无法切换到「{}」：启动期压缩预算（阈值 {threshold} / 尾窗 {tail}）                 超过该模型可用输入窗口 {usable}；请调低 [agent] compression_threshold_tokens /                  compression_tail_token_budget 或主 context_length",
                profile.model
            ));
        }
        Ok(())
    }

    fn apply_session_reasoning(
        &self,
        mut base: ProviderConfig,
        value: &str,
    ) -> Result<ProviderConfig, String> {
        let normalized = crate::thinking::normalize_effort_for_model(&base.default_model, value);
        let value = normalized.as_str();
        if !crate::thinking::options_for(&base)
            .iter()
            .any(|option| option.value == value)
        {
            return Err(format!(
                "当前模型「{}」不支持思考强度「{value}」",
                base.default_model
            ));
        }
        base.reasoning =
            crate::thinking::reasoning_for(value).ok_or_else(|| "未知思考强度".to_string())?;
        Ok(base)
    }

    /// 从**已保存/已生效的 provider 条目**重建会话 provider：保留该条目的端点与
    /// 账户，只覆盖模型（profile 模型同时覆盖 profile 参数）与思考字段。
    #[allow(clippy::too_many_arguments)]
    fn build_session_from_saved_provider(
        &self,
        provider_name: &str,
        base_url: Option<&str>,
        model: &str,
        effort: Option<&str>,
        profile_params: bool,
    ) -> Result<(ProviderConfig, Arc<dyn rclaw_llm::Provider>), String> {
        // v2.8.74 及之前会话可能保存了 hy4 系列的 low 档；恢复/重建时先归一到
        // 当前值域（high），再走 options 校验与 profile 覆盖（dsh hyflash r1 P0）。
        let normalized_effort =
            effort.map(|value| crate::thinking::normalize_effort_for_model(model, value));
        let effort = normalized_effort.as_deref();
        let snapshot = std::fs::read_to_string(&self.config_path).map_err(|error| {
            format!(
                "读取 rclaw.toml 失败（{}）：{error}",
                self.config_path.display()
            )
        })?;
        let factory = self
            .provider_factory
            .as_ref()
            .ok_or_else(|| "配置事务未启用，无法重建会话模型".to_string())?;
        let mut config = if profile_params {
            let Some(profile) = resolve_model_spec(model) else {
                return Err(format!("不支持的模型「{model}」"));
            };
            self.check_session_window(profile)?;
            if let Some(effort) = effort {
                if !crate::thinking::options_for_model(profile.model)
                    .iter()
                    .any(|option| option.value == effort)
                {
                    return Err(format!(
                        "模型「{}」不支持思考强度「{effort}」",
                        profile.model
                    ));
                }
            }
            let (thinking, reasoning_effort) = match effort {
                Some("disabled") => ("disabled", ""),
                // 开关型模型的「开启」：只翻 thinking 开关、不带档位——「enabled」
                // 不是任何厂商接受的档位值，写成 reasoning_effort 会被构造期值域
                // 校验拒绝（千问 3.5/3.7、Kimi K2.x、混元 hy3 走这条路）。
                Some("enabled") => ("enabled", ""),
                Some(effort) => ("enabled", effort),
                None => (profile.thinking, profile.reasoning_effort),
            };
            let over = ProviderProfileOverride {
                model: profile.model,
                media_wire: profile.media_wire,
                thinking,
                reasoning_effort,
                reasoning_field: profile.reasoning_field,
                max_tokens_key: profile.max_tokens_key,
                max_tokens: profile.max_tokens,
            };
            // 保留条目自己的 base_url（不再套官方 URL）；初始选模型时已经校验过同源。
            factory(provider_name, &snapshot, Some(&over))?
        } else {
            let mut base = factory(provider_name, &snapshot, None)?;
            base.default_model = model.to_string();
            if let Some(effort) = effort {
                base = self.apply_session_reasoning(base, effort)?;
            }
            base
        };
        // 恢复时以当前条目为凭据来源，保存的端点必须与当前条目同源，否则拒绝
        // （避免把迁移后的新凭据发到旧地址）。旧版 KV 没有端点时，profile 模型
        // 仍要求官方多区域端点同源 + Bearer，并沿用条目自己的官方 URL。
        // profile 覆盖路径还要求条目能力族与模型一致：官方域名 + 显式写错 flavor
        //（如 generic）会让运行期按错误方言发请求（qwen4 发 thinking 对象而非
        // reasoning_effort），恢复时必须拒绝（2026-12-16 dsh r7 P2）。
        if profile_params {
            if let Some(profile) = resolve_model_spec(model) {
                if config.flavor != profile_flavor(profile) {
                    return Err(format!(
                        "会话模型已失效：provider「{provider_name}」的能力族与模型「{}」不匹配",
                        profile.model
                    ));
                }
            }
        }
        if let Some(base_url) = base_url {
            if !same_origin(&config.base_url, base_url) {
                return Err(format!(
                    "会话模型已失效：保存的端点与 provider「{provider_name}」当前条目不同源"
                ));
            }
            config.base_url = base_url.to_string();
        } else if let Some(profile) = resolve_model_spec(model) {
            // 官方多区域端点（含国际站）都算满足约束：满足时沿用条目自己的 URL
            //（key 与区域绑定），不再强制回 canonical（dsh r1）。
            if !same_origin_official(&config.base_url, profile)
                || config.flavor != profile_flavor(profile)
                || !matches!(config.auth, rclaw_llm::AuthScheme::Bearer)
            {
                return Err(format!(
                    "会话模型已失效：provider「{provider_name}」当前条目不再满足官方 profile 约束"
                ));
            }
        }
        let built: Arc<dyn rclaw_llm::Provider> = Arc::from(
            rclaw_llm::build_provider(config.clone())
                .map_err(|error| format!("会话 provider 不可用：{error}"))?,
        );
        Ok((config, built))
    }

    /// 按白名单 profile 构造**独立** provider（不写配置、不动全局 live）。
    fn build_session_provider(
        &self,
        model: &str,
        effort: Option<&str>,
        preferred: Option<&ProviderConfig>,
    ) -> Result<(ProviderConfig, Arc<dyn rclaw_llm::Provider>), String> {
        let profile = resolve_model_spec(model).ok_or_else(|| {
            let supported = MODEL_PROFILES
                .iter()
                .map(|profile| profile.model)
                .collect::<Vec<_>>()
                .join(" / ");
            format!("不支持的模型「{model}」。可选：{supported}")
        })?;
        // 与恢复路径同一口径：hy4 系列的旧 low 选择归一到 high，不让旧客户端/
        // 旧排队请求因值域收紧被拒（dsh hyflash r1 P0）。
        let normalized_effort =
            effort.map(|value| crate::thinking::normalize_effort_for_model(profile.model, value));
        let effort = normalized_effort.as_deref();
        let options = crate::thinking::options_for_model(profile.model);
        if let Some(effort) = effort {
            if !options.iter().any(|option| option.value == effort) {
                return Err(format!(
                    "模型「{}」不支持思考强度「{effort}」",
                    profile.model
                ));
            }
        }
        self.check_session_window(profile)?;
        let current = self
            .provider
            .current_config()
            .map_err(|error| format!("读取当前 provider 失败：{error}"))?;
        let target_flavor = profile_flavor(profile);
        // 优先沿用该会话当前/已保存的条目（同源、同能力族）；否则沿用主 provider；
        // 最后才用 profile 的 canonical 条目。这样同源自定义名称条目不会被换账户。
        let matches = |cfg: &ProviderConfig| {
            target_flavor != ProviderFlavor::Generic
                && cfg.flavor == target_flavor
                && same_origin_official(&cfg.base_url, profile)
        };
        let mut target_provider = preferred
            .filter(|cfg| matches(cfg))
            .map(|cfg| cfg.name.clone())
            .or_else(|| {
                if matches(&current) {
                    Some(current.name.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| profile.provider.to_string());
        let mut snapshot = std::fs::read_to_string(&self.config_path).map_err(|error| {
            format!(
                "读取 rclaw.toml 失败（{}）：{error}",
                self.config_path.display()
            )
        })?;
        // 旧的自定义条目名若已从配置里消失（用户改名但进程未重启），不要按旧名
        // 复活一个空 key 条目：自动创建/复用只走 profile 的固定名。
        if target_provider != profile.provider
            && !rclaw_store::toml_file::provider_exists_in_text(&snapshot, &target_provider)
                .map_err(|error| format!("检查 provider 配置失败：{error}"))?
        {
            target_provider = profile.provider.to_string();
        }
        // 选中的模型能力族在配置里没有对应 provider（典型：用户从未配过 DeepSeek）：
        // 按 profile 自动补一个条目（端点/模型/能力参数齐全，api_key 留空），然后
        // 提醒用户填 key。后续新增 provider 走同一条 profile 路径，无需再改这里。
        let provider_known =
            rclaw_store::toml_file::provider_exists_in_text(&snapshot, &target_provider)
                .map_err(|error| format!("检查 provider 配置失败：{error}"))?;
        if !provider_known {
            let flavor = match profile_flavor(profile) {
                ProviderFlavor::Zhipu => Some("zhipu"),
                ProviderFlavor::DeepSeek => Some("deepseek"),
                ProviderFlavor::Qwen => Some("qwen"),
                ProviderFlavor::Moonshot => Some("moonshot"),
                ProviderFlavor::Hunyuan => Some("hunyuan"),
                ProviderFlavor::Generic => None,
            };
            // CAS 冲突分支已经读到的最新文本直接作为后续 key 检查/构造的快照，
            // 避免两次读取之间条目被删除时误报「还没有配置 api_key」。
            let mut refreshed_snapshot: Option<String> = None;
            let added = match rclaw_store::RclawToml::new(&self.config_path).ensure_provider_entry(
                &rclaw_store::toml_file::NewProviderEntry {
                    name: &target_provider,
                    base_url: profile.base_url,
                    model: profile.model,
                    context_length: profile.context_length,
                    max_tokens: profile.max_tokens,
                    thinking: profile.thinking,
                    reasoning_effort: profile.reasoning_effort,
                    media_wire: profile.media_wire,
                    reasoning_field: profile.reasoning_field,
                    max_tokens_key: profile.max_tokens_key,
                    flavor,
                },
            ) {
                Ok(added) => added,
                // 并发窗口：另一方先写入导致 CAS 冲突。按最新文件复查——同名条目
                // 已出现就继续走正常流程；仍缺失则保留明确的冲突错误。
                Err(error) if rclaw_store::toml_file::is_cas_conflict(&error) => {
                    let latest =
                        std::fs::read_to_string(&self.config_path).map_err(|read_error| {
                            format!(
                                "读取 rclaw.toml 失败（{}）：{read_error}",
                                self.config_path.display()
                            )
                        })?;
                    let exists =
                        rclaw_store::toml_file::provider_exists_in_text(&latest, &target_provider)
                            .map_err(|check_error| {
                                format!("检查 provider 配置失败：{check_error}")
                            })?;
                    if !exists {
                        return Err(format!(
                            "自动添加 provider「{target_provider}」失败：{error}"
                        ));
                    }
                    refreshed_snapshot = Some(latest);
                    false
                }
                Err(error) => {
                    return Err(format!(
                        "自动添加 provider「{target_provider}」失败：{error}"
                    ))
                }
            };
            if added {
                return Err(format!(
                    "已自动在 rclaw.toml 中添加 provider「{target_provider}」，\
                     请在配置里填写它的 api_key 后重新选择该模型"
                ));
            }
            // 同名条目刚被其它进程/其它窗口加上：以最新文本构造。
            snapshot = match refreshed_snapshot {
                Some(latest) => latest,
                None => std::fs::read_to_string(&self.config_path).map_err(|error| {
                    format!(
                        "读取 rclaw.toml 失败（{}）：{error}",
                        self.config_path.display()
                    )
                })?,
            };
            // helper 返回「同名已存在」与本次重读之间条目可能又被删除：在同一次
            // 读取上区分「已删除」和「未填 key」，不要误报成 key 为空。
            let exists_now =
                rclaw_store::toml_file::provider_exists_in_text(&snapshot, &target_provider)
                    .map_err(|error| format!("检查 provider 配置失败：{error}"))?;
            if !exists_now {
                return Err(format!(
                    "provider「{target_provider}」在 rclaw.toml 中已不存在（配置可能刚被其它窗口修改），请重新选择该模型"
                ));
            }
        }
        // 条目存在但 key 为空（包括刚自动补的、或用户只填了端点）：继续提醒填 key，
        // 而不是让构造期抛「缺少 api_key」的技术错误。
        let key_present =
            rclaw_store::toml_file::provider_has_api_key_in_text(&snapshot, &target_provider)
                .map_err(|error| format!("检查 provider 配置失败：{error}"))?;
        if !key_present {
            return Err(format!(
                "provider「{target_provider}」还没有配置 api_key，请在配置里填写后重新选择该模型"
            ));
        }
        let factory = self
            .provider_factory
            .as_ref()
            .ok_or_else(|| "配置事务未启用，无法切换会话模型".to_string())?;
        let (thinking, reasoning_effort) = match effort {
            Some("disabled") => ("disabled", ""),
            // 开关型模型的「开启」：只翻 thinking 开关、不带档位（同
            // build_session_from_saved_provider 的口径）。
            Some("enabled") => ("enabled", ""),
            Some(effort) => ("enabled", effort),
            None => (profile.thinking, profile.reasoning_effort),
        };
        let over = ProviderProfileOverride {
            model: profile.model,
            media_wire: profile.media_wire,
            thinking,
            reasoning_effort,
            reasoning_field: profile.reasoning_field,
            max_tokens_key: profile.max_tokens_key,
            max_tokens: profile.max_tokens,
        };
        let pcfg = factory(&target_provider, &snapshot, Some(&over))
            .map_err(|error| format!("会话模型不可用（provider「{target_provider}」）：{error}"))?;
        // 条目端点必须是该 profile 的官方多区域端点之一（含国际站）；命中即沿用
        // 条目 URL（key 与区域绑定），非官方来源一律拒绝。
        if !same_origin_official(&pcfg.base_url, profile) {
            return Err(format!(
                "会话模型不可用：provider「{target_provider}」端点与官方端点不同源"
            ));
        }
        // 条目显式 flavor 与 profile 能力族不一致时拒绝：官方域名 + wrong flavor
        // 会按错误方言发请求（2026-12-16 dsh r7 P2）。
        if pcfg.flavor != target_flavor {
            return Err(format!(
                "会话模型不可用：provider「{target_provider}」的能力族与模型「{}」不匹配",
                profile.model
            ));
        }
        if !matches!(pcfg.auth, rclaw_llm::AuthScheme::Bearer) {
            return Err(format!(
                "会话模型不可用：provider「{target_provider}」使用自定义鉴权头"
            ));
        }
        let built: Arc<dyn rclaw_llm::Provider> =
            Arc::from(rclaw_llm::build_provider(pcfg.clone()).map_err(|error| error.to_string())?);
        Ok((pcfg, built))
    }

    /// 切换当前模型的思考强度。
    ///
    /// 顺序：取 live 配置 → 校验预期身份/磁盘模型一致 → 校验档位 → **先写 TOML** →
    /// 再发布到 live provider。写盘失败时 live 保持原样（不会出现"运行时已切、重启
    /// 回退"的半套状态）；与模型切换、`/search` 共用 `config_mutation` 锁。
    pub fn set_thinking(
        &self,
        value: &str,
        expected_provider: Option<&str>,
        expected_model: Option<&str>,
    ) -> Result<crate::thinking::LlmState, String> {
        self.set_thinking_at(value, expected_provider, expected_model, None)
    }

    /// 同 [`Self::set_thinking`]，额外校验前端看到的 revision（拒绝过期操作）。
    pub fn set_thinking_at(
        &self,
        value: &str,
        expected_provider: Option<&str>,
        expected_model: Option<&str>,
        expected_revision: Option<u64>,
    ) -> Result<crate::thinking::LlmState, String> {
        let _mutation = self
            .config_mutation
            .lock()
            .map_err(|_| "配置修改锁已损坏，未修改思考强度。".to_string())?;
        if let Some(expected) = expected_revision {
            if expected != self.state_revision.load(Ordering::SeqCst) {
                return Err("状态已更新，请刷新后重试".into());
            }
        }
        let mut config = self
            .provider
            .current_config()
            .map_err(|error| format!("读取当前模型失败：{error}"))?;
        // 乐观并发保护：菜单打开后模型可能已被另一窗口/会话切走，旧档位不能盲写。
        if let Some(expected) = expected_provider {
            if !expected.is_empty() && expected != config.name {
                return Err("模型已切换，请刷新后重试".into());
            }
        }
        if let Some(expected) = expected_model {
            if !expected.is_empty() && expected != config.default_model {
                return Err("模型已切换，请刷新后重试".into());
            }
        }
        // 配置面板可能已经改了磁盘条目；写到"磁盘上的另一个模型"会产生错误语义
        // （例如把 disabled 写给强制思考的 glm-5.3-flash）。先对齐磁盘身份。
        let snapshot = std::fs::read_to_string(&self.config_path).map_err(|error| {
            format!(
                "读取 rclaw.toml 失败（{}）：{error}",
                self.config_path.display()
            )
        })?;
        if let Some(selected) = rclaw_store::toml_file::RclawToml::new(&self.config_path)
            .selected_provider_in_text(&snapshot)
            .map_err(|error| format!("切换思考强度失败（未修改）：{error}"))?
        {
            if selected != config.name {
                return Err(
                    "配置已被其他窗口修改（选中的 provider 已变化），请重启 RClaw 后再切换".into(),
                );
            }
        }
        if let Some(factory) = self.provider_factory.as_ref() {
            let disk = factory(&config.name, &snapshot, None)
                .map_err(|error| format!("读取磁盘 provider 失败（未修改）：{error}"))?;
            if disk.default_model != config.default_model || disk.base_url != config.base_url {
                return Err("配置已被其他窗口修改，请重启 RClaw 后再切换思考强度".into());
            }
            // 用磁盘条目的最新凭据（可能刚轮换过 key）；只覆盖思考参数，其余保持磁盘值。
            config = disk;
        }
        // 旧窗口/旧客户端可能仍传 hy4 系列的 low：与恢复路径同口径归一到 high。
        let normalized_value =
            crate::thinking::normalize_effort_for_model(&config.default_model, value);
        let value = normalized_value.as_str();
        let options = crate::thinking::options_for(&config);
        if options.is_empty() {
            return Err(format!(
                "当前模型「{}」不支持思考强度设置",
                config.default_model
            ));
        }
        if !options.iter().any(|option| option.value == value) {
            return Err(format!(
                "当前模型「{}」不支持思考强度「{value}」",
                config.default_model
            ));
        }
        let Some(reasoning) = crate::thinking::reasoning_for(value) else {
            return Err(format!("未知思考强度「{value}」"));
        };
        config.reasoning = reasoning;
        // 先验证新配置可构造（base_url / 鉴权等），避免写盘后 live 发布失败。
        let built: Arc<dyn rclaw_llm::Provider> = Arc::from(
            rclaw_llm::build_provider(config.clone())
                .map_err(|error| format!("切换思考强度失败（未改动）：{error}"))?,
        );
        // 写盘用【规范化后】的 reasoning 配置而不是原始档位值：开关型模型的
        // "enabled" 不是合法档位（构造期值域校验会拒绝），只翻 thinking 开关、
        // 清掉 effort 键（2026-12-16 codex r1 P0）。
        let (thinking, effort) = match config.reasoning.thinking {
            Some(true) => ("enabled", config.reasoning.effort.as_deref()),
            _ => ("disabled", None),
        };
        rclaw_store::toml_file::RclawToml::new(&self.config_path)
            .set_reasoning_fields(&config.name, thinking, effort, Some(&snapshot))
            .map_err(|error| format!("切换思考强度失败（未修改）：{error}"))?;
        self.provider.switch_provider_built(config.clone(), built);
        let revision = self.state_revision.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(crate::thinking::LlmState {
            revision,
            model: self.model_state_of(&config),
            thinking: crate::thinking::state_from_config(&config),
            search: Default::default(),
        })
    }

    /// 注入 web_search 控制面，启用顺序、启禁与 fallback 的热切换。
    pub fn with_web_search_control(mut self, control: Arc<WebSearchControl>) -> Self {
        self.web_search_control = Some(control);
        self
    }

    /// web_search 控制面句柄（turn 组装工具面 / 系统提示时做禁能联动用）。
    pub fn web_search_control(&self) -> Option<Arc<WebSearchControl>> {
        self.web_search_control.clone()
    }

    /// 尝试把一条消息正文当作斜杠命令处理。
    ///
    /// - 非 `/` 开头 → [`CommandOutcome::NotACommand`]，放行进 LLM；
    /// - `/` 后是已知命令名（`search` / `searchfallback` / `help`；`llmodel` 只回引导）→
    ///   执行命令并返回回复；
    /// - `/` 后是未知名（如 `/etc/hosts`、`/typo`）→ 也放行进 LLM。
    ///   RClaw 常处理文件路径 / shell 片段，未知名若一律报错会误伤用户想发给模型的内容；
    ///   因此只有明确命中的命令才拦截，用 `/help` 发现可用命令。
    pub fn try_handle(&self, content: &str) -> CommandOutcome {
        let trimmed = content.trim();
        let Some(rest) = trimmed.strip_prefix('/') else {
            return CommandOutcome::NotACommand;
        };
        let rest = rest.trim_start();
        // 拆出命令名（首个空白前）与剩余参数。
        let (name, args) = match rest.split_once(char::is_whitespace) {
            Some((n, a)) => (n, a.trim()),
            None => (rest, ""),
        };
        match name.to_ascii_lowercase().as_str() {
            // 旧命令已移除：不做任何配置修改，只引导到 UI 的模型选择器。
            "llmodel" => CommandOutcome::Handled(
                "`/llmodel` 已移除：请用输入框底部的「模型」按钮切换模型与思考强度。".into(),
            ),
            "search" => CommandOutcome::Handled(self.handle_search(args)),
            "searchfallback" => CommandOutcome::Handled(self.handle_searchfallback(args)),
            "help" => CommandOutcome::Handled(self.help_text()),
            _ => CommandOutcome::NotACommand,
        }
    }

    /// 模型选择器状态（单独读取；UI 一般用 `llm_state` 拿同一份快照）。
    pub fn model_state(&self) -> crate::thinking::ModelState {
        match self.provider.current_config() {
            Ok(config) => self.model_state_of(&config),
            Err(_) => crate::thinking::ModelState {
                supported: false,
                provider: String::new(),
                model: String::new(),
                models: Vec::new(),
                unavailable_reason: None,
            },
        }
    }

    /// 切换模型（会话页模型选择器）：整组参数联动 + 凭据同源校验 + 先写 TOML 后发布。
    ///
    /// 与 `set_thinking` 共用 `config_mutation` 锁；`expected_*` 用于拒绝"菜单打开后
    /// 模型已被另一窗口/会话切走"的过期提交。
    pub fn set_model(
        &self,
        model: &str,
        expected_provider: Option<&str>,
        expected_model: Option<&str>,
    ) -> Result<crate::thinking::LlmState, String> {
        self.set_model_at(model, expected_provider, expected_model, None)
    }

    /// 同 [`Self::set_model`]，额外校验前端看到的 revision（拒绝过期操作）。
    pub fn set_model_at(
        &self,
        model: &str,
        expected_provider: Option<&str>,
        expected_model: Option<&str>,
        expected_revision: Option<u64>,
    ) -> Result<crate::thinking::LlmState, String> {
        let _mutation = self
            .config_mutation
            .lock()
            .map_err(|_| "配置修改锁已损坏，未切换模型。".to_string())?;
        if let Some(expected) = expected_revision {
            if expected != self.state_revision.load(Ordering::SeqCst) {
                return Err("状态已更新，请刷新后重试".into());
            }
        }
        let Some(profile) = resolve_model_spec(model) else {
            let supported = MODEL_PROFILES
                .iter()
                .map(|profile| profile.model)
                .collect::<Vec<_>>()
                .join(" / ");
            return Err(format!(
                "不支持的模型「{model}」。可选：{supported}；其它模型请改 rclaw.toml 后重启。"
            ));
        };
        let current_cfg = self
            .provider
            .current_config()
            .map_err(|e| format!("切换模型失败（未改动）：读取当前 provider 失败：{e}"))?;
        if let Some(expected) = expected_provider {
            if !expected.is_empty() && expected != current_cfg.name {
                return Err("模型已切换，请刷新后重试".into());
            }
        }
        if let Some(expected) = expected_model {
            if !expected.is_empty() && expected != current_cfg.default_model {
                return Err("模型已切换，请刷新后重试".into());
            }
        }

        // 同源/凭据决策必须以「将要落盘并生效的磁盘条目」为准，而不是 live 快照：
        // 配置面板可能刚把条目改成代理端点/换了 key。先取 TOML 文本做 CAS 快照，
        // 再从磁盘构造目标 provider；写盘时文本不一致就整笔拒绝。
        let snapshot = std::fs::read_to_string(&self.config_path).map_err(|error| {
            format!(
                "读取 rclaw.toml 失败（{}）：{error}",
                self.config_path.display()
            )
        })?;
        if let Some(selected) = rclaw_store::toml_file::RclawToml::new(&self.config_path)
            .selected_provider_in_text(&snapshot)
            .map_err(|error| format!("切换模型失败（未改动）：{error}"))?
        {
            if selected != current_cfg.name {
                return Err(
                    "配置已被其他窗口修改（选中的 provider 已变化），请重启后再切换".into(),
                );
            }
        }
        let target_flavor = profile_flavor(profile);
        let target_provider = if target_flavor != ProviderFlavor::Generic
            && current_cfg.flavor == target_flavor
            && same_origin_official(&current_cfg.base_url, profile)
        {
            current_cfg.name.clone()
        } else {
            profile.provider.to_string()
        };
        let Some(factory) = self.provider_factory.as_ref() else {
            return Err(format!(
                "切换模型失败（未改动）：配置事务未启用，无法切到「{target_provider}」"
            ));
        };
        let profile_override = ProviderProfileOverride {
            model: profile.model,
            media_wire: profile.media_wire,
            thinking: profile.thinking,
            reasoning_effort: profile.reasoning_effort,
            reasoning_field: profile.reasoning_field,
            max_tokens_key: profile.max_tokens_key,
            max_tokens: profile.max_tokens,
        };
        let pcfg = factory(&target_provider, &snapshot, Some(&profile_override)).map_err(|e| {
            format!("切换模型失败（未改动）：provider「{target_provider}」不可用：{e}")
        })?;
        // 目标条目自己的端点必须是该 profile 的官方多区域端点之一（含国际站）；
        // 否则它的 key 会被发到另一个来源。代理用户应新建指向官方端点的条目，
        // 或手改 rclaw.toml。命中即沿用条目 URL（key 与区域绑定），不再强制回
        // canonical——国际站条目写盘也保留国际站端点（dsh r1）。
        if !same_origin_official(&pcfg.base_url, profile) {
            return Err(format!(
                "切换模型失败（未改动）：provider「{target_provider}」的端点与官方端点不同源，                 拒绝把该条目的 key 发往官方端点。请新建一个指向官方端点的 provider 条目。"
            ));
        }
        // 条目显式 flavor 与 profile 能力族不一致时拒绝：官方域名 + wrong flavor
        // 会按错误方言发请求（2026-12-16 dsh r7 P2）。
        if pcfg.flavor != target_flavor {
            return Err(format!(
                "切换模型失败（未改动）：provider「{target_provider}」的能力族与模型「{}」不匹配，请在 rclaw.toml 修正或移除该条目的 flavor",
                profile.model
            ));
        }
        // 官方 profile 只接受 Bearer；自定义头可能泄露给官方端点。
        if !matches!(pcfg.auth, rclaw_llm::AuthScheme::Bearer) {
            return Err(format!(
                "切换模型失败（未改动）：provider「{target_provider}」使用自定义鉴权头，\
                 官方 profile 只接受 bearer 鉴权"
            ));
        }
        let select_provider = target_provider != current_cfg.name;

        // 工厂已按 profile 覆盖 model/media_wire/thinking/effort；这里补齐只影响
        // live 请求与写盘的其余字段。flavor 已在上方校验必须与 profile 能力族一致
        //（官方域名 + 显式写错 flavor 不再放行）；base_url 保持条目自己的官方端点
        //（见上）。

        // 先验证新配置可构造，再写盘；写盘成功后才发布 live。任何一步失败都保持原样，
        // 不出现「运行时已切换、重启却回退」的半套状态。
        let built: Arc<dyn rclaw_llm::Provider> = Arc::from(
            rclaw_llm::build_provider(pcfg.clone())
                .map_err(|e| format!("切换模型失败（未改动）：{e}"))?,
        );
        let chosen_base_url = pcfg.base_url.clone();
        let params = rclaw_store::toml_file::ProviderParamUpdate {
            model: profile.model,
            base_url: &chosen_base_url,
            context_length: profile.context_length,
            max_tokens: profile.max_tokens,
            thinking: profile.thinking,
            reasoning_effort: profile.reasoning_effort,
            media_wire: profile.media_wire,
            reasoning_field: profile.reasoning_field,
            max_tokens_key: profile.max_tokens_key,
        };
        rclaw_store::toml_file::RclawToml::new(&self.config_path)
            .apply_model_switch(&target_provider, &params, select_provider, Some(&snapshot))
            .map_err(|e| format!("切换模型失败（未改动）：{e}"))?;
        if select_provider {
            if let Ok(mut guard) = self.selected_provider.lock() {
                *guard = target_provider.clone();
            }
        }
        // 预构建成功且写盘成功后才发布；发布不可失败（锁中毒也整体替换）。
        self.provider.switch_provider_built(pcfg.clone(), built);
        let revision = self.state_revision.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(crate::thinking::LlmState {
            revision,
            model: self.model_state_of(&pcfg),
            thinking: crate::thinking::state_from_config(&pcfg),
            search: Default::default(),
        })
    }

    /// 选择器里的付费模型清单 `(model, label)`（只读 profile 表）。
    pub fn paid_model_choices() -> Vec<(String, String)> {
        MODEL_PROFILES
            .iter()
            .map(|profile| (profile.model.to_string(), profile.label.to_string()))
            .collect()
    }

    /// 子代理点名模型时，同厂商沿用发起轮账户；点名账户时从当前配置重新读取。
    pub(crate) fn agent_provider(
        &self,
        name: &str,
        owner: Option<&ProviderConfig>,
    ) -> Result<Arc<dyn rclaw_llm::Provider>, String> {
        let Some(profile) = MODEL_PROFILES
            .iter()
            .find(|p| p.model.eq_ignore_ascii_case(name))
        else {
            return self.bot_provider(name, None, None);
        };
        self.check_session_window(profile)?;
        if let Some(config) = owner.filter(|cfg| {
            cfg.flavor == profile_flavor(profile) && same_origin_official(&cfg.base_url, profile)
        }) {
            return self.bot_provider(&config.name, Some(profile.model), None);
        }
        self.build_provider_for_model(profile.model)
            .map(|(_, provider)| provider)
    }

    /// 按模型 profile 构造一个**不落盘**的付费 provider（多模型对比的总结用）。
    pub fn build_provider_for_model(
        &self,
        model: &str,
    ) -> Result<(ProviderConfig, Arc<dyn rclaw_llm::Provider>), String> {
        let (pcfg, _) = self.paid_model_config(model)?;
        let built: Arc<dyn rclaw_llm::Provider> = Arc::from(
            rclaw_llm::build_provider(pcfg.clone())
                .map_err(|error| format!("构造付费 provider 失败：{error}"))?,
        );
        Ok((pcfg, built))
    }

    /// 对比选型和外发预览只需配置与上下文长度，无需为每个候选创建 HTTP 客户端。
    ///
    /// 与 `set_model_at` 使用同一套同源/鉴权校验，但不修改配置与 live provider。
    pub fn paid_model_config(&self, model: &str) -> Result<(ProviderConfig, usize), String> {
        let profile =
            resolve_model_spec(model).ok_or_else(|| format!("不支持的模型「{model}」"))?;
        let current_cfg = self
            .provider
            .current_config()
            .map_err(|error| format!("读取当前 provider 失败：{error}"))?;
        let snapshot = std::fs::read_to_string(&self.config_path).map_err(|error| {
            format!(
                "读取 rclaw.toml 失败（{}）：{error}",
                self.config_path.display()
            )
        })?;
        let target_flavor = profile_flavor(profile);
        let target_provider = if target_flavor != ProviderFlavor::Generic
            && current_cfg.flavor == target_flavor
            && same_origin_official(&current_cfg.base_url, profile)
        {
            current_cfg.name.clone()
        } else {
            profile.provider.to_string()
        };
        let Some(factory) = self.provider_factory.as_ref() else {
            return Err("配置事务未启用，无法构造该付费模型".to_string());
        };
        let profile_override = ProviderProfileOverride {
            model: profile.model,
            media_wire: profile.media_wire,
            thinking: profile.thinking,
            reasoning_effort: profile.reasoning_effort,
            reasoning_field: profile.reasoning_field,
            max_tokens_key: profile.max_tokens_key,
            max_tokens: profile.max_tokens,
        };
        let pcfg = factory(&target_provider, &snapshot, Some(&profile_override))
            .map_err(|error| format!("provider「{target_provider}」不可用：{error}"))?;
        // 官方多区域端点之一即放行，并沿用条目 URL（key 与区域绑定）。
        if !same_origin_official(&pcfg.base_url, profile) {
            return Err(format!(
                "provider「{target_provider}」的端点与官方端点不同源，拒绝发送该模型的 key"
            ));
        }
        // 条目显式 flavor 与 profile 能力族不一致时拒绝（2026-12-16 dsh r7 P2）。
        if pcfg.flavor != target_flavor {
            return Err(format!(
                "provider「{target_provider}」的能力族与模型「{}」不匹配",
                profile.model
            ));
        }
        if !matches!(pcfg.auth, rclaw_llm::AuthScheme::Bearer) {
            return Err(format!(
                "provider「{target_provider}」使用自定义鉴权头，官方 profile 只接受 bearer"
            ));
        }
        rclaw_llm::config::validate_provider_config(&pcfg).map_err(|error| error.to_string())?;
        Ok((pcfg, profile.context_length))
    }

    /// `/search` 显示状态；`/search <provider>` 把方式移到首位；
    /// `/search dis|en <provider>` 持久禁用/启用。禁用不改变顺序，重新启用后回到原位。
    fn handle_search(&self, args: &str) -> String {
        let Some(control) = self.web_search_control.as_ref() else {
            return "web_search 未启用，无法调整搜索优先级。".to_string();
        };
        let tokens = args.split_whitespace().collect::<Vec<_>>();
        if tokens.is_empty() || tokens[0].eq_ignore_ascii_case("status") {
            return self.search_status(control);
        }

        if matches!(tokens[0].to_ascii_lowercase().as_str(), "dis" | "en") {
            if tokens.len() != 2 {
                return "用法：/search dis|en <zhipu|tavily|deepseek|doubao-custom|doubao-global>"
                    .to_string();
            }
            let Some(id) = BackendId::parse(tokens[1]) else {
                return search_unknown_provider(tokens[1]);
            };
            if !control.is_configured(id) {
                return format!("搜索方式 {id} 未配置");
            }
            let enabled = tokens[0].eq_ignore_ascii_case("en");
            let _mutation = match self.config_mutation.lock() {
                Ok(guard) => guard,
                Err(_) => return "配置修改锁已损坏，未修改搜索方式。".into(),
            };
            let id_table = match id {
                BackendId::Zhipu => "zhipu",
                BackendId::Tavily => "tavily",
                BackendId::DeepSeek => "deepseek",
                BackendId::DoubaoCustom => "doubao_custom",
                BackendId::DoubaoGlobal => "doubao_global",
            };
            if let Err(error) = rclaw_store::toml_file::RclawToml::new(&self.config_path)
                .set_search_provider_enabled(id_table, enabled)
            {
                return format!("写入 rclaw.toml 失败，运行时状态未改动：{error}");
            }
            // 已在锁内确认 provider 配置存在，此处不会失败。
            control
                .set_enabled(id, enabled)
                .expect("已配置的 web_search provider 必须可修改启用状态");
            tracing::info!(
                provider = id.as_str(),
                enabled,
                "用户通过 /search 修改搜索方式启用状态"
            );
            return format!(
                "✅ {} 已{}。\n\n{}",
                id.label(),
                if enabled {
                    "启用并清除阻塞状态"
                } else {
                    "禁用"
                },
                self.search_status(control)
            );
        }

        if tokens.len() != 1 {
            return "用法：/search <zhipu|tavily|deepseek|doubao-custom|doubao-global>".into();
        }
        let Some(id) = BackendId::parse(tokens[0]) else {
            return search_unknown_provider(tokens[0]);
        };
        if !control.is_configured(id) {
            return format!("搜索方式 {id} 未配置");
        }
        let _mutation = match self.config_mutation.lock() {
            Ok(guard) => guard,
            Err(_) => return "配置修改锁已损坏，未调整搜索顺序。".into(),
        };
        let mut order = control.order();
        order.retain(|item| *item != id);
        order.insert(0, id);
        let values = order.iter().map(|id| id.as_str()).collect::<Vec<_>>();
        if let Err(error) =
            rclaw_store::toml_file::RclawToml::new(&self.config_path).set_search_order(&values)
        {
            return format!("写入 rclaw.toml 失败，运行时顺序未改动：{error}");
        }
        control
            .move_to_front(id)
            .expect("已配置的 web_search provider 必须可调整顺序");
        tracing::info!(
            provider = id.as_str(),
            order = ?order.iter().map(|item| item.as_str()).collect::<Vec<_>>(),
            "用户通过 /search 切换主搜索方式"
        );
        format!(
            "✅ 已将 {} 设为首选搜索方式。\n\n{}",
            id.label(),
            self.search_status(control)
        )
    }

    /// `/searchfallback <on|off>`：开关 web_search 的主→辅 fallback。无参回显当前状态。
    /// 关闭后 web_search 只用当前主搜索源（`/search` 设定的那个），主路径失败/不足时
    /// 也不会回退到另一个 provider。web_search 未启用时提示不可用。
    fn handle_searchfallback(&self, args: &str) -> String {
        let Some(control) = self.web_search_control.as_ref() else {
            return "web_search 未启用，无法调整 fallback。".to_string();
        };
        let input = args.split_whitespace().next().unwrap_or("");
        if input.is_empty() {
            return format!(
                "web_search fallback 当前：{}\n\n用法：/searchfallback <on|off>",
                self.search_fallback_status(control)
            );
        }
        let enabled = match input.to_ascii_lowercase().as_str() {
            "on" | "true" | "1" | "开" | "开启" => true,
            "off" | "false" | "0" | "关" | "关闭" => false,
            _ => {
                return format!(
                    "未知参数「{input}」。支持：on / off\n\n用法：/searchfallback <on|off>"
                );
            }
        };
        let _mutation = match self.config_mutation.lock() {
            Ok(guard) => guard,
            Err(_) => return "配置修改锁已损坏，未修改 fallback。".into(),
        };
        if let Err(error) =
            rclaw_store::toml_file::RclawToml::new(&self.config_path).set_search_fallback(enabled)
        {
            return format!("写入 rclaw.toml 失败，运行时 fallback 未改动：{error}");
        }
        control.set_fallback_enabled(enabled);
        tracing::info!(enabled, "用户通过 /searchfallback 修改 fallback 状态");
        format!(
            "✅ web_search fallback 已{}",
            self.search_fallback_status(control)
        )
    }

    /// `/help`：列出可用命令。`/search` 行附带当前首选搜索方式与 fallback 开关状态，
    /// 让用户一眼看出当前主搜索方式及自动降级是否开启。
    ///
    /// 聊天窗按 Markdown 渲染（桌面 / APK 的 `.md-body`），段落内的单换行会被折叠成空格，
    /// 所以每条命令都写成列表项：Markdown 下逐行成条，纯文本通道（微信 / QQ）也照旧逐行可读。
    fn help_text(&self) -> String {
        let search_status = match self.web_search_control.as_ref() {
            None => "（web_search 未启用）".to_string(),
            Some(control) => {
                let fallback = if control.fallback_enabled() {
                    "开启"
                } else {
                    "关闭"
                };
                match control.statuses().into_iter().find(|status| status.primary) {
                    Some(status) => {
                        format!("（当前首选 {}，fallback {fallback}）", status.id.as_str())
                    }
                    None => format!("（当前没有可用搜索源，fallback {fallback}）"),
                }
            }
        };
        format!(
            "可用斜杠命令：\n\
             \n\
             - /search [方式] — 显示状态或把指定方式移到首位{search_status}\n\
             - /search dis|en <方式> — 禁用/启用 zhipu、tavily、deepseek、doubao-custom、doubao-global\n\
             - /searchfallback <on|off> — 开关 web_search fallback（关闭后只用主搜索源，失败也不回退）；状态见上方 /search 行\n\
             - /skills — 显示当前支持的所有 skill 名称、所属技能包及功能\n\
             - /tools — 显示当前支持的所有工具名称及说明\n\
             - /context — 显示当前会话上下文用量（窗口/已用/剩余/使用率）\n\
             - /compact — 立即压缩当前会话历史（忽略阈值；有任务运行时拒绝）\n\
             - /rewind [回滚点 id] — 列出可回滚的文件 checkpoint，或按列表给出的回滚点 id 回滚文件（hash 校验，外部改动整组拒绝）\n\
             - /fork [消息 id] — 列出可作锚点的用户消息，或从该消息分叉出新会话（并自动把锚点之后的文件改动回滚到该时刻；full / files 旗标已移除）\n\
             - /goal [目标文本|pause|resume|clear] — 设定并立即执行 / 查看 / 暂停 / 恢复 / 清除本会话的长期目标（暂停只影响本机的目标提醒和自动推进）\n\
             - /export [all] — 把当前会话（或全部会话）的完整记录导出为 JSONL（agent/exports/，含已压缩的消息）\n\
             - /clear [confirm] — 清空全部会话状态（agent/state.sqlite）、会话 artifact 落盘目录并删除 agent/memory 全部文件（需 /clear confirm；设备在同步空间中时，即使同步已关闭，也要用 /clear confirm local 或 /clear confirm all）\n\
             - /sync [status|now|pause|resume|show|accept|reject] — 查看多端同步状态、立即同步、暂停 / 恢复、处理待确认的改动\n\
             - /log [子命令] — 查看 / 发送 / 删除 agent/logs 日志文件（list / get / del）\n\
             - /workflow <请求> — 设计并运行一个动态工作流（展开为 prompt，历史保留原文）\n\
             - /cancel — 停止当前会话正在运行的任务（路由层即时生效，不进入 LLM）\n\
             - /help — 显示本帮助"
        )
    }

    fn search_fallback_status(&self, control: &WebSearchControl) -> String {
        if !control.fallback_enabled() {
            return "关闭（只用主搜索源）".to_string();
        }
        "开启".to_string()
    }

    fn search_status(&self, control: &WebSearchControl) -> String {
        let statuses = control.statuses();
        let mut output = format!(
            "web_search 顺序与状态（fallback {}）：",
            self.search_fallback_status(control)
        );
        for (index, status) in statuses.iter().enumerate() {
            let enabled = if status.enabled {
                "enabled"
            } else {
                "disabled"
            };
            let primary = if status.primary { " / primary" } else { "" };
            output.push_str(&format!(
                "\n{}. {}  {} / {}{}",
                index + 1,
                status.id.as_str(),
                enabled,
                status.health.label(),
                primary
            ));
        }
        output.push_str("\n\n用法：/search <方式>；/search dis|en <方式>；/searchfallback on|off");
        output
    }
}

fn search_unknown_provider(input: &str) -> String {
    format!(
        "未知搜索方式「{input}」。支持：zhipu / tavily / deepseek / doubao-custom / doubao-global"
    )
}

#[test]
fn hy41_flash_keeps_tokenhub_model_id() {
    let profile = resolve_model_spec("hy4-flash").expect("Hy4.1 flash");
    assert_eq!(profile.model, "hy4-flash");
    assert_eq!(profile.label, "混元 Hy4.1 Flash");
    assert_eq!(profile.thinking, "enabled");
    assert_eq!(profile.media_wire, "openai");
    assert_eq!(profile.reasoning_field, "reasoning_content");
    let count = SlashRegistry::paid_model_choices()
        .iter()
        .filter(|(model, label)| model == profile.model || label == profile.label)
        .count();
    assert_eq!(count, 1);
}

#[cfg(test)]
mod tests;
