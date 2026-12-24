//! 网页账号型免费模型（WebAccount provider）。
//!
//! 与 [`crate::ProtocolProvider`] 的区别：这些模型没有公开的 OpenAI 兼容 API，
//! 而是**复用用户在厂商网页/App 上的登录态**，调用厂商自己的私有 HTTP 接口。
//!
//! 设计约束（见 `docs/free-web-models-design.md`）：
//! - 运行时**不依赖浏览器**：登录一次拿到 token/cookie 后，用 reqwest 直连；
//! - 文本模式：不发送 tools、skill 提示与工具调用历史（[`projection`]）；
//! - 服务端有状态：本实现采用「无状态 transcript」模式——每次把纯文本历史投影成
//!   一段记录随请求发送，因此 RClaw 的会话切换/重试/压缩语义完全由本地 store 决定；
//! - 多模态：仅当前用户消息的图片随请求上传，历史图片降级为占位符；
//! - 模型目录是动态的（[`catalog`]），会话模型 id 统一为 `vendor/model`。

pub mod catalog;
pub mod credential;
pub mod login;
pub mod projection;
pub mod sse;
pub mod store;
pub mod vendors;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use rclaw_core::{ChatOutcome, ChatRequest, FinishReason, TokenUsage};

use crate::config::{
    AuthScheme, Dialect, MediaWire, ProtocolKind, ProviderConfig, ProviderFlavor, ReasoningConfig,
};
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText, Provider};

pub use catalog::{canonical_id, parse_canonical, CatalogRegistry, WebModel};

pub const ZAI_GLOBAL_ORIGIN: &str = "https://chat.z.ai";
pub const ZAI_CHINA_ORIGIN: &str = "https://zchat.z.ai";

pub fn zai_login_origin(origin: &str) -> Option<&'static str> {
    match origin {
        ZAI_GLOBAL_ORIGIN => Some(ZAI_GLOBAL_ORIGIN),
        ZAI_CHINA_ORIGIN => Some(ZAI_CHINA_ORIGIN),
        _ => None,
    }
}

pub const MINIMAX_GLOBAL_ORIGIN: &str = "https://agent.minimax.io";
pub const MINIMAX_CHINA_ORIGIN: &str = "https://agent.minimax.cn";

pub fn minimax_login_origin(origin: &str) -> Option<&'static str> {
    match origin {
        MINIMAX_GLOBAL_ORIGIN => Some(MINIMAX_GLOBAL_ORIGIN),
        MINIMAX_CHINA_ORIGIN => Some(MINIMAX_CHINA_ORIGIN),
        _ => None,
    }
}

fn minimax_credential_origin(credential: &WebCredential) -> Option<&'static str> {
    minimax_login_origin(
        credential
            .fields
            .get("login_origin")
            .map(String::as_str)
            .unwrap_or(MINIMAX_GLOBAL_ORIGIN),
    )
}

/// 第一梯队支持的网页模型厂商。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebVendor {
    /// 智谱国际版 Z.ai（chat.z.ai）
    Zai,
    /// 智谱清言（chatglm.cn）
    Glm,
    /// DeepSeek 网页版（chat.deepseek.com）
    DeepSeek,
    /// Kimi 网页版（kimi.com）
    Kimi,
    /// 腾讯元宝（yuanbao.tencent.com）
    Yuanbao,
    /// 小米 MiMo（mimo.mi.com/studio；2026-12-09 迁自 aistudio.xiaomimimo.com）
    Mimo,
    /// MiniMax Agent（agent.minimax.io）
    Minimax,
}

impl WebVendor {
    pub const ALL: [WebVendor; 7] = [
        WebVendor::Zai,
        WebVendor::Glm,
        WebVendor::DeepSeek,
        WebVendor::Kimi,
        WebVendor::Yuanbao,
        WebVendor::Mimo,
        WebVendor::Minimax,
    ];

    /// 是否有 refresh 接口（到期可自动续期；其余需重新登录）。
    pub fn refreshable(self) -> bool {
        matches!(self, WebVendor::Glm | WebVendor::Kimi | WebVendor::Zai)
    }

