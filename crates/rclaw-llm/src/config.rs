//! Provider 身份与协议方言配置。
//!
//! 这里只描述「是谁、走哪个协议、key、模型、方言微调」，不涉及具体 wire 逻辑。
//! 加上一个新 OpenAI 兼容 provider 时，往往只需新增一段 `ProviderConfig`，
//! 复用 `OpenAiCompat` 协议实现，零协议代码。

use secrecy::{ExposeSecret, SecretString};

use crate::error::LlmError;

/// 支持 Chat Completions 的 input_audio。视觉能力不代表可接收录音。
pub fn model_supports_audio_input(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    (lower.starts_with("qwen")
        && lower.contains("-omni")
        && !lower.contains("realtime")
        && !lower.contains("captioner"))
        || lower.starts_with("gpt-audio")
        || lower.starts_with("gpt-4o-audio")
        || lower.starts_with("gpt-4o-mini-audio")
}

/// 千问按 Base64 字符数计限。转码后先按 WAV 大小预检，避免超限录音在消息总线里复制。
pub fn check_audio_input_size(model: &str, base64_len: usize) -> Result<(), LlmError> {
    if model.trim().to_ascii_lowercase().starts_with("qwen") && base64_len >= 10_000_000 {
        return Err(LlmError::Config(
            "千问要求录音编码后小于 10 MB，请缩短录音".to_string(),
        ));
    }
    Ok(())
}

/// 判断模型是否支持多模态输入。
///
/// 这里集中维护已知多模态模型名单，协议层和运行时都通过此接口判断，
/// 避免各处散落模型名字符串。未知模型默认按纯文本处理。
pub fn model_supports_multimodal(model: &str) -> bool {
    // glm-5v-turbo：多模态位已由 glm-5.3-flash 接替（/llmodel 旧名兼容映射），但模型仍
    // 在线且 skills/ 仍在直连；存量 rclaw.toml 配置它时多模态判定须保持为真，媒体块才
    // 不会在协议层被静默过滤。
    // glm-5.4：当前旗舰，原生多模态（视频/图像/文本/文件）。
    // deepseek-flash（DeepSeek-V4.1-Flash-1017）：支持图像输入；deepseek-v4-pro 是纯
    // 文本模型，绝不能加入白名单（否则会把图片发给不支持的端点导致 400）。
    let lower = model.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "glm-5.3-flash"
            | "glm-5.4"
            | "glm-5v-turbo"
            | "deepseek-flash"
            | "deepseek-v4-flash"
            | "deepseek-v4-flash-vision-exp"
    ) {
        return true;
    }
    // 千问（DashScope）：qwen4 / qwen3.8 / qwen3.6 / qwen3.5 系列为原生多模态
    // （文本/图像/视频）；qwen3-vl 与历代 qwen-vl 视觉系列、omni 全模态系列同论。
    // 纯文本模型绝不加入：qwen3.7-max / qwen3-max / qwen-plus / qwen-flash 都不匹配
    // 这些前缀（qwen3.7 只有 plus/flash 两档多模态，单独列出）。
    if lower.contains("-omni") && (lower.contains("captioner") || lower.contains("realtime")) {
        return false;
    }
    if lower.starts_with("qwen-vl")
        || lower.starts_with("qvq")
        || lower.starts_with("qwen2-vl")
        || lower.starts_with("qwen2.5-vl")
        || lower.starts_with("qwen2.5-omni")
        || lower.starts_with("qwen3-vl")
        || lower.starts_with("qwen3-omni")
        || lower.starts_with("qwen3.5")
        || lower.starts_with("qwen3.6")
        || lower.starts_with("qwen3.8")
        || lower.starts_with("qwen4")
        || lower.starts_with("qwen3.7-plus")
        || lower.starts_with("qwen3.7-flash")
    {
        return true;
    }
    // Kimi（Moonshot）：k3 系列原生多模态（图像/视频；含 Kimi Code 端点的
    // k3 / k3.1-pro / k3-256k 短名）；k2.5-k2.7 支持图像/视频；旧
    // moonshot-v1-*-vision-preview 系列支持图像；纯文本的 moonshot-v1-* 与
    // kimi-for-coding 不匹配。
    if lower.starts_with("kimi-k3")
        || lower.starts_with("k3")
        || lower.starts_with("kimi-k2.5")
        || lower.starts_with("kimi-k2.6")
        || lower.starts_with("kimi-k2.7")
        || (lower.starts_with("moonshot-v1-") && lower.contains("vision"))
    {
        return true;
    }
    // 腾讯混元：hy4 系列（含 hy4-flash / hy4-preview）支持视觉理解；hy3 是纯文本；
    // 经典端点的 hunyuan-*-vision 系列支持图像。
    if lower.starts_with("hy4") || (lower.starts_with("hunyuan") && lower.contains("vision")) {
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// 鉴权方式
// ---------------------------------------------------------------------------

/// 如何把 API key 放进请求头。不同 provider 的鉴权头不同：
#[derive(Debug, Clone)]
pub enum AuthScheme {
    /// `Authorization: Bearer <key>`（DeepSeek、智谱兼容端点、OpenAI、Kimi…绝大多数）。
    Bearer,
    /// `<header>: <key>`（如 Anthropic 的 `x-api-key`）。
    ApiKey { header: String },
    // 可扩展为 JWT（智谱原生）、OAuth 等。
}

// ---------------------------------------------------------------------------
// 方言：OpenAI 兼容家族里那些「差不多但又不完全一样」的差异
// ---------------------------------------------------------------------------

/// 推理/思考内容字段名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningField {
    /// DeepSeek / 智谱 GLM：`reasoning_content`。
    ReasoningContent,
    /// 部分实现：`reasoning`。
    Reasoning,
    /// 不暴露思考内容。
    None,
}

