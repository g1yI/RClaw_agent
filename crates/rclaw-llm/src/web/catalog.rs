//! 动态模型目录（设计稿 §20.2 / §21.2 / §22.1）。
//!
//! 每个厂商的模型清单有两层来源：
//! 1. **内置 fallback**：由协议研究得出的已知模型，离线可用，UI 标注「模型列表未刷新」；
//! 2. **live 目录**：登录后调用厂商目录端点拉取，按账号指纹隔离保存，完整拉取才替换。
//!
//! 会话模型 id（canonical）统一为 `<vendor>/<percent_encode(vendor_model_id)>`：
//! URL-safe、可逆、跨选择器/会话 KV/群成员/多模型对比共用同一解析。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    minimax_credential_origin, zai_login_origin, WebVendor, MINIMAX_CHINA_ORIGIN, ZAI_GLOBAL_ORIGIN,
};

/// canonical id 里保持不变的安全字符（其余全部百分号编码）。
const CANONICAL_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// 生成会话模型 id：`<vendor>/<encoded vendor_model>`。
pub fn canonical_id(vendor: WebVendor, vendor_model: &str) -> String {
    format!(
        "{}/{}",
        vendor.id(),
        percent_encoding::utf8_percent_encode(vendor_model, CANONICAL_SET)
    )
}

/// 解析会话模型 id。返回厂商侧原始模型 id。
pub fn parse_canonical(canonical: &str) -> Option<(WebVendor, String)> {
    let (vendor_id, encoded) = canonical.trim().split_once('/')?;
    let vendor = WebVendor::from_id(vendor_id)?;
    let decoded = percent_encoding::percent_decode_str(encoded)
        .decode_utf8()
        .ok()?
        .into_owned();
    if decoded.is_empty() {
        return None;
    }
    Some((vendor, decoded))
}

/// 目录里一个模型的能力与预算声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebModel {
    /// 厂商侧模型 id（DeepSeek 是 `default|expert|vision`）。
    pub vendor_model: String,
    /// 会话模型 id（`<vendor>/<encoded>`），由 [`canonical_id`] 生成。
    pub canonical: String,
    /// 选择器里的显示名。
    pub label: String,
    pub vision: bool,
    pub files: bool,
    /// 有序思考档位；空 = 不可调（厂商默认）。
    #[serde(default)]
    pub thinking_levels: Vec<String>,
    #[serde(default)]
    pub default_thinking: Option<String>,
    /// 是否支持联网搜索开关。
    #[serde(default)]
    pub web_search: bool,
    pub context_length: usize,
    pub max_tokens: u32,
}

impl WebModel {
    pub fn vendor(&self) -> WebVendor {
        parse_canonical(&self.canonical)
            .map(|(vendor, _)| vendor)
            .unwrap_or(WebVendor::DeepSeek)
    }

    /// 当前厂商是否声明该档位。
    pub fn accepts_effort(&self, effort: &str) -> bool {
        self.thinking_levels.iter().any(|level| level == effort)
    }

    /// 解析会话选择的档位：未声明 → 回落到目录默认（可能为 None）。
    pub fn normalize_effort(&self, effort: Option<&str>) -> Option<String> {
        match effort.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) if self.accepts_effort(value) => Some(value.to_string()),
            _ => self.default_thinking.clone(),
        }
    }
}

/// 目录快照来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CatalogSource {
    /// 厂商端点完整拉取。
    Live,
    /// 内置 fallback（离线展示，不是迁移）。
    #[default]
    Fallback,
}

/// 单个厂商的目录快照（按账号指纹隔离）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebCatalogSnapshot {
    pub vendor: String,
    /// 账号/凭据指纹（非秘密）。
    pub account_fingerprint: String,
    pub models: Vec<WebModel>,
    pub fetched_at: i64,
    /// 是否完整拉取（分页取完/数组完整）；不完整不得替换旧快照。
    pub complete: bool,
    pub source: CatalogSource,
}