    /// 在 RClaw 内的 provider 名（与 rclaw.toml 的 API provider 区分开）。
    pub fn id(self) -> &'static str {
        match self {
            WebVendor::Zai => "zai-web",
            WebVendor::Glm => "glm-web",
            WebVendor::DeepSeek => "deepseek-web",
            WebVendor::Kimi => "kimi-web",
            WebVendor::Yuanbao => "yuanbao-web",
            WebVendor::Mimo => "mimo-web",
            WebVendor::Minimax => "minimax-web",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WebVendor::Zai => "Z.ai",
            WebVendor::Glm => "智谱清言",
            WebVendor::DeepSeek => "DeepSeek 网页版",
            WebVendor::Kimi => "Kimi 网页版",
            WebVendor::Yuanbao => "腾讯元宝",
            WebVendor::Mimo => "小米 MiMo",
            WebVendor::Minimax => "MiniMax",
        }
    }

    /// UI 徽标用的短名（首字母/品牌缩写）。
    pub fn badge(self) -> &'static str {
        match self {
            WebVendor::Zai => "Z",
            WebVendor::Glm => "智",
            WebVendor::DeepSeek => "DS",
            WebVendor::Kimi => "K",
            WebVendor::Yuanbao => "元",
            WebVendor::Mimo => "M",
            WebVendor::Minimax => "MM",
        }
    }

    /// 品牌色（v1 徽标背景，不引入第三方图标资源）。
    pub fn color(self) -> &'static str {
        match self {
            WebVendor::Zai => "#3b5bdb",
            WebVendor::Glm => "#1c7ed6",
            WebVendor::DeepSeek => "#4c6ef5",
            WebVendor::Kimi => "#12b886",
            WebVendor::Yuanbao => "#f76707",
            WebVendor::Mimo => "#e8590c",
            WebVendor::Minimax => "#7048e8",
        }
    }

    pub fn login_url(self) -> &'static str {
        match self {
            WebVendor::Zai => "https://chat.z.ai/",
            WebVendor::Glm => "https://chatglm.cn/",
            WebVendor::DeepSeek => "https://chat.deepseek.com/",
            WebVendor::Kimi => "https://www.kimi.com/",
            WebVendor::Yuanbao => "https://yuanbao.tencent.com/chat",
            // 2026-12-09 站点迁移：旧域 aistudio.xiaomimimo.com 302 到新域。
            WebVendor::Mimo => "https://mimo.mi.com/studio/",
            WebVendor::Minimax => "https://agent.minimax.io/",
        }
    }

    /// API origin（凭据只发往该 host；上传 host 另见 [`login`] 的用途表）。
    pub fn api_origin(self) -> &'static str {
        match self {
            WebVendor::Zai => ZAI_GLOBAL_ORIGIN,
            WebVendor::Glm => "https://chatglm.cn",
            WebVendor::DeepSeek => "https://chat.deepseek.com",
            WebVendor::Kimi => "https://www.kimi.com",
            WebVendor::Yuanbao => "https://yuanbao.tencent.com",
            WebVendor::Mimo => "https://mimo.mi.com",
            WebVendor::Minimax => MINIMAX_GLOBAL_ORIGIN,
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        let id = id.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|vendor| vendor.id() == id)
    }

    pub fn credential_fields(self) -> &'static [CredentialField] {
        match self {
            WebVendor::Zai => ZAI_FIELDS,
            WebVendor::Glm => GLM_FIELDS,
            WebVendor::DeepSeek => DEEPSEEK_FIELDS,
            WebVendor::Kimi => KIMI_FIELDS,
            WebVendor::Yuanbao => YUANBAO_FIELDS,
            WebVendor::Mimo => MIMO_FIELDS,
            WebVendor::Minimax => MINIMAX_FIELDS,
        }
    }
}

const ZAI_FIELDS: &[CredentialField] = &[
    CredentialField::required("token", "访问令牌", "登录后自动提取 localStorage.token"),
    CredentialField::optional("cookie", "整段 Cookie（可选）", "登录后自动提取"),
];

const GLM_FIELDS: &[CredentialField] = &[
    CredentialField::required(
        "refresh_token",
        "refresh token",
        "登录后自动提取 cookie chatglm_refresh_token",
    ),
    CredentialField::optional("access_token", "access token（可选）", "自动刷新"),
    CredentialField::optional("user_id", "user_id（可选）", "cookie chatglm_user_id"),
    CredentialField::optional("cookie", "整段 Cookie（可选）", "自动提取"),
];

const DEEPSEEK_FIELDS: &[CredentialField] = &[
    CredentialField::required(
        "token",
        "userToken",
        "登录后自动提取 localStorage.userToken",
    ),
    CredentialField::required("cookie", "Cookie", "登录后自动提取"),
    CredentialField::optional("hif_dliq", "x-hif-dliq（可选）", "请求头 x-hif-dliq"),
    CredentialField::optional("hif_leim", "x-hif-leim（可选）", "请求头 x-hif-leim"),
];

const KIMI_FIELDS: &[CredentialField] = &[
    CredentialField::required("token", "access token", "登录后自动提取"),
    CredentialField::optional("refresh_token", "refresh token（可选）", "自动续期"),
    CredentialField::optional("device_id", "device id（可选）", "x-msh-device-id"),
    CredentialField::optional("cookie", "Cookie（可选）", "自动提取"),
];

const YUANBAO_FIELDS: &[CredentialField] = &[
    // 身份 / 目录 / 聊天各自独立的端点材料（R20-06），缺一不可。
    CredentialField::optional(
        "cookie_profile",
        "/api/getuserinfo 路径 Cookie",
        "登录后自动提取（/api/getuserinfo 实际携带）",
    ),
    CredentialField::required(
        "cookie_models",
        "/api/models 路径 Cookie",
        "登录后自动提取（/api/models 实际携带）",
    ),
    CredentialField::required(
        "cookie_model_list",
        "/api/agent/model/list 路径 Cookie",
        "登录后自动提取（/api/agent/model/list 实际携带）",
    ),
    CredentialField::required(
        "cookie_chat",
        "聊天路径 Cookie",
        "登录后自动提取（/api/chat 父路径采样，对任意子会话路径适用）",
    ),
];