/// 限制输出 token 的请求字段名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxTokensKey {
    /// 旧 OpenAI 兼容：`max_tokens`（DeepSeek 用这个）。
    MaxTokens,
    /// 新版 OpenAI：`max_completion_tokens`。
    MaxCompletionTokens,
}

/// 方言集合：吸收各家小差异，避免为每个 provider 写一个类。
#[derive(Debug, Clone)]
pub struct Dialect {
    pub reasoning_field: ReasoningField,
    pub supports_tool_choice: bool,
    pub max_tokens_key: MaxTokensKey,
    /// 是否把 DeepSeek 的 `insufficient_system_resource` / `aborted` 结束原因归类为
    /// 可重试的上游繁忙。仅 DeepSeek 方言开启，避免给其它兼容后端重新分类同名结束原因。
    pub classify_upstream_busy: bool,
}

impl Dialect {
    /// DeepSeek 方言。
    pub fn deepseek() -> Self {
        Dialect {
            reasoning_field: ReasoningField::ReasoningContent,
            supports_tool_choice: true,
            max_tokens_key: MaxTokensKey::MaxTokens,
            classify_upstream_busy: true,
        }
    }

    /// 通用 OpenAI 兼容方言。
    pub fn openai_compat() -> Self {
        Dialect {
            reasoning_field: ReasoningField::ReasoningContent,
            supports_tool_choice: true,
            max_tokens_key: MaxTokensKey::MaxTokens,
            classify_upstream_busy: false,
        }
    }
}

// ---------------------------------------------------------------------------
// 协议种类
// ---------------------------------------------------------------------------

/// 协议形态。决定用哪个 `ChatProtocol` 实现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolKind {
    /// OpenAI 兼容 `/chat/completions`：覆盖 DeepSeek / 智谱兼容 / Kimi / OpenRouter …
    OpenAiCompat,
    // 可扩展为 Anthropic（Messages API）、ZhipuNative（JWT）等。
}

// ---------------------------------------------------------------------------
// Provider 能力族 / 媒体方言 / 思考参数
// ---------------------------------------------------------------------------

/// 媒体 content part 的 wire 方言。
///
/// 智谱与 OpenAI 兼容端点接受 `image_url` / `video_url` / `file_url`；DeepSeek 只接受
/// `image_url` 与 `file`（`file_id` / `file_data`），且没有 video part。协议层必须按
/// 方言映射，不能把智谱的 part 直接透传给 DeepSeek。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaWire {
    /// OpenAI / 智谱兼容：`image_url` / `video_url` / `file_url`。
    OpenAiCompat,
    /// DeepSeek：`image_url` + `file`（无 video）。
    DeepSeek,
}

/// Provider 能力族：按 base_url host 判定，用于方言级分支（媒体 / 思考校验）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFlavor {
    Zhipu,
    DeepSeek,
    /// 阿里云百炼（DashScope compatible-mode）：千问家族。
    Qwen,
    /// Moonshot（Kimi）。
    Moonshot,
    /// 腾讯混元（TokenHub / 混元兼容端点）。
    Hunyuan,
    Generic,
}