impl WebCatalogSnapshot {
    pub fn vendor(&self) -> Option<WebVendor> {
        WebVendor::from_id(&self.vendor)
    }

    pub fn is_stale(&self, now: i64, max_age_secs: i64) -> bool {
        now.saturating_sub(self.fetched_at) > max_age_secs
    }
}

/// 内置 fallback 目录（离线可用；登录后由 live 目录覆盖）。
///
/// 明确不可用的能力不列出（如清言视觉被 WAF 阻断）。
pub fn builtin_catalog(vendor: WebVendor) -> Vec<WebModel> {
    let mut models = Vec::new();
    let mut push = |entry: BuiltinEntry| {
        models.push(entry.into_model(vendor));
    };
    match vendor {
        WebVendor::DeepSeek => {
            push(BuiltinEntry {
                vendor_model: "default",
                label: "DeepSeek · 标准",
                vision: false,
                files: false,
                thinking_levels: &["off", "high"],
                default_thinking: Some("high"),
                web_search: true,
                context_length: 65_536,
                max_tokens: 8_192,
            });
            push(BuiltinEntry {
                vendor_model: "expert",
                label: "DeepSeek · 深度思考",
                vision: false,
                files: false,
                thinking_levels: &[],
                default_thinking: None,
                web_search: true,
                context_length: 65_536,
                max_tokens: 8_192,
            });
            push(BuiltinEntry {
                vendor_model: "vision",
                label: "DeepSeek · 视觉",
                vision: true,
                files: false,
                thinking_levels: &[],
                default_thinking: None,
                web_search: false,
                context_length: 65_536,
                max_tokens: 8_192,
            });
        }
        WebVendor::Glm => {
            // 内置档位与 glm_level 的三档规范一致（r2-P2）：low 与 high 在
            // 请求侧同发 thinking，发布两档冗余且无法往返。
            for (id, label, levels) in [
                ("glm-5.4", "清言 · GLM-5.4", &["off", "high", "max"][..]),
                ("glm-5.3", "清言 · GLM-5.3", &["off", "high", "max"][..]),
                (
                    "glm-5.3-flash",
                    "清言 · GLM-5.3-Flash",
                    &["off", "high", "max"][..],
                ),
            ] {
                push(BuiltinEntry {
                    vendor_model: id,
                    label,
                    vision: false,
                    files: false,
                    thinking_levels: levels,
                    default_thinking: None,
                    web_search: true,
                    context_length: 131_072,
                    max_tokens: 8_192,
                });
            }
        }
        WebVendor::Zai => {
            for (id, label, vision) in [
                ("glm-5.4", "Z.ai · GLM-5.4", true),
                ("x-preview-l", "Z.ai · GLM-5.3-Flash", true),
                ("glm-5.3", "Z.ai · GLM-5.3", false),
                ("glm-5.2", "Z.ai · GLM-5.2", false),
            ] {
                push(BuiltinEntry {
                    vendor_model: id,
                    label,
                    vision,
                    files: true,
                    thinking_levels: &["off", "low", "high", "max"],
                    default_thinking: None,
                    web_search: true,
                    context_length: 131_072,
                    max_tokens: 8_192,
                });
            }
        }
        WebVendor::Kimi => {
            push(BuiltinEntry {
                vendor_model: "k2d6-chat",
                label: "Kimi · Instant",
                vision: true,
                files: true,
                // 思考档位一律不发布（2026-12-06 用户指令，与 MiMo 同款）：
                // 模型服务端默认开思考，档位是假承诺，空档位隐藏思考控件。
                thinking_levels: &[],
                default_thinking: None,
                web_search: true,
                context_length: 131_072,
                max_tokens: 8_192,
            });
            push(BuiltinEntry {
                vendor_model: "k3-agent",
                label: "Kimi · K3 Agent",
                vision: false,
                files: true,
                thinking_levels: &[],
                default_thinking: None,
                web_search: true,
                context_length: 131_072,
                max_tokens: 8_192,
            });
            push(BuiltinEntry {
                vendor_model: "k28-agent-preview",
                label: "Kimi · K2.8 Agent（预览）",
                vision: false,
                files: true,
                thinking_levels: &[],
                default_thinking: None,
                web_search: true,
                context_length: 131_072,
                max_tokens: 8_192,
            });
        }
        WebVendor::Yuanbao => {
            for (id, label) in [
                ("deep_seek_v3", "元宝 · DeepSeek"),
                ("deep_seek", "元宝 · DeepSeek 深度思考"),
                ("hunyuan_gpt_175B_0404", "元宝 · 混元"),
                ("hunyuan_t1", "元宝 · 混元 T1"),
            ] {
                push(BuiltinEntry {
                    vendor_model: id,
                    label,
                    vision: false,
                    files: false,
                    thinking_levels: &[],
                    default_thinking: None,
                    web_search: true,
                    context_length: 32_768,
                    max_tokens: 4_096,
                });
            }
        }
        WebVendor::Mimo => {
            // 思考档位一律不发布（2026-12-05 三变体实测：enableThinking:false
            // 被服务端忽略，模型强制开思考，官网 UI 也无关闭开关）——发布
            // 「关闭/低/高」是假承诺，空档位 = 选择器隐藏思考控件。
            // Studio 已将 v2 Omni 和 v2.5 系列重定向到以下两个模型。
            for (id, label) in [
                ("mimo-v2.6-pro", "MiMo · v2.6 Pro"),
                ("mimo-v2.6-flash", "MiMo · v2.6 Flash"),
            ] {
                push(BuiltinEntry {
                    vendor_model: id,
                    label,
                    vision: true,
                    files: true,
                    thinking_levels: &[],
                    default_thinking: None,
                    web_search: false,
                    context_length: 131_072,
                    max_tokens: 8_192,
                });
            }
        }
        WebVendor::Minimax => {
            push(BuiltinEntry {
                vendor_model: "MiniMax-M3.1-Flash",
                label: "MiniMax · M3.1 Flash",
                // 附件通道首版未开放（chat 侧一律拒绝）：能力不虚报。
                vision: false,
                files: false,
                // 2026-12-05 目录实测：M3.1-Flash thinking_config.mode=forced_on，
                // 服务端不接受关闭 → 不发布 "off"。
                thinking_levels: &["low", "medium", "high", "max"],
                default_thinking: None,
                web_search: false,
                // 官网聊天请求体实发 context_limit: 512000（2026-12-05 抓包）。
                context_length: 512_000,
                max_tokens: 8_192,
            });
        }
    }
    models
}