const MIMO_FIELDS: &[CredentialField] = &[
    CredentialField::required(
        "service_token",
        "xiaomichatbot_serviceToken",
        "登录后自动提取 cookie xiaomichatbot_serviceToken",
    ),
    CredentialField::required("user_id", "userId", "登录后自动提取 cookie userId"),
    // 端点材料（R20-06）：身份/配置/聊天各一份。
    CredentialField::required(
        "cookie_identity",
        "身份路径 Cookie",
        "登录后自动提取（/open-apis/user/mi/get 实际携带）",
    ),
    CredentialField::required(
        "cookie_config",
        "配置路径 Cookie",
        "登录后自动提取（/open-apis/bot/config 实际携带）",
    ),
    CredentialField::required(
        "cookie_chat",
        "聊天路径 Cookie",
        "登录后自动提取（/open-apis/react/chat 实际携带）",
    ),
    CredentialField::optional(
        "xiaomichatbot_ph",
        "xiaomichatbot_ph（可选）",
        "自动提取 cookie xiaomichatbot_ph",
    ),
];

const MINIMAX_FIELDS: &[CredentialField] = &[
    CredentialField::required(
        "token",
        "登录令牌 JWT",
        "登录后自动提取 localStorage._token",
    ),
    CredentialField::optional(
        "real_user_id",
        "realUserID（可选）",
        "从登录令牌对应的身份接口核实",
    ),
];

/// 登录时需要的一个凭据字段（全自动提取后会填入；表单仅作为兜底入口）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CredentialField {
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    pub required: bool,
}

impl CredentialField {
    const fn required(key: &'static str, label: &'static str, hint: &'static str) -> Self {
        CredentialField {
            key,
            label,
            hint,
            required: true,
        }
    }

    const fn optional(key: &'static str, label: &'static str, hint: &'static str) -> Self {
        CredentialField {
            key,
            label,
            hint,
            required: false,
        }
    }
}

/// 网页调用的分类错误（§14.7 P1-5）。运行时据此决定 UI 入口（登录/验证码/重试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebErrorKind {
    /// 登录态缺失/过期：需要（重新）登录。
    AuthExpired,
    /// 账号无权限使用该模型。
    Forbidden,
    /// 需要人机验证（Z.ai）。
    Captcha,
    RateLimited,
    QuotaExhausted,
    UploadFailed,
    /// 协议中断（无终止帧/截断/超限）。
    ProtocolAborted,
    /// 成功终止但没有可读文本。
    EmptyAnswer,
    /// 厂商/模型当前不可执行（资格或目录）。
    Unavailable,
    /// 适配器主动拒发/拒发布，但凭据已保留（r5-P2）：续期归属核实未通过
    /// （暂时无法核实，先重试）；不触发自动清除。
    RenewalBlocked,
    /// 本地聊天材料不完整（r6-P2）：已确定必须重新登录才能恢复（如 MiMo
    /// 缺 xiaomichatbot_ph），重试无意义；凭据仍保留不清除。
    MaterialIncomplete,
    /// 超时。
    Timeout,
}