/// 该主机是否属于能力族的官方域名族。`ProviderFlavor::detect` 与运行时「条目
/// 端点必须是官方端点」的校验共用同一份事实源：新增官方区域 / 工作区端点只改这里，
/// 避免检测与放行名单漂移（2026-12-16 dsh r2）。
pub fn official_flavor_host(flavor: ProviderFlavor, host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    match flavor {
        ProviderFlavor::DeepSeek => host == "api.deepseek.com" || host.ends_with(".deepseek.com"),
        ProviderFlavor::Zhipu => host == "bigmodel.cn" || host.ends_with(".bigmodel.cn"),
        // DashScope 兼容模式（中国 dashscope.aliyuncs.com / 国际
        // dashscope-intl.aliyuncs.com / 工作区专属 *.maas.aliyuncs.com 域名族）。
        ProviderFlavor::Qwen => {
            host == "dashscope.aliyuncs.com"
                || host.ends_with(".dashscope.aliyuncs.com")
                || host == "dashscope-intl.aliyuncs.com"
                || host.ends_with(".dashscope-intl.aliyuncs.com")
                || host.ends_with(".maas.aliyuncs.com")
        }
        // Moonshot / Kimi：中国 api.moonshot.cn、国际 api.moonshot.ai、
        // Kimi Code 端点 api.kimi.com / api.kimi.ai。
        ProviderFlavor::Moonshot => {
            host == "moonshot.cn"
                || host.ends_with(".moonshot.cn")
                || host == "moonshot.ai"
                || host.ends_with(".moonshot.ai")
                || host == "kimi.com"
                || host.ends_with(".kimi.com")
                || host == "kimi.ai"
                || host.ends_with(".kimi.ai")
        }
        // 腾讯混元：经典兼容端点 api.hunyuan.cloud.tencent.com 与 TokenHub
        // 统一网关 tokenhub.tencentmaas.com（含国际 tokenhub-intl）。
        ProviderFlavor::Hunyuan => {
            host == "hunyuan.cloud.tencent.com"
                || host.ends_with(".hunyuan.cloud.tencent.com")
                || host == "tencentmaas.com"
                || host.ends_with(".tencentmaas.com")
        }
        ProviderFlavor::Generic => false,
    }
}

impl ProviderFlavor {
    /// 按 base_url host 判定（只看官方域名；代理/自定义端点必须显式配置 flavor）。
    pub fn detect(base_url: &str) -> Self {
        let Some(host) = reqwest::Url::parse(base_url)
            .ok()
            .and_then(|url| url.host_str().map(|host| host.to_ascii_lowercase()))
        else {
            return Self::Generic;
        };
        [
            Self::DeepSeek,
            Self::Zhipu,
            Self::Qwen,
            Self::Moonshot,
            Self::Hunyuan,
        ]
        .into_iter()
        .find(|flavor| official_flavor_host(*flavor, &host))
        .unwrap_or(Self::Generic)
    }

    /// 解析配置里的显式能力族（`zhipu` / `deepseek` / `qwen` / `moonshot` / `hunyuan` /
    /// `generic`）。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "zhipu" => Some(Self::Zhipu),
            "deepseek" => Some(Self::DeepSeek),
            "qwen" | "dashscope" => Some(Self::Qwen),
            "moonshot" | "kimi" => Some(Self::Moonshot),
            "hunyuan" | "tencent" => Some(Self::Hunyuan),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }

    /// 默认媒体方言（可被 `ProviderEntry.media_wire` 覆盖）。
    pub fn media_wire(self) -> MediaWire {
        match self {
            Self::DeepSeek => MediaWire::DeepSeek,
            // 千问 / Kimi / 混元的兼容端点都收 OpenAI 形态的 image_url part
            //（Kimi 另有 video_url，与智谱同构）。
            _ => MediaWire::OpenAiCompat,
        }
    }
}

/// 千问「档位直传」模型：qwen4 / qwen3.8 系列走 `reasoning_effort` 档位
///（low/medium/xhigh）；其余千问模型只有 `enable_thinking` 开关。
pub fn is_qwen_effort_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.contains("qwen4") || model.contains("qwen3.8")
}

/// 千问模型是否支持 `enable_thinking` 参数：qwen4 / qwen3.8（档位型也支持显式
/// 关闭）与 qwen3 系列（qwen3 / qwen3.5 / qwen3-vl / qwen3-omni …）。旧千问模型
///（qwen-vl / qwen2.5 / qwen-plus / qwen-turbo 等）不认该参数——选项、配置校验与
/// wire 注入共用这一份判定，不能凭能力族（按域名）一刀切（2026-12-16 dsh r3 P2）。
pub fn qwen_supports_enable_thinking(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    is_qwen_effort_model(&model) || model.starts_with("qwen3")
}