// 厂商级**统一上下文窗口**（vendor_context_window）曾用于快照载入时按厂商
// 重盖 `context_length`（r7-P1）。2026-12-05 删除：唯一适用的 MiniMax 改为
// 逐模型解析 `context_limit`（M4=400000 / M3.1-Flash=512000，实测），统一
// 重盖会把 M4 盖错；该厂商 live 目录此前从未成功发布（解析形状失配），
// 不存在需要兼容重盖的旧快照。

struct BuiltinEntry {
    vendor_model: &'static str,
    label: &'static str,
    vision: bool,
    files: bool,
    thinking_levels: &'static [&'static str],
    default_thinking: Option<&'static str>,
    web_search: bool,
    context_length: usize,
    max_tokens: u32,
}

impl BuiltinEntry {
    fn into_model(self, vendor: WebVendor) -> WebModel {
        WebModel {
            canonical: canonical_id(vendor, self.vendor_model),
            vendor_model: self.vendor_model.to_string(),
            label: self.label.to_string(),
            vision: self.vision,
            files: self.files,
            thinking_levels: self
                .thinking_levels
                .iter()
                .map(|value| value.to_string())
                .collect(),
            default_thinking: self.default_thinking.map(str::to_string),
            web_search: self.web_search,
            context_length: self.context_length,
            max_tokens: self.max_tokens,
        }
    }
}