/// Web 外发历史的稳定摘要（id/role/文本块）：确认票据与实际投影的绑定依据。
pub fn web_history_digest(messages: &[rclaw_core::Message]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for message in messages {
        // 结构化序列化（长度前缀 + JSON 转义），避免裸换行/分隔符造成歧义。
        let role = match message.role {
            rclaw_core::Role::User => "user",
            rclaw_core::Role::Assistant => "assistant",
            _ => "other",
        };
        let texts: Vec<&str> = message
            .content
            .iter()
            .filter_map(|block| match block {
                rclaw_core::ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let record = serde_json::json!({
            "id": message.id,
            "role": role,
            "text": texts,
        });
        let encoded = record.to_string();
        hasher.update((encoded.len() as u64).to_be_bytes());
        hasher.update(encoded.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 外发载荷摘要：历史前缀摘要 + 本次正文 + 当前附件 sha 列表（与确认票据同一算法）。
/// 最终投影的摘要：预览/确认/实际请求共用这一份（A04）。
///
/// 覆盖 reference + 有序历史 + 问题 + 媒体描述符，也就是线上真正发送的正文边界。
pub fn web_projection_digest(prompt: &projection::WebPrompt) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(prompt.envelope_json().as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn web_payload_digest(history_digest: &str, text: &str, media_sha256: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut parts = vec![history_digest.to_string(), text.to_string()];
    // 附件 SHA 统一小写：运行时用暂存副本的哈希输出（小写）复算载荷摘要，
    // 大小写变体不能在这里散出两份不同的授权字节（R19 P1-04）。
    parts.extend(media_sha256.iter().map(|sha| sha.to_ascii_lowercase()));
    let joined = serde_json::to_string(&parts).unwrap_or_default();
    let digest = Sha256::digest(joined.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 派发时冻结的外发授权身份（成功回执只标记这一份）。
#[derive(Debug, Clone)]
pub struct EgressAuthorization {
    pub id: String,
    pub generation: u64,
    pub fingerprint: String,
    pub payload_digest: String,
    /// 确认时冻结的最终投影摘要：实际请求必须与之逐字一致（A04）。
    pub projection_digest: String,
}

/// 外发确认前缀是否仍覆盖当前历史（换号/换代/历史被改写即失效）。
pub fn web_egress_prefix_ok(
    binding: &serde_json::Value,
    fingerprint: &str,
    generation: u64,
    history_prefix: &[rclaw_core::Message],
) -> bool {
    let field = |name: &str| {
        binding
            .get(name)
            .and_then(|value| value.as_str())
            .unwrap_or("")
    };
    let bound_len = binding
        .get("history_len")
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as usize;
    field("fingerprint") == fingerprint
        && binding.get("generation").and_then(|value| value.as_u64()) == Some(generation)
        && bound_len <= history_prefix.len()
        && field("history_digest") == web_history_digest(&history_prefix[..bound_len])
}

/// 代际接管资格（R4 P1-02：桌面 preview/status 与 runtime 共用同一判定）。
///
/// 只有「同一份持久账号（指纹 + 凭据发布身份）、完整授权 ID、已建立」的绑定
/// 才允许把绑定代际改写到当前代际。调用方还必须在该绑定原代际上核对历史前缀
/// （`web_egress_prefix_ok`）。
///
/// 返回 `(authorization_id, 绑定代际)`；不满足返回 `None`（走重新授权）。
pub fn web_egress_takeover_candidate(
    binding: &serde_json::Value,
    fingerprint: &str,
    publish_id: &str,
) -> Option<(String, u64)> {
    let field = |name: &str| {
        binding
            .get(name)
            .and_then(|value| value.as_str())
            .unwrap_or("")
    };
    let authorization_id = field("authorization_id");
    let bound_generation = binding.get("generation").and_then(|value| value.as_u64())?;
    let established = binding
        .get("established")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if authorization_id.is_empty()
        || fingerprint.is_empty()
        || field("fingerprint") != fingerprint
        || publish_id.is_empty()
        || field("credential_publish_id") != publish_id
        || !established
    {
        return None;
    }
    Some((authorization_id.to_string(), bound_generation))
}

/// 首次外发授权是否允许本次发送：
/// - 已建立（首个确认轮成功发送过）→ 只需前缀仍被覆盖；
/// - 未建立 → 历史必须与确认时完全一致（不能借确认后追加的历史外发），
///   且本次正文/附件与确认载荷一致。
pub fn web_egress_allows_send(
    binding: &serde_json::Value,
    fingerprint: &str,
    generation: u64,
    history_prefix: &[rclaw_core::Message],
    current_text: &str,
    media_sha256: &[String],
) -> bool {
    if !web_egress_prefix_ok(binding, fingerprint, generation, history_prefix) {
        return false;
    }
    let established = binding
        .get("established")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if established {
        return true;
    }
    let bound_len = binding
        .get("history_len")
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as usize;
    if bound_len != history_prefix.len() {
        return false;
    }
    let history_digest = binding
        .get("history_digest")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    binding
        .get("payload_digest")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        == web_payload_digest(history_digest, current_text, media_sha256)
}

impl WebErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            WebErrorKind::AuthExpired => "auth_expired",
            WebErrorKind::Forbidden => "forbidden",
            WebErrorKind::Captcha => "captcha",
            WebErrorKind::RateLimited => "rate_limited",
            WebErrorKind::QuotaExhausted => "quota_exhausted",
            WebErrorKind::UploadFailed => "upload_failed",
            WebErrorKind::ProtocolAborted => "protocol_aborted",
            WebErrorKind::EmptyAnswer => "empty_answer",
            WebErrorKind::Unavailable => "unavailable",
            WebErrorKind::RenewalBlocked => "renewal_blocked",
            WebErrorKind::MaterialIncomplete => "material_incomplete",
            WebErrorKind::Timeout => "timeout",
        }
    }

    /// 对应 UI 的登录入口（需要用户重新登录）。
    pub fn needs_login(&self) -> bool {
        matches!(self, WebErrorKind::AuthExpired)
    }
}

/// 本地保存的登录凭据（token/cookie/设备头）。字段因厂商而异，见
/// [`WebVendor::credential_fields`]。
///
/// 安全约束：`Debug` 全量脱敏，不实现 `Display`；禁止把字段写入日志/错误/导出。
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebCredential {
    pub vendor: String,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    #[serde(default)]
    pub updated_at: i64,
    /// 凭据过期时间（unix 秒）；None = 未知（启动时走身份校验）。
    #[serde(default)]
    pub expires_at: Option<i64>,
}

impl std::fmt::Debug for WebCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebCredential")
            .field("vendor", &self.vendor)
            .field("fields", &format_args!("<{} redacted>", self.fields.len()))
            .field("updated_at", &self.updated_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl WebCredential {
    pub fn new(vendor: WebVendor, fields: BTreeMap<String, String>) -> Self {
        WebCredential {
            vendor: vendor.id().to_string(),
            fields,
            updated_at: 0,
            expires_at: None,
        }
    }

    pub fn vendor(&self) -> Result<WebVendor> {
        WebVendor::from_id(&self.vendor)
            .ok_or_else(|| LlmError::Config(format!("未知网页模型厂商「{}」", self.vendor)))
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    }

    pub fn require(&self, key: &str, label: &str) -> Result<&str> {
        self.get(key).ok_or_else(|| {
            LlmError::Config(format!(
                "网页模型凭据缺少「{label}」，请重新登录 {} 后再试",
                self.vendor().map(|v| v.label()).unwrap_or("该厂商")
            ))
        })
    }

    /// 校验必需字段齐全（登录对话框保存前也会调用）。
    pub fn validate(&self) -> Result<()> {
        let vendor = self.vendor()?;
        if vendor == WebVendor::Yuanbao {
            vendors::yuanbao::identity_material(self)?;
        }
        // app 手机验证码凭据（方案 B）：access+user_id+device_id 必填、
        // refresh 可选（探针实证 access-only 可聊/目录/续期）；旧 web 登录
        // 格式继续走 credential_fields 必填清单，互不影响。
        if vendor == WebVendor::Glm && vendors::glm::is_phone_credential(self) {
            const REQUIRED: &[(&str, &str)] = &[
                ("access_token", "access token"),
                ("user_id", "user_id"),
                ("device_id", "device_id"),
            ];
            for (key, label) in REQUIRED {
                if self.get(key).is_none() {
                    return Err(LlmError::Config(format!(
                        "{} 缺少必需字段「{label}」，请重新登录",
                        vendor.label()
                    )));
                }
            }
            return Ok(());
        }
        for field in vendor.credential_fields() {
            if field.required && self.get(field.key).is_none() {
                return Err(LlmError::Config(format!(
                    "{} 缺少必需字段「{}」",
                    vendor.label(),
                    field.label
                )));
            }
        }
        Ok(())
    }

    /// 是否已过期（已知 TTL 时）。未知 TTL 返回 false（由身份校验判定）。
    pub fn expired(&self, now: i64) -> bool {
        self.expires_at.map(|at| at <= now).unwrap_or(false)
    }

    pub fn fingerprint(&self) -> String {
        self.vendor()
            .map(|vendor| catalog::account_fingerprint(vendor, self))
            .unwrap_or_default()
    }
}

/// 一次厂商调用的聚合结果（由适配器边流边累积）。
#[derive(Debug, Clone, Default)]
pub struct WebReply {
    pub text: String,
    pub reasoning: Option<String>,
    pub usage: Option<TokenUsage>,
    /// 适配器按厂商协议归约后的终止类别。
    pub end: StreamEnd,
    /// 厂商原始停止原因（如 `length`/`content_filter`）。
    pub vendor_stop: Option<String>,
    /// 业务错误分类（`end == BusinessError` 时有意义）。
    pub error: Option<WebErrorKind>,
    /// 业务错误或空回复的**厂商原始错误码**（白名单提取；诊断透传——分类不认识的
    /// 码落 Forbidden 等固定类别时，没有它就无法定位真实原因，r2-R-K）。
    pub vendor_code: Option<String>,
}

/// 厂商流的终止类别（§15.6/§16.6）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamEnd {
    /// 厂商明确成功终止。
    #[default]
    Completed,
    /// HTTP 200 流内的业务错误。
    BusinessError,
    /// 无终止帧的连接关闭。
    TransportClosed,
    /// 帧不完整/尾帧截断。
    Truncated,
    /// 本地限额。
    LimitExceeded,
}

impl WebReply {
    pub fn push_text(&mut self, delta: &str) {
        self.text.push_str(delta);
    }

    pub fn push_reasoning(&mut self, delta: &str) {
        self.reasoning
            .get_or_insert_with(String::new)
            .push_str(delta);
    }

    /// 归约成最终结果（§17.5 优先级：业务失败 > length > 传输关闭 > 成功）。
    pub fn into_outcome(self, vendor: WebVendor) -> Result<ChatOutcome> {
        if self.end == StreamEnd::BusinessError {
            let kind = self.error.unwrap_or(WebErrorKind::Forbidden);
            return Err(LlmError::Web {
                kind,
                message: business_message(vendor, kind, self.vendor_code.as_deref()),
            });
        }
        if self.vendor_stop.as_deref() == Some("length") {
            return Err(LlmError::BadResponse(format!(
                "{} 输出达到长度上限，回答不完整，请重试或缩短输入",
                vendor.label()
            )));
        }
        match self.end {
            StreamEnd::Completed => {}
            StreamEnd::TransportClosed => {
                return Err(LlmError::StreamAborted(format!(
                    "{} 连接在未收到终止帧时关闭",
                    vendor.label()
                )))
            }
            StreamEnd::Truncated => {
                return Err(LlmError::StreamAborted(format!(
                    "{} 响应帧不完整",
                    vendor.label()
                )))
            }
            StreamEnd::LimitExceeded => {
                return Err(LlmError::BadResponse(format!(
                    "{} 响应超过本地限额",
                    vendor.label()
                )))
            }
            StreamEnd::BusinessError => unreachable!("上面已处理"),
        }
        if self.text.trim().is_empty() {
            // 归因提示按实际观察收窄（2026-12-08 r2-P2）：已观察到「思考流
            // 交付、正文为空」的回复形态——此时按观察到的流内容提示，不再
            // 一律指向登录态/风控。
            let cause = if self
                .reasoning
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
            {
                "流中只收到思考过程，没有正文，请稍后重试"
            } else if vendor == WebVendor::Yuanbao {
                "已收到结束标记，未解析到正文或思考内容"
            } else {
                "可能是登录失效或被风控拦截"
            };
            return Err(LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                message: with_vendor_code(
                    vendor,
                    format!("{} 没有返回可读文本（{cause}）", vendor.label()),
                    self.vendor_code.as_deref(),
                ),
            });
        }
        Ok(ChatOutcome {
            text: self.text,
            reasoning: self.reasoning,
            tool_calls: Vec::new(),
            stop: Some(FinishReason::Stop),
            usage: self.usage,
        })
    }
}

fn business_message(vendor: WebVendor, kind: WebErrorKind, vendor_code: Option<&str>) -> String {
    let base = match kind {
        WebErrorKind::AuthExpired => format!("{} 登录已失效，请重新登录", vendor.label()),
        WebErrorKind::Captcha => format!("{} 需要完成人机验证后才能继续", vendor.label()),
        WebErrorKind::QuotaExhausted => format!("{} 今日额度已用尽，请稍后再试", vendor.label()),
        WebErrorKind::RateLimited => format!("{} 请求过于频繁，请稍后再试", vendor.label()),
        // Connect 参数、服务端等错误也可能落入默认分类，不能据此断言账号无权。
        WebErrorKind::Forbidden if vendor == WebVendor::Kimi => "Kimi 返回了错误帧".to_string(),
        WebErrorKind::Forbidden => format!("{} 拒绝：当前账号无权使用该模型", vendor.label()),
        WebErrorKind::RenewalBlocked => format!(
            "{} 暂时无法核实登录状态，请稍后重试；若持续失败请重新登录",
            vendor.label()
        ),
        WebErrorKind::MaterialIncomplete => {
            format!("{} 登录材料不完整，请重新登录", vendor.label())
        }
        _ => format!("{} 返回业务错误（{}）", vendor.label(), kind.as_str()),
    };
    with_vendor_code(vendor, base, vendor_code)
}

fn with_vendor_code(vendor: WebVendor, base: String, vendor_code: Option<&str>) -> String {
    // WebReply 可由外部构造，显示出口也按完整码值复核。
    match vendor_code.filter(|code| {
        vendors::util::KNOWN_VENDOR_CODES.contains(code)
            || (vendor == WebVendor::Kimi && vendors::kimi::CONNECT_CODES.contains(code))
    }) {
        Some(code) => format!("{base}（厂商码 {code}）"),
        None => base,
    }
}

/// 网页账号模型 Provider。
pub struct WebProvider {
    model: WebModel,
    credential: WebCredential,
    client: reqwest::Client,
    /// 会话选择的思考档位（目录声明的值；None = 厂商默认）。
    effort: Option<String>,
    /// 会话选择的联网搜索开关。
    search: bool,
    /// 账号指纹（非秘密）。
    fingerprint: String,
    /// Z.ai 人机验证 token（由验证窗口回调后，恢复原发送时注入）。
    captcha_param: Option<String>,
    /// 凭据代际取消信号：每次真正发上游请求前复核（清除/轮换后不得继续）。
    cancel: Option<tokio_util::sync::CancellationToken>,
}

impl WebProvider {
    pub fn new(
        model: WebModel,
        credential: WebCredential,
        effort: Option<String>,
        search: bool,
    ) -> Result<Self> {
        if credential.vendor()?.id() != model.vendor().id() {
            return Err(LlmError::Config(format!(
                "凭据厂商「{}」与模型厂商「{}」不匹配",
                credential.vendor,
                model.vendor().id()
            )));
        }
        // 清言游客占位（§33.6/方案 B）：admit_credential 无凭据时构造空
        // BTreeMap 只作占位——聊天/目录材料由 glm.rs 游客分支免登录铸造，
        // GLM_FIELDS 的 refresh 必填清单不适用。
        if !(model.vendor() == WebVendor::Glm && credential.fields.is_empty()) {
            credential.validate()?;
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(20))
            // 凭据只发往固定 origin：禁止自动跟随重定向（§16.2）。
            .redirect(reqwest::redirect::Policy::none())
            // 不开 cookie_store（2026-12-05 对审定案）：探针实测各厂商链路
            // 零 cookie 全通，jar 无已证收益，却会让所有厂商开始回带响应
            // 下发的 cookie（未验证的指纹漂移）；显式 Cookie 头的凭据请求
            // （MiMo/元宝）也保持原样。若日后证实某厂商需要会话 cookie，
            // 按账号/代际限定生命周期单独实现。
            .build()
            .map_err(|error| crate::error::transport_error(&error))?;
        let fingerprint = credential.fingerprint();
        let normalized = model.normalize_effort(effort.as_deref());
        let search = search && model.web_search;
        Ok(WebProvider {
            model,
            credential,
            client,
            effort: normalized,
            // 能力复核：目录未声明 web_search 时强制关闭（§24.3）。
            search,
            fingerprint,
            captcha_param: None,
            cancel: None,
        })
    }

    pub fn model(&self) -> &WebModel {
        &self.model
    }

    pub fn spec(&self) -> &WebModel {
        &self.model
    }

    pub fn canonical(&self) -> &str {
        &self.model.canonical
    }

    pub fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    pub fn search(&self) -> bool {
        self.search
    }

    pub fn credential(&self) -> &WebCredential {
        &self.credential
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// 当前传输的取消令牌（租约撤销时触发）。
    pub fn cancel_ref(&self) -> Option<&tokio_util::sync::CancellationToken> {
        self.cancel.as_ref()
    }

    pub fn account_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn captcha_param(&self) -> Option<&str> {
        self.captcha_param.as_deref()
    }

    /// 恢复 Z.ai 被验证码拦截的发送：注入窗口回调的 token。
    pub fn with_cancel(mut self, token: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// 每个上游动作前复核：代际撤销后立即中止，不再发后续请求。
    pub fn check_active(&self) -> Result<()> {
        if let Some(token) = self.cancel.as_ref() {
            if token.is_cancelled() {
                return Err(LlmError::Web {
                    kind: WebErrorKind::AuthExpired,
                    message: "登录态已变化，请求已中止".to_string(),
                });
            }
        }
        Ok(())
    }

    pub fn with_captcha(mut self, param: Option<String>) -> Self {
        self.captcha_param = param.filter(|value| !value.trim().is_empty());
        self
    }

    async fn run(
        &self,
        req: ChatRequest,
        on_text: OnText,
        on_reasoning: OnReasoning,
    ) -> Result<ChatOutcome> {
        let _ = (req, on_text, on_reasoning);
        Err(LlmError::Config(
            "网页模型必须走 Provider::chat_web（需要运行时提供显式 history/current/media）"
                .to_string(),
        ))
    }

    /// 运行时已按来源过滤好的 Web 请求视图。
    pub async fn chat_with_view(
        &self,
        input: projection::WebChatInput<'_>,
        on_text: OnText,
        on_reasoning: OnReasoning,
    ) -> Result<ChatOutcome> {
        let prompt = projection::project(input)?;
        self.chat_with_prompt(&prompt, on_text, on_reasoning).await
    }

    /// 直接用**已冻结的最终投影**发请求：不再二次裁剪，保证「确认的 = 发出的」。
    pub async fn chat_with_prompt(
        &self,
        prompt: &projection::WebPrompt,
        on_text: OnText,
        on_reasoning: OnReasoning,
    ) -> Result<ChatOutcome> {
        if prompt.is_empty() {
            return Err(LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                message: "投影后没有可发送的文本或附件".to_string(),
            });
        }
        let reply = vendors::chat(self, prompt, on_text, on_reasoning).await?;
        reply.into_outcome(self.model.vendor())
    }
}

#[async_trait]
impl Provider for WebProvider {
    fn name(&self) -> &str {
        self.model.vendor().id()
    }

    fn max_tokens(&self) -> u32 {
        self.model.max_tokens
    }

    fn supports_multimodal(&self) -> bool {
        self.model.vision
    }

    fn supports_tools(&self) -> bool {
        false
    }

    fn config_snapshot(&self) -> Option<ProviderConfig> {
        Some(ProviderConfig {
            name: self.model.vendor().id().to_string(),
            base_url: self
                .model
                .vendor()
                .api_origin()
                .trim_end_matches('/')
                .to_string(),
            auth: AuthScheme::Bearer,
            api_key: SecretString::from("web-session".to_string()),
            default_model: self.model.canonical.clone(),
            protocol: ProtocolKind::OpenAiCompat,
            dialect: Dialect::openai_compat(),
            flavor: ProviderFlavor::Generic,
            media_wire: MediaWire::OpenAiCompat,
            reasoning: ReasoningConfig {
                thinking: None,
                effort: self.effort.clone(),
            },
            max_tokens: self.model.max_tokens,
            request_timeout_secs: 300,
            max_tool_calls: 1,
        })
    }

    fn current_identity(&self) -> Option<(String, String)> {
        Some((
            self.model.vendor().id().to_string(),
            self.model.canonical.clone(),
        ))
    }

    async fn chat(&self, req: ChatRequest) -> Result<ChatOutcome> {
        self.run(req, Arc::new(|_| {}), Arc::new(|_| {})).await
    }

    async fn chat_stream(&self, req: ChatRequest, on_text: OnText) -> Result<ChatOutcome> {
        self.run(req, on_text, Arc::new(|_| {})).await
    }

    async fn chat_stream_reasoning(
        &self,
        req: ChatRequest,
        on_text: OnText,
        on_reasoning: OnReasoning,
    ) -> Result<ChatOutcome> {
        self.run(req, on_text, on_reasoning).await
    }

    async fn chat_web(
        &self,
        input: projection::WebChatInput<'_>,
        on_text: OnText,
        on_reasoning: OnReasoning,
    ) -> Result<ChatOutcome> {
        self.chat_with_view(input, on_text, on_reasoning).await
    }
}

/// 统一的中止错误：任何上游动作在撤销量之后都返回同一类型（AuthExpired），
/// 由运行时按「本次发送作废」处理，而不是当厂商错误重试。
pub(crate) fn cancelled_transport_error() -> crate::error::LlmError {
    crate::error::LlmError::Web {
        kind: WebErrorKind::AuthExpired,
        message: "登录态已变化，请求已中止".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_ids_round_trip() {
        for vendor in WebVendor::ALL {
            assert_eq!(WebVendor::from_id(vendor.id()), Some(vendor));
        }
        assert_eq!(WebVendor::from_id("unknown"), None);
    }

    #[test]
    fn credential_requires_fields() {
        let mut credential = WebCredential::new(WebVendor::Zai, BTreeMap::new());
        assert!(credential.validate().is_err());
        credential.fields.insert("token".into(), "t".into());
        assert!(credential.validate().is_ok());
    }

    #[test]
    fn credential_vendor_must_match_model() {
        let registry = CatalogRegistry::new();
        let model = registry
            .resolve(&canonical_id(WebVendor::DeepSeek, "default"))
            .unwrap();
        let other = WebVendor::ALL
            .into_iter()
            .find(|vendor| vendor.id() != model.vendor().id())
            .unwrap();
        let mut fields = BTreeMap::new();
        for field in other.credential_fields().iter().filter(|f| f.required) {
            fields.insert(field.key.to_string(), "x".to_string());
        }
        let credential = WebCredential::new(other, fields);
        assert!(WebProvider::new(model, credential, None, false).is_err());
    }

    #[test]
    fn exhausted_reply_is_rejected() {
        let reply = WebReply {
            text: "cut".into(),
            end: StreamEnd::Truncated,
            ..Default::default()
        };
        assert!(reply.into_outcome(WebVendor::Kimi).is_err());
        let reply = WebReply {
            text: "answer".into(),
            end: StreamEnd::Completed,
            vendor_stop: Some("length".into()),
            ..Default::default()
        };
        assert!(reply.into_outcome(WebVendor::Kimi).is_err());
        let reply = WebReply {
            text: "answer".into(),
            end: StreamEnd::Completed,
            ..Default::default()
        };
        assert!(reply.into_outcome(WebVendor::Kimi).is_ok());
    }

    #[test]
    fn display_rechecks_vendor_code_scope_even_for_public_replies() {
        for end in [StreamEnd::BusinessError, StreamEnd::Completed] {
            for (vendor, code, allowed) in [
                (WebVendor::Kimi, "invalid_argument", true),
                (WebVendor::Kimi, "invalid_argument ", false),
                (WebVendor::Yuanbao, "invalid_argument", false),
                (WebVendor::Yuanbao, "4321", false),
                (WebVendor::Glm, "10061", true),
            ] {
                let reply = WebReply {
                    end,
                    vendor_code: Some(code.to_string()),
                    ..Default::default()
                };
                let message = reply.into_outcome(vendor).unwrap_err().to_string();
                assert_eq!(message.contains(code), allowed);
            }
        }
    }

    #[test]
    fn empty_answer_attribution_names_observed_stream_content() {
        // r1-P2：Completed 且正文空白时，错误文案按实际观察归因——只有思考
        // 交付时不再误导用户去重登。
        let reply = WebReply {
            text: String::new(),
            reasoning: Some("思考过程".into()),
            end: StreamEnd::Completed,
            ..Default::default()
        };
        let error = reply.into_outcome(WebVendor::DeepSeek).unwrap_err();
        assert!(matches!(
            error,
            LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                ..
            }
        ));
        assert!(error.to_string().contains("流中只收到思考过程"));

        let reply = WebReply {
            text: String::new(),
            reasoning: None,
            end: StreamEnd::Completed,
            ..Default::default()
        };
        let error = reply.into_outcome(WebVendor::Kimi).unwrap_err();
        assert!(matches!(
            error,
            LlmError::Web {
                kind: WebErrorKind::EmptyAnswer,
                ..
            }
        ));
        assert!(error.to_string().contains("可能是登录失效或被风控拦截"));
    }

    #[test]
    fn search_requires_catalog_capability() {
        let registry = CatalogRegistry::new();
        let model = registry
            .resolve(&canonical_id(WebVendor::DeepSeek, "vision"))
            .unwrap();
        let mut fields = BTreeMap::new();
        for field in WebVendor::DeepSeek
            .credential_fields()
            .iter()
            .filter(|f| f.required)
        {
            fields.insert(field.key.to_string(), "x".to_string());
        }
        let provider = WebProvider::new(
            model,
            WebCredential::new(WebVendor::DeepSeek, fields),
            None,
            true,
        )
        .unwrap();
        assert!(!provider.search(), "视觉模型未声明搜索能力时必须关闭");
    }
}