/// 模型选择器和两层配置校验共用；Kimi Code 使用不带 kimi- 的别名。
pub fn kimi_k3_efforts(model: &str) -> &'static [&'static str] {
    match model.trim().to_ascii_lowercase().as_str() {
        "kimi-k3.2-flash" | "k3.2-flash" => &["low", "medium", "high", "xhigh", "max"],
        _ if is_kimi_k3_model(model) => &["low", "high", "max"],
        _ => &[],
    }
}

/// Kimi K3 系列：思考常开（不可关闭），档位走 `reasoning_effort`。
pub fn is_kimi_k3_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.starts_with("kimi-k3") || model.starts_with("k3")
}

/// Kimi K2.x 系列：只有 `thinking` 对象开关（disabled/enabled），没有档位。
/// 旧 `moonshot-v1-*` / `kimi-for-coding` 等模型不认 `thinking` 字段——选项、两层
/// 校验与 wire 注入必须共用这一份判定，不能按能力族（按域名）一刀切（dsh r9 P2）。
pub fn is_kimi_k2_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.starts_with("kimi-k2")
}

/// 腾讯混元「档位直传」模型（hy4 系列，含 hy4 / hy4-flash / hy4-preview：官方
/// `reasoning_effort` 只接受 `high` / `no_think`）；hy3 等其余混元模型只有 thinking
/// 开关、没有档位。
pub fn is_hunyuan_effort_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.starts_with("hy4")
}

/// 把历史档位归一到当前模型值域：hy4 系列（含 hy4-flash）官方只收 `high` /
/// `no_think`，v2.8.74 及之前允许的 `low`（配置 / 会话 KV / UI 选择）统一按
/// `high` 处理。配置装配、会话恢复、显式 setter 与 wire 共用这一份判定，
/// 不依赖 proxy/条目的 flavor 是否显式声明。
pub fn normalize_effort_for_model(model: &str, effort: &str) -> String {
    if is_hunyuan_effort_model(model) && effort == "low" {
        "high".to_string()
    } else {
        effort.to_string()
    }
}

/// provider 级显式思考参数。
///
/// `None` = 未显式配置：保持既有行为（DeepSeek 走服务端默认；智谱 glm-5.3-flash
/// 仍注入官方推荐默认）。`thinking = Some(false)` 表示关闭思考（仅 DeepSeek 允许）。
#[derive(Debug, Clone, Default)]
pub struct ReasoningConfig {
    pub thinking: Option<bool>,
    pub effort: Option<String>,
}

// ---------------------------------------------------------------------------
// Provider 配置
// ---------------------------------------------------------------------------

/// 一个 provider 的完整身份配置。
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    /// 名字，如 "deepseek"；也用于在配置里被 `llm.provider` 选中。
    pub name: String,
    /// base URL（**不含** `/chat/completions`）。例：`https://api.deepseek.com/v1`。
    pub base_url: String,
    pub auth: AuthScheme,
    /// API key（密文包装，防意外打印）。
    pub api_key: SecretString,
    /// 默认模型名。
    pub default_model: String,
    pub protocol: ProtocolKind,
    pub dialect: Dialect,
    /// 能力族：媒体映射与思考参数校验按它分支。
    pub flavor: ProviderFlavor,
    /// 媒体 part 方言（默认由 flavor 推导，可被配置覆盖）。
    pub media_wire: MediaWire,
    /// 显式思考参数（缺省 = 服务端默认 / 既有推荐值）。
    pub reasoning: ReasoningConfig,
    /// 单轮最大输出 token。
    pub max_tokens: u32,
    /// 单次 LLM HTTP 请求的总超时（秒）。
    pub request_timeout_secs: u64,
    /// 单轮允许的最大工具调用数（默认 256）。
    ///
    /// 解析时超出即拒绝整轮，避免静默截断工具链。该值是【本地解析端安全阀】，
    /// **不**随请求发给模型；若模型一轮内并行调用超过此数（如批量导入多文档），
    /// 可在 `rclaw.toml` 的 `[llm] max_tool_calls` 调大。
    pub max_tool_calls: usize,
}