/// 目录注册表：live 快照优先，缺失时回落到内置 fallback。
#[derive(Default)]
pub struct CatalogRegistry {
    snapshots: BTreeMap<String, WebCatalogSnapshot>,
}

impl CatalogRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 从已持久化的快照（JSON）恢复；坏数据忽略（新软件无旧数据兼容需求）。
    pub fn from_snapshots(snapshots: impl IntoIterator<Item = WebCatalogSnapshot>) -> Self {
        let mut registry = Self::default();
        for snapshot in snapshots {
            registry.insert(snapshot);
        }
        registry
    }

    pub fn insert(&mut self, snapshot: WebCatalogSnapshot) {
        if let Some(vendor) = snapshot.vendor() {
            self.snapshots.insert(vendor.id().to_string(), snapshot);
        }
    }

    pub fn snapshot(&self, vendor: WebVendor) -> Option<&WebCatalogSnapshot> {
        self.snapshots.get(vendor.id())
    }

    /// 当前展示的模型清单：live（同账号指纹）优先，否则 fallback。
    pub fn models(&self, vendor: WebVendor, account_fingerprint: Option<&str>) -> Vec<WebModel> {
        match self.snapshots.get(vendor.id()) {
            Some(snapshot)
                if !snapshot.models.is_empty()
                    && !snapshot.account_fingerprint.is_empty()
                    && account_fingerprint
                        .map(|fingerprint| fingerprint == snapshot.account_fingerprint)
                        .unwrap_or(false) =>
            {
                snapshot.models.clone()
            }
            _ => builtin_catalog(vendor),
        }
    }

    /// 目录是否来自 live 快照（UI 用于「目录未刷新」标注）。
    pub fn is_live(&self, vendor: WebVendor, account_fingerprint: Option<&str>) -> bool {
        self.snapshots
            .get(vendor.id())
            .map(|snapshot| {
                !snapshot.models.is_empty()
                    && !snapshot.account_fingerprint.is_empty()
                    // 只有真实拉取到的完整目录才算 live：失败后标 stale 的快照
                    // 不能继续对外宣称 live（B11）。
                    && snapshot.source == CatalogSource::Live
                    && account_fingerprint
                        .map(|fingerprint| fingerprint == snapshot.account_fingerprint)
                        .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// 按 canonical id 解析（live → fallback）。
    pub fn resolve(&self, canonical: &str) -> Option<WebModel> {
        let (vendor, vendor_model) = parse_canonical(canonical)?;
        self.models(vendor, None)
            .into_iter()
            .find(|model| model.vendor_model == vendor_model)
    }
}

/// 稳定账号身份：优先显式用户 ID，其次 JWT 里的账号声明。
/// 可轮换的令牌/会话 ID 不参与，避免续期后同一账号被当成不同账号。
fn stable_account_id(vendor: WebVendor, credential: &super::WebCredential) -> Option<String> {
    let trimmed = |value: &str| {
        let value = value.trim();
        (!value.is_empty() && value != "0").then(|| value.to_string())
    };
    for key in ["real_user_id", "user_id"] {
        if let Some(value) = credential.get(key).and_then(&trimmed) {
            return Some(format!("{key}:{value}"));
        }
    }
    for key in ["token", "access_token"] {
        let Some(token) = credential.get(key) else {
            continue;
        };
        // Z.ai 的 JWT 用 id 表示账号 UUID，聊天适配器也用它作为 user_id。
        if vendor == WebVendor::Zai {
            if let Some(value) =
                super::vendors::util::jwt_claim(token, "id").and_then(|value| trimmed(&value))
            {
                return Some(format!("jwt:id:{value}"));
            }
        }
        for claim in ["sub", "user_id", "userId", "uid", "buid"] {
            if let Some(value) =
                super::vendors::util::jwt_claim(token, claim).and_then(|value| trimmed(&value))
            {
                return Some(format!("jwt:{claim}:{value}"));
            }
        }
    }
    None
}

/// 账号指纹（非秘密）：vendor + 稳定账号身份；无法确定身份时返回空串
/// （调用方只展示内置目录，不做跨账号匹配）。
pub fn account_fingerprint(vendor: WebVendor, credential: &super::WebCredential) -> String {
    let Some(identity) = stable_account_id(vendor, credential) else {
        return String::new();
    };
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(vendor.id().as_bytes());
    hasher.update(b"|");
    if vendor == WebVendor::Zai {
        let origin = credential
            .fields
            .get("login_origin")
            .map(String::as_str)
            .unwrap_or(ZAI_GLOBAL_ORIGIN);
        let Some(origin) = zai_login_origin(origin) else {
            return String::new();
        };
        hasher.update(origin.as_bytes());
        hasher.update(b"|");
    } else if vendor == WebVendor::Minimax {
        let Some(origin) = minimax_credential_origin(credential) else {
            return String::new();
        };
        // 国际站沿用已有目录指纹，国内站按独立账号命名空间隔离。
        if origin == MINIMAX_CHINA_ORIGIN {
            hasher.update(origin.as_bytes());
            hasher.update(b"|");
        }
    }
    hasher.update(identity.as_bytes());
    let digest = hasher.finalize();
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 目录刷新时限：24h（§20.2）。
pub const CATALOG_MAX_AGE_SECS: i64 = 24 * 60 * 60;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_round_trip() {
        let canonical = canonical_id(WebVendor::Minimax, "MiniMax-M3.1-Flash");
        assert_eq!(canonical, "minimax-web/MiniMax-M3.1-Flash");
        assert_eq!(
            parse_canonical(&canonical),
            Some((WebVendor::Minimax, "MiniMax-M3.1-Flash".to_string()))
        );
        let odd = canonical_id(WebVendor::Glm, "glm 5.4/预览");
        assert!(odd.contains("%20"));
        assert_eq!(
            parse_canonical(&odd),
            Some((WebVendor::Glm, "glm 5.4/预览".to_string()))
        );
        assert!(parse_canonical("nope/x").is_none());
        assert!(parse_canonical("glm-web/").is_none());
    }

    #[test]
    fn every_vendor_has_fallback_models() {
        for vendor in WebVendor::ALL {
            let models = builtin_catalog(vendor);
            assert!(!models.is_empty(), "{} fallback 为空", vendor.id());
            for model in models {
                assert_eq!(model.canonical, canonical_id(vendor, &model.vendor_model));
                assert!(model.context_length > model.max_tokens as usize);
            }
        }
    }

    #[test]
    fn fallback_resolves_canonical() {
        let registry = CatalogRegistry::new();
        let canonical = canonical_id(WebVendor::DeepSeek, "vision");
        let model = registry.resolve(&canonical).unwrap();
        assert!(model.vision);
        assert_eq!(model.label, "DeepSeek · 视觉");
    }

    #[test]
    fn snapshot_is_scoped_by_account() {
        let mut registry = CatalogRegistry::new();
        let vendor = WebVendor::Kimi;
        registry.insert(WebCatalogSnapshot {
            vendor: vendor.id().to_string(),
            account_fingerprint: "acc-a".into(),
            models: vec![WebModel {
                canonical: canonical_id(vendor, "custom"),
                vendor_model: "custom".into(),
                label: "自定义".into(),
                vision: false,
                files: false,
                thinking_levels: Vec::new(),
                default_thinking: None,
                web_search: false,
                context_length: 8_192,
                max_tokens: 1_024,
            }],
            fetched_at: 1,
            complete: true,
            source: CatalogSource::Live,
        });
        // 同账号：用 live；换账号：回落到 fallback，不跨账号串目录。
        assert_eq!(
            registry.models(vendor, Some("acc-a"))[0].vendor_model,
            "custom"
        );
        assert!(registry.models(vendor, Some("acc-b"))[0].vendor_model != "custom");
        assert!(registry.is_live(vendor, Some("acc-a")));
        assert!(!registry.is_live(vendor, Some("acc-b")));
    }

    #[test]
    fn zai_catalog_fingerprint_uses_account_id_and_login_site() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

        let vendor = WebVendor::Zai;
        let payload = URL_SAFE_NO_PAD.encode(br#"{"id":"account-a","region":"cn"}"#);
        let mut credential = super::super::WebCredential::new(
            vendor,
            BTreeMap::from([("token".into(), format!("header.{payload}.sig1"))]),
        );
        let global = account_fingerprint(vendor, &credential);
        assert!(!global.is_empty());
        assert!(account_fingerprint(WebVendor::Glm, &credential).is_empty());
        credential
            .fields
            .insert("login_origin".into(), ZAI_GLOBAL_ORIGIN.into());
        assert_eq!(account_fingerprint(vendor, &credential), global);

        credential
            .fields
            .insert("login_origin".into(), super::super::ZAI_CHINA_ORIGIN.into());
        let china = account_fingerprint(vendor, &credential);
        assert!(!china.is_empty());
        assert_ne!(global, china);
        let rotated = URL_SAFE_NO_PAD.encode(br#"{"id":"account-a","region":"cn","exp":2000}"#);
        credential
            .fields
            .insert("token".into(), format!("header.{rotated}.sig2"));
        assert_eq!(account_fingerprint(vendor, &credential), china);

        let other = URL_SAFE_NO_PAD.encode(br#"{"id":"account-b","region":"cn","exp":2000}"#);
        credential
            .fields
            .insert("token".into(), format!("header.{other}.sig3"));
        let other_account = account_fingerprint(vendor, &credential);
        assert!(!other_account.is_empty());
        assert_ne!(other_account, china);
        credential
            .fields
            .insert("login_origin".into(), "https://zchat.z.ai.invalid".into());
        assert!(account_fingerprint(vendor, &credential).is_empty());
    }

    #[test]
    fn effort_normalization_falls_back_to_default() {
        let registry = CatalogRegistry::new();
        let model = registry
            .resolve(&canonical_id(WebVendor::DeepSeek, "default"))
            .unwrap();
        assert_eq!(model.normalize_effort(Some("off")).as_deref(), Some("off"));
        assert_eq!(
            model.normalize_effort(Some("max")).as_deref(),
            Some("high"),
            "未声明的档位回落到目录默认"
        );
        assert_eq!(model.normalize_effort(None).as_deref(), Some("high"));
    }

    #[test]
    fn minimax_catalog_separates_china_from_the_legacy_global_account() {
        let vendor = WebVendor::Minimax;
        let mut credential = super::super::WebCredential::new(
            vendor,
            BTreeMap::from([("real_user_id".into(), "test-id".into())]),
        );
        let legacy = account_fingerprint(vendor, &credential);
        assert!(!legacy.is_empty());
        credential.fields.insert(
            "login_origin".into(),
            super::super::MINIMAX_GLOBAL_ORIGIN.into(),
        );
        assert_eq!(account_fingerprint(vendor, &credential), legacy);

        credential
            .fields
            .insert("login_origin".into(), MINIMAX_CHINA_ORIGIN.into());
        let china = account_fingerprint(vendor, &credential);
        assert!(!china.is_empty());
        assert_ne!(china, legacy);

        credential
            .fields
            .insert("login_origin".into(), "https://account.minimax.cn".into());
        assert!(account_fingerprint(vendor, &credential).is_empty());
    }
}