impl ProviderConfig {
    /// 本机用量按账户隔离，同一密钥切模型仍归到同一账户。指纹不发到 UI。
    pub fn usage_account_key(&self) -> String {
        use secrecy::ExposeSecret;
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for value in [
            self.name.as_str(),
            self.base_url.trim_end_matches('/'),
            self.api_key.expose_secret(),
        ] {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }

    /// 冻结的路由身份（不含密钥）：名字/模型/协议/方言/base URL 的稳定摘要。
    /// 同名同模型但换了端点的配置必须得到不同键（§15.1/§16.1）。
    pub fn route_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let material = format!(
            "{}\n{}\n{:?}\n{:?}\n{}",
            self.name, self.default_model, self.protocol, self.dialect, self.base_url
        );
        let digest = Sha256::digest(material.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        hex.chars().take(16).collect()
    }

    /// 付费路由的完整标签（与桌面提交的 route_tag 同算法）。
    pub fn paid_route_tag(&self) -> String {
        format!(
            "paid:{}:{}:{}",
            self.name,
            self.default_model,
            self.route_key()
        )
    }
}

/// 构造前的最终配置预检：保存/热切换前就拒绝「启动时也会拒绝」的配置。
///
/// 校验对象必须是**最终**生效值（profile 覆盖之后），否则会出现「保存成功、
/// 首个请求或下次重启才报错」的半套状态。错误文案只带字段名与模型名，不回显 key。
pub fn validate_provider_config(cfg: &ProviderConfig) -> Result<(), LlmError> {
    if cfg.request_timeout_secs == 0 {
        return Err(LlmError::Config(
            "request_timeout_secs 必须大于 0".to_string(),
        ));
    }
    if cfg.max_tokens == 0 {
        return Err(LlmError::Config("max_tokens 必须大于 0".to_string()));
    }
    if cfg.max_tool_calls == 0 {
        return Err(LlmError::Config("max_tool_calls 必须大于 0".to_string()));
    }
    if cfg.default_model.trim().is_empty() {
        return Err(LlmError::Config("model 为空".to_string()));
    }
    if cfg.api_key.expose_secret().trim().is_empty() {
        return Err(LlmError::Config(format!(
            "provider '{}' 的 api_key 为空",
            cfg.name
        )));
    }
    // 完整鉴权头预检：非法 header 名/值（非可见 ASCII 等）在保存前就拒绝，
    // 不能等第一个请求才报错。错误文案不回显 key。
    match &cfg.auth {
        AuthScheme::Bearer => {
            let value = format!("Bearer {}", cfg.api_key.expose_secret());
            reqwest::header::HeaderValue::from_str(&value).map_err(|_| {
                LlmError::Config(format!(
                    "provider '{}' 的 api_key 含非法 header 字节",
                    cfg.name
                ))
            })?;
        }
        AuthScheme::ApiKey { header } => {
            reqwest::header::HeaderName::from_bytes(header.as_bytes()).map_err(|_| {
                LlmError::Config(format!(
                    "provider '{}' 的鉴权 header 名非法（只允许 HTTP token 字符）",
                    cfg.name
                ))
            })?;
            reqwest::header::HeaderValue::from_str(cfg.api_key.expose_secret()).map_err(|_| {
                LlmError::Config(format!(
                    "provider '{}' 的 api_key 含非法 header 字节",
                    cfg.name
                ))
            })?;
        }
    }
    let url = reqwest::Url::parse(&cfg.base_url).map_err(|error| {
        LlmError::Config(format!(
            "provider '{}' 的 base_url 无法解析为 URL: {error}",
            cfg.name
        ))
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(LlmError::Config(format!(
            "provider '{}' 的 base_url 协议必须为 http/https",
            cfg.name
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(LlmError::Config(format!(
            "provider '{}' 的 base_url 不允许包含用户名或密码",
            cfg.name
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(LlmError::Config(format!(
            "provider '{}' 的 base_url 不允许包含 query 或 fragment",
            cfg.name
        )));
    }

    let thinking = cfg.reasoning.thinking;
    let effort = cfg
        .reasoning
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if thinking == Some(false) && effort.is_some() {
        return Err(LlmError::Config(format!(
            "provider '{}' 关闭思考时不能同时设置 reasoning_effort",
            cfg.name
        )));
    }
    let model = cfg.default_model.trim().to_ascii_lowercase();
    if thinking == Some(false) && cfg.flavor == ProviderFlavor::Zhipu && model == "glm-5.3-flash" {
        return Err(LlmError::Config(format!(
            "provider '{}' 的 glm-5.3-flash 官方强制开启思考，不能关闭",
            cfg.name
        )));
    }
    // Kimi K3 系列思考常开：不提供关闭开关（K2.x 才有 thinking 对象开关）。
    if thinking == Some(false) && cfg.flavor == ProviderFlavor::Moonshot && is_kimi_k3_model(&model)
    {
        return Err(LlmError::Config(format!(
            "provider '{}' 的 {} 官方思考常开，不能关闭",
            cfg.name, cfg.default_model
        )));
    }
    // 旧千问模型（qwen-vl / qwen-plus 等非 qwen3+/qwen4 系）不认 enable_thinking：
    // 配置层拒绝显式 thinking，与选项 / wire 注入同一份模型判定（dsh r3 P2）。
    if cfg.flavor == ProviderFlavor::Qwen
        && !qwen_supports_enable_thinking(&model)
        && thinking.is_some()
    {
        return Err(LlmError::Config(format!(
            "provider '{}' 的 {} 不支持 enable_thinking 思考开关，不能设置 thinking",
            cfg.name, cfg.default_model
        )));
    }
    // 旧 Moonshot 模型（moonshot-v1-* / kimi-for-coding 等非 K3/K2.x）不认
    // thinking 对象开关：配置层拒绝显式 thinking，与选项 / wire 门控一致（dsh r9 P2）。
    if cfg.flavor == ProviderFlavor::Moonshot
        && !is_kimi_k3_model(&model)
        && !is_kimi_k2_model(&model)
        && thinking.is_some()
    {
        return Err(LlmError::Config(format!(
            "provider '{}' 的 {} 不支持 thinking 思考开关，不能设置 thinking",
            cfg.name, cfg.default_model
        )));
    }
    if let Some(effort) = effort {
        let allowed = match cfg.flavor {
            ProviderFlavor::DeepSeek => matches!(effort, "none" | "low" | "high" | "max"),
            ProviderFlavor::Zhipu if model == "glm-5.3-flash" || model == "glm-5.4" => {
                matches!(effort, "low" | "high" | "max")
            }
            // 千问 qwen4 / qwen3.8：档位直传 reasoning_effort（low/medium/xhigh）。
            // 它们不支持 thinking_budget 与 reasoning_effort 同设，本库不发 thinking_budget。
            ProviderFlavor::Qwen if is_qwen_effort_model(&model) => {
                matches!(effort, "low" | "medium" | "xhigh")
            }
            // 其余千问模型只有 enable_thinking 开关，没有档位。
            ProviderFlavor::Qwen => false,
            ProviderFlavor::Moonshot => kimi_k3_efforts(&model).contains(&effort),
            // 腾讯混元 hy4 系列（含 hy4-flash）：官方只收 high / no_think；配置层
            // 保留 none（关闭）与历史 low（wire 映射 high）以兼容旧配置；hy3 等
            // 开关型模型没有档位。
            ProviderFlavor::Hunyuan if is_hunyuan_effort_model(&model) => {
                matches!(effort, "none" | "low" | "high")
            }
            ProviderFlavor::Hunyuan => false,
            _ => true,
        };
        if !allowed {
            return Err(LlmError::Config(format!(
                "provider '{}' 的 reasoning_effort '{}' 超出模型 '{}' 的支持范围",
                cfg.name, effort, cfg.default_model
            )));
        }
    }
    Ok(())
}

impl ProviderConfig {
    /// 构造一份 DeepSeek 默认配置（key 由调用方填入）。
    pub fn deepseek(api_key: SecretString) -> Self {
        ProviderConfig {
            name: "deepseek".into(),
            base_url: "https://api.deepseek.com/v1".into(),
            auth: AuthScheme::Bearer,
            api_key,
            default_model: "deepseek-v4-pro".into(),
            protocol: ProtocolKind::OpenAiCompat,
            dialect: Dialect::deepseek(),
            flavor: ProviderFlavor::DeepSeek,
            media_wire: MediaWire::DeepSeek,
            reasoning: ReasoningConfig::default(),
            max_tokens: 4096,
            request_timeout_secs: 300,
            max_tool_calls: 256,
        }
    }

    /// 当前 provider 选中的默认模型是否支持多模态输入。
    pub fn supports_multimodal(&self) -> bool {
        model_supports_multimodal(&self.default_model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_known_multimodal_models() {
        assert!(model_supports_multimodal("glm-5.3-flash"));
        assert!(model_supports_multimodal(" GLM-5.3-Flash "));
        // 旧多模态模型仍在线、skills 仍直连，存量配置须保持多模态判定为真。
        assert!(model_supports_multimodal("GLM-5V-Turbo"));
        // 5.4 是当前原生多模态旗舰。
        assert!(model_supports_multimodal("glm-5.4"));
        // DeepSeek flash 系支持图像输入（含仍被接受的旧别名）。
        assert!(model_supports_multimodal("deepseek-flash"));
        assert!(model_supports_multimodal(" DEEPSEEK-FLASH "));
        assert!(model_supports_multimodal("deepseek-v4-flash"));
        // 纯文本模型绝不能误判为多模态。
        assert!(!model_supports_multimodal("glm-5.3"));
        assert!(!model_supports_multimodal("deepseek-v4-pro"));
    }

    #[test]
    fn hy41_flash_keeps_vision_and_normalizes_legacy_effort() {
        let model = "hy4-flash";
        assert!(model_supports_multimodal(model));
        assert!(is_hunyuan_effort_model(model));
        assert_eq!(normalize_effort_for_model(model, "low"), "high");
        assert_eq!(normalize_effort_for_model(model, "high"), "high");
    }

    #[test]
    fn usage_account_key_separates_credentials_but_groups_models() {
        let mut cfg = ProviderConfig::deepseek(SecretString::from(String::from("key-a")));
        let key = cfg.usage_account_key();
        cfg.default_model = "deepseek-v4-pro".into();
        assert_eq!(cfg.usage_account_key(), key);
        cfg.api_key = SecretString::from(String::from("key-b"));
        assert_ne!(cfg.usage_account_key(), key);
    }

    /// 千问 / Kimi / 混元的档位值域与思考开关校验（三家方言各自不同）。
    #[test]
    fn validates_new_provider_flavor_effort_ranges() {
        fn flavored(model: &str, flavor: ProviderFlavor) -> ProviderConfig {
            let mut cfg = ProviderConfig::deepseek(SecretString::from(String::from("sk-test")));
            cfg.name = "new".into();
            cfg.default_model = model.into();
            cfg.flavor = flavor;
            cfg
        }

        // qwen4-max（档位直传）：low/medium/xhigh 合法；high 越界。
        let mut cfg = flavored("qwen4-max", ProviderFlavor::Qwen);
        cfg.reasoning.effort = Some("xhigh".into());
        assert!(validate_provider_config(&cfg).is_ok());
        cfg.reasoning.effort = Some("medium".into());
        assert!(validate_provider_config(&cfg).is_ok());
        cfg.reasoning.effort = Some("high".into());
        assert!(validate_provider_config(&cfg).is_err());

        // qwen3.5-plus（开关型）：不接受任何档位。
        let mut cfg = flavored("qwen3.5-plus", ProviderFlavor::Qwen);
        cfg.reasoning.effort = Some("low".into());
        assert!(validate_provider_config(&cfg).is_err());
        // 开关型关闭思考合法（enable_thinking:false）。
        cfg.reasoning.effort = None;
        cfg.reasoning.thinking = Some(false);
        assert!(validate_provider_config(&cfg).is_ok());

        // 旧千问模型（qwen-vl / qwen-plus 等）不认 enable_thinking：显式 thinking
        // 被拒（与选项 / wire 注入同一模型判定，dsh r3 P2）。
        let mut cfg = flavored("qwen-vl-max", ProviderFlavor::Qwen);
        cfg.reasoning.thinking = Some(true);
        assert!(validate_provider_config(&cfg).is_err());
        cfg.reasoning.thinking = Some(false);
        assert!(validate_provider_config(&cfg).is_err());
        cfg.reasoning.thinking = None;
        assert!(validate_provider_config(&cfg).is_ok());

        for model in ["kimi-k3.2-flash", "k3.2-flash"] {
            let mut cfg = flavored(model, ProviderFlavor::Moonshot);
            for effort in ["low", "medium", "high", "xhigh", "max"] {
                cfg.reasoning.effort = Some(effort.into());
                assert!(validate_provider_config(&cfg).is_ok());
            }
            cfg.default_model = "kimi-k3.1-pro".into();
            assert!(validate_provider_config(&cfg).is_ok());
            cfg.reasoning.effort = Some("xhigh".into());
            assert!(validate_provider_config(&cfg).is_err());
        }
        // kimi-k3.1-pro：low/high/max 合法；关闭思考被拒（K3 思考常开）。
        let mut cfg = flavored("kimi-k3.1-pro", ProviderFlavor::Moonshot);
        cfg.reasoning.effort = Some("high".into());
        assert!(validate_provider_config(&cfg).is_ok());
        cfg.reasoning.effort = Some("max".into());
        assert!(validate_provider_config(&cfg).is_ok());
        cfg.reasoning.effort = None;
        cfg.reasoning.thinking = Some(false);
        assert!(validate_provider_config(&cfg).is_err());

        // kimi-k2.6（开关型）：无档位；关闭思考合法。
        let mut cfg = flavored("kimi-k2.6", ProviderFlavor::Moonshot);
        cfg.reasoning.effort = Some("high".into());
        assert!(validate_provider_config(&cfg).is_err());
        cfg.reasoning.effort = None;
        cfg.reasoning.thinking = Some(false);
        assert!(validate_provider_config(&cfg).is_ok());

        // 旧 Moonshot 模型（moonshot-v1-* / kimi-for-coding）不认 thinking 开关：
        // 显式 thinking 被拒（与选项 / wire 门控同一模型判定，dsh r9 P2）。
        for old in ["moonshot-v1-128k", "kimi-for-coding"] {
            let mut cfg = flavored(old, ProviderFlavor::Moonshot);
            cfg.reasoning.thinking = Some(true);
            assert!(validate_provider_config(&cfg).is_err(), "{old}");
            cfg.reasoning.thinking = Some(false);
            assert!(validate_provider_config(&cfg).is_err(), "{old}");
            cfg.reasoning.thinking = None;
            assert!(validate_provider_config(&cfg).is_ok(), "{old}");
        }

        // hy4 / hy4-flash：none（关闭）/ low（历史兼容，wire 映射 high）/ high 合法；
        // xhigh / max 越界。
        for model in ["hy4", "hy4-flash"] {
            let mut cfg = flavored(model, ProviderFlavor::Hunyuan);
            cfg.reasoning.effort = Some("high".into());
            assert!(validate_provider_config(&cfg).is_ok(), "{model}");
            cfg.reasoning.effort = Some("none".into());
            assert!(validate_provider_config(&cfg).is_ok(), "{model}");
            cfg.reasoning.effort = Some("xhigh".into());
            assert!(validate_provider_config(&cfg).is_err(), "{model}");
            cfg.reasoning.effort = Some("max".into());
            assert!(validate_provider_config(&cfg).is_err(), "{model}");
        }
    }

    #[test]
    fn provider_reports_current_model_multimodal_capability() {
        let mut cfg = ProviderConfig::deepseek(SecretString::from(String::from("sk-test")));
        assert!(!cfg.supports_multimodal());
        assert_eq!(cfg.request_timeout_secs, 300);
        assert_eq!(cfg.max_tool_calls, 256);

        cfg.default_model = "glm-5.3-flash".into();
        assert!(cfg.supports_multimodal());
    }

    #[test]
    fn validate_rejects_final_config_that_would_fail_at_first_request() {
        let base = || ProviderConfig::deepseek(SecretString::from(String::from("sk-test")));

        // 非法头字符（非可见 ASCII）在构造期就该被拒。
        let mut cfg = base();
        cfg.api_key = SecretString::from(String::from("bad\u{7f}key"));
        assert!(validate_provider_config(&cfg).is_err());

        // 空 key / 非法 endpoint / 关闭思考同时带档位 / 档位越界。
        let mut cfg = base();
        cfg.api_key = SecretString::from(String::new());
        assert!(validate_provider_config(&cfg).is_err());

        let mut cfg = base();
        cfg.base_url = "ftp://api.deepseek.com/v1".into();
        assert!(validate_provider_config(&cfg).is_err());

        let mut cfg = base();
        cfg.reasoning.thinking = Some(false);
        cfg.reasoning.effort = Some("high".into());
        assert!(validate_provider_config(&cfg).is_err());

        let mut cfg = base();
        cfg.default_model = "deepseek-flash".into();
        cfg.reasoning.effort = Some("medium".into());
        assert!(validate_provider_config(&cfg).is_err());

        // 合法组合：DeepSeek 可关闭思考；GLM-5.3-Flash 只收 low/high/max。
        let mut cfg = base();
        cfg.reasoning.thinking = Some(false);
        assert!(validate_provider_config(&cfg).is_ok());

        let mut cfg = base();
        cfg.flavor = ProviderFlavor::Zhipu;
        cfg.base_url = "https://open.bigmodel.cn/api/coding/paas/v4".into();
        cfg.default_model = "glm-5.3-flash".into();
        cfg.reasoning.thinking = Some(true);
        cfg.reasoning.effort = Some("max".into());
        assert!(validate_provider_config(&cfg).is_ok());
        cfg.reasoning.thinking = Some(false);
        assert!(validate_provider_config(&cfg).is_err());
    }
}
