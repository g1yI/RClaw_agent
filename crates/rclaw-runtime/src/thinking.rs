//! 会话页「模型 + 思考强度 + 联网搜索」选择器的能力判定与状态。
//!
//! 付费模型按 **live provider 的能力族 + 精确模型名** 判定；免费网页模型的档位
//! 直接来自动态目录（§22.1）。`ModelOption` 是两条路径的统一展示形态：
//! - `tier` 区分付费/免费（UI 分组）；
//! - `login_state` 给出登录侧门（needs_login 拦发送，§15.7）；
//! - `supports_search` 控制联网搜索开关（§24.3）。

use serde::Serialize;

use rclaw_llm::{
    is_hunyuan_effort_model, is_kimi_k2_model, is_kimi_k3_model, is_qwen_effort_model,
    qwen_supports_enable_thinking, ProviderConfig, ProviderFlavor, SwappableProvider,
};
// 历史档位归一（hy4* low → high）定义在 rclaw-llm，配置装配 / session / wire 共用。
pub use rclaw_llm::normalize_effort_for_model;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThinkingOption {
    pub value: String,
    pub label: String,
}

/// 已知档位的展示名（目录里出现未知值时不翻译，直接显示原值）。
/// 各档位必须可区分（2026-12-05 真机缺陷：MiniMax 目录同时发布 low 与
/// medium，都映射「低」让思考强度出现两个「低」；同理 xhigh/max 拆开——
/// MiniMax effort_options 两者都有，xhigh < max）。
pub fn thinking_option(value: &str) -> ThinkingOption {
    let label = match value {
        "disabled" | "off" | "none" => "关闭",
        "enabled" => "开启",
        "low" => "低",
        "medium" => "中",
        "high" => "高",
        "xhigh" => "极高",
        "max" => "最高",
        other => other,
    };
    ThinkingOption {
        value: value.to_string(),
        label: label.to_string(),
    }
}

/// 当前模型的思考强度状态（供 Tauri 命令 / UI 渲染）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThinkingState {
    pub supported: bool,
    pub provider: String,
    pub model: String,
    /// 当前档位；None = 未显式配置（服务端默认）。
    pub current: Option<String>,
    pub options: Vec<ThinkingOption>,
}

/// 联网搜索开关状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct SearchState {
    pub supported: bool,
    pub current: bool,
}

/// 模型选择器里的一个模型（含该模型可用的思考档位与搜索能力）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelOption {
    pub model: String,
    pub label: String,
    pub provider: String,
    /// `paid` | `free`
    pub tier: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    pub media: bool,
    #[serde(default)]
    pub supports_audio: bool,
    pub efforts: Vec<ThinkingOption>,
    pub supports_search: bool,
    /// 模型列表是否为内置 fallback/已过期（免费模型；UI 标注「模型列表未刷新」）。
    #[serde(default)]
    pub catalog_stale: bool,
    /// 目录默认档（免费模型）：None = 未选档即服务端默认——UI 据此决定是否
    /// 提供「默认（跟随厂商）」清除项（有具体默认档的模型点默认＝选该档，
    /// 无需单独入口；r2 评审 P2-1）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking: Option<String>,
    /// 免费模型：厂商是否有 refresh 接口（到期先续期，失败才重登）。
    #[serde(default)]
    pub refreshable: bool,
    /// 免费模型：本地是否有凭据（决定「发送前是否必须打开登录窗」）。
    #[serde(default)]
    pub credential_present: bool,
    /// 免费模型（清言）：本地凭据是否为**可用的 app 手机号账号**（方案 B）。
    /// UI 据此标注「更换账号 / 退出账号」；旧 web 凭据与已失效且无 refresh
    /// 的手机凭据在聊天侧按游客处理，不算已登录账号。
    #[serde(default)]
    pub app_account: bool,
    /// `ready` | `needs_login` | `unavailable`
    pub login_state: String,
    pub badge: String,
    pub color: String,
}

/// 模型选择器状态：当前 provider/model 与候选模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelState {
    pub supported: bool,
    pub provider: String,
    pub model: String,
    pub models: Vec<ModelOption>,
    /// 当前选择不可发送的结构化原因：disabled/model_removed/needs_login/invalid_selection。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

/// 一次下发「模型 + 思考强度 + 搜索」的完整状态（切换后前端一次更新）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LlmState {
    /// 单调递增版本：GET / SET 回执 / 广播都按它排序，前端只应用更新的版本。
    pub revision: u64,
    pub model: ModelState,
    pub thinking: ThinkingState,
    #[serde(default)]
    pub search: SearchState,
}

impl ThinkingState {
    /// agent 未启动 / 当前模型不支持时的空状态。
    pub fn unsupported(provider: String, model: String) -> Self {
        Self {
            supported: false,
            provider,
            model,
            current: None,
            options: Vec::new(),
        }
    }
}

fn is_deepseek_family(model: &str) -> bool {
    matches!(
        model,
        "deepseek-flash" | "deepseek-v4-flash" | "deepseek-v4-flash-vision-exp" | "deepseek-v4-pro"
    )
}

fn is_supported_glm(model: &str) -> bool {
    matches!(model, "glm-5.3-flash" | "glm-5.4")
}

// 档位直传 / 开关型的模型判定（qwen4·3.8、Kimi K3、混元 hy4）复用 rclaw_llm
// 导出的同名判定——选项、两层校验与 wire 参数共用一份事实源（dsh r1：本地重复
// 定义已经造成混元校验与选项漂移）。

/// 按 live 配置给出可选档位。
pub fn options_for(config: &ProviderConfig) -> Vec<ThinkingOption> {
    let model = config.default_model.trim().to_ascii_lowercase();
    let values: &[&str] = match config.flavor {
        ProviderFlavor::DeepSeek if is_deepseek_family(&model) => {
            &["disabled", "low", "high", "max"]
        }
        ProviderFlavor::Zhipu if is_supported_glm(&model) => &["low", "high", "max"],
        // 千问：qwen4 / qwen3.8 走 reasoning_effort 档位，且支持显式关闭思考
        //（enable_thinking:false）；qwen3 系列只有 enable_thinking 开关；旧千问
        // 模型（qwen-vl / qwen-plus 等）不认该参数，不提供思考选项。
        ProviderFlavor::Qwen if is_qwen_effort_model(&model) => {
            &["disabled", "low", "medium", "xhigh"]
        }
        ProviderFlavor::Qwen if qwen_supports_enable_thinking(&model) => &["disabled", "enabled"],
        ProviderFlavor::Qwen => &[],
        // Kimi：K3 思考常开 + 按型号提供档位；K2.x 只有开关；旧 Moonshot 模型
        //（moonshot-v1-* / kimi-for-coding 等）不认 thinking 开关。
        ProviderFlavor::Moonshot if is_kimi_k3_model(&model) => rclaw_llm::kimi_k3_efforts(&model),
        ProviderFlavor::Moonshot if is_kimi_k2_model(&model) => &["disabled", "enabled"],
        ProviderFlavor::Moonshot => &[],
        // 腾讯混元：hy4 系列（含 hy4-flash）官方只支持 high / no_think（「关闭」
        // 由 disabled 表达，wire 写 no_think）；hy3 只有开关。
        ProviderFlavor::Hunyuan if is_hunyuan_effort_model(&model) => &["disabled", "high"],
        ProviderFlavor::Hunyuan => &["disabled", "enabled"],
        _ => &[],
    };
    values.iter().map(|value| thinking_option(value)).collect()
}

/// 按"将要切换到的模型"给出可选档位（模型选择器里展示每个候选模型的档位）。
pub fn options_for_model(model: &str) -> Vec<ThinkingOption> {
    let model = model.trim().to_ascii_lowercase();
    let values: &[&str] = if is_deepseek_family(&model) {
        &["disabled", "low", "high", "max"]
    } else if is_supported_glm(&model) {
        &["low", "high", "max"]
    } else if is_qwen_effort_model(&model) {
        &["disabled", "low", "medium", "xhigh"]
    } else if qwen_supports_enable_thinking(&model) {
        &["disabled", "enabled"]
    } else if model.starts_with("qwen") {
        // 旧千问模型（qwen-vl / qwen-plus 等）没有 enable_thinking 开关。
        &[]
    } else if is_kimi_k3_model(&model) {
        rclaw_llm::kimi_k3_efforts(&model)
    } else if is_kimi_k2_model(&model) {
        &["disabled", "enabled"]
    } else if model.starts_with("hy4") {
        &["disabled", "high"]
    } else if model.starts_with("hy") || model.starts_with("hunyuan") {
        &["disabled", "enabled"]
    } else {
        &[]
    };
    values.iter().map(|value| thinking_option(value)).collect()
}

/// 当前档位：关闭（或 effort=none）必须映射到当前模型实际可选的档位；
/// 否则 UI 会显示「默认」而丢失真实状态。
pub fn current_for(config: &ProviderConfig) -> Option<String> {
    let model = config.default_model.trim().to_ascii_lowercase();
    let options = options_for(config);
    let has = |value: &str| options.iter().any(|option| option.value == value);
    if config.reasoning.thinking == Some(false)
        || config.reasoning.effort.as_deref() == Some("none")
    {
        if has("disabled") {
            Some("disabled".to_string())
        } else if has("low") && is_supported_glm(&model) {
            // glm-5.4 的 disabled 实际落到 low；UI 不暴露「关闭」但必须显示有效
            // 档位。这是 GLM 家族专属行为——千问/混元等支持关闭的模型显示
            // 「关闭」，不能沿用低档回退（2026-12-16 codex r1）。
            Some("low".to_string())
        } else {
            None
        }
    } else {
        let effort = config
            .reasoning
            .effort
            .clone()
            .filter(|effort| !effort.is_empty());
        match effort {
            Some(effort) => Some(normalize_effort_for_model(&model, &effort)),
            // 开关型模型【显式开启】（thinking=Some(true)、无档位）显示「开启」；
            // 未配置（thinking=None）保持「默认」——选择器忽略点击当前选中项，
            // 显示「开启」会让用户无法从服务端默认态显式切到开启。
            None if has("enabled") && config.reasoning.thinking == Some(true) => {
                Some("enabled".to_string())
            }
            None => None,
        }
    }
}

/// 从 provider 快照生成模型的落库元数据（主会话最终回复 / 子代理 transcript 共用）：
/// 档位与选择器同口径（[`current_for`]），快照缺失返回 None，侧表不写。
pub fn model_meta_for(
    provider: &dyn rclaw_llm::Provider,
    web_search: bool,
) -> Option<rclaw_store::ModelMetaRecord> {
    let config = provider.config_snapshot()?;
    Some(rclaw_store::ModelMetaRecord {
        usage: None,
        provider: config.name.clone(),
        model: config.default_model.clone(),
        effort: current_for(&config),
        web_search,
    })
}

/// 从一份 live 配置生成思考强度状态（模型/选项/当前档位必须来自同一快照）。
pub fn state_from_config(config: &ProviderConfig) -> ThinkingState {
    let options = options_for(config);
    ThinkingState {
        supported: !options.is_empty(),
        provider: config.name.clone(),
        model: config.default_model.clone(),
        current: current_for(config),
        options,
    }
}

/// 从 live provider 读取状态；读取失败时返回 unsupported（UI 隐藏，不报错）。
pub fn state_from(provider: &SwappableProvider) -> ThinkingState {
    match provider.current_config() {
        Ok(config) => state_from_config(&config),
        Err(_) => ThinkingState::unsupported(String::new(), String::new()),
    }
}

/// 切换档位后的 reasoning 配置。
///
/// - `disabled`/`off`：关闭思考，同时清空 effort（避免服务端仍按旧档位思考）；
/// - `enabled`：开关型模型（千问 3.5/3.7、Kimi K2.x、混元 hy3）的「开启」——
///   只翻 thinking 开关、不带档位（这些模型没有档位概念）；
/// - 其它：开启思考 + 对应 effort。
pub fn reasoning_for(value: &str) -> Option<rclaw_llm::ReasoningConfig> {
    match value {
        "disabled" | "off" | "none" => Some(rclaw_llm::ReasoningConfig {
            thinking: Some(false),
            effort: None,
        }),
        "enabled" => Some(rclaw_llm::ReasoningConfig {
            thinking: Some(true),
            effort: None,
        }),
        "low" | "medium" | "high" | "max" | "xhigh" => Some(rclaw_llm::ReasoningConfig {
            thinking: Some(true),
            effort: Some(value.to_string()),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn known_level_labels_are_distinct() {
        // 2026-12-05 真机缺陷：low/medium 同映射「低」，MiniMax 目录
        // (off/low/medium/high/max) 渲染出两个「低」。回归：常见档位集合的
        // 展示名两两可区分（含 xhigh/max 同现的 MiniMax effort_options）。
        for values in [
            &["off", "low", "medium", "high", "max"][..],
            &["disabled", "low", "high", "max"][..],
            &["low", "medium", "high", "xhigh", "max"][..],
        ] {
            let mut labels = BTreeSet::new();
            for value in values {
                assert!(labels.insert(thinking_option(value).label), "{value}");
            }
        }
        assert_eq!(thinking_option("medium").label, "中");
        assert_eq!(thinking_option("xhigh").label, "极高");
        // 未知值不翻译，直接显示原值。
        assert_eq!(thinking_option("mystery").label, "mystery");
    }

    #[test]
    fn qwen_thinking_options_follow_enable_thinking_support() {
        // 旧千问模型（qwen-vl / qwen-plus 等）不认 enable_thinking：既不提供开关
        // 选项，也不能在 UI 上被切出该参数（dsh r3 P2）。
        let mut cfg = ProviderConfig::deepseek(secrecy::SecretString::from(String::from("sk")));
        cfg.flavor = ProviderFlavor::Qwen;
        let values = |cfg: &ProviderConfig| {
            options_for(cfg)
                .into_iter()
                .map(|o| o.value)
                .collect::<Vec<_>>()
                .join(",")
        };
        cfg.default_model = "qwen4-max".into();
        assert_eq!(values(&cfg), "disabled,low,medium,xhigh");
        cfg.default_model = "qwen3.5-plus".into();
        assert_eq!(values(&cfg), "disabled,enabled");
        cfg.default_model = "qwen3-vl-plus".into();
        assert_eq!(values(&cfg), "disabled,enabled");
        cfg.default_model = "qwen-vl-max".into();
        assert_eq!(values(&cfg), "");
        cfg.default_model = "qwen-plus".into();
        assert_eq!(values(&cfg), "");

        let model_values = |model: &str| {
            options_for_model(model)
                .into_iter()
                .map(|o| o.value)
                .collect::<Vec<_>>()
                .join(",")
        };
        assert_eq!(model_values("qwen3.8-flash"), "disabled,low,medium,xhigh");
        assert_eq!(model_values("qwen3.5-plus"), "disabled,enabled");
        assert_eq!(model_values("qwen-vl-max"), "");
        assert_eq!(model_values("qwen-plus"), "");
    }

    #[test]
    fn moonshot_thinking_options_only_for_k2_and_k3_models() {
        // 旧 Moonshot 模型（moonshot-v1-* / kimi-for-coding）不认 thinking 开关：
        // live 选项与模型选择器候选必须一致为空（dsh r9 P2）。
        let mut cfg = ProviderConfig::deepseek(secrecy::SecretString::from(String::from("sk")));
        cfg.flavor = ProviderFlavor::Moonshot;
        let values = |cfg: &ProviderConfig| {
            options_for(cfg)
                .into_iter()
                .map(|o| o.value)
                .collect::<Vec<_>>()
                .join(",")
        };
        cfg.default_model = "kimi-k3.2-flash".into();
        assert_eq!(values(&cfg), "low,medium,high,xhigh,max");
        cfg.default_model = "kimi-k3.1-pro".into();
        assert_eq!(values(&cfg), "low,high,max");
        cfg.default_model = "kimi-k2.6".into();
        assert_eq!(values(&cfg), "disabled,enabled");
        cfg.default_model = "moonshot-v1-128k".into();
        assert_eq!(values(&cfg), "");
        cfg.default_model = "kimi-for-coding".into();
        assert_eq!(values(&cfg), "");

        let model_values = |model: &str| {
            options_for_model(model)
                .into_iter()
                .map(|o| o.value)
                .collect::<Vec<_>>()
                .join(",")
        };
        assert_eq!(model_values("kimi-k3.1-pro"), "low,high,max");
        assert_eq!(model_values("kimi-k2.6"), "disabled,enabled");
        assert_eq!(model_values("moonshot-v1-128k"), "");
        assert_eq!(model_values("kimi-for-coding"), "");
    }

    #[test]
    fn hunyuan_hy4_family_options_are_disabled_and_high() {
        // hy4 / hy4-flash / hy4-preview 官方 reasoning_effort 只收 high / no_think：
        // UI 只提供「关闭」（disabled，wire 写 no_think）与「高」；hy3 仍为开关。
        let mut cfg = ProviderConfig::deepseek(secrecy::SecretString::from(String::from("sk")));
        cfg.flavor = ProviderFlavor::Hunyuan;
        let values = |cfg: &ProviderConfig| {
            options_for(cfg)
                .into_iter()
                .map(|o| o.value)
                .collect::<Vec<_>>()
                .join(",")
        };
        let model_values = |model: &str| {
            options_for_model(model)
                .into_iter()
                .map(|o| o.value)
                .collect::<Vec<_>>()
                .join(",")
        };
        for model in ["hy4", "hy4-flash", "hy4-preview"] {
            cfg.default_model = model.into();
            assert_eq!(values(&cfg), "disabled,high", "{model}");
            assert_eq!(model_values(model), "disabled,high", "{model}");
        }
        cfg.default_model = "hy3".into();
        assert_eq!(values(&cfg), "disabled,enabled");
        assert_eq!(model_values("hy3"), "disabled,enabled");

        // 历史 low 配置归一显示 high（wire 同步映射），不再展示不可选档位。
        cfg.default_model = "hy4-flash".into();
        cfg.reasoning.thinking = Some(true);
        cfg.reasoning.effort = Some("low".into());
        assert_eq!(current_for(&cfg).as_deref(), Some("high"));
    }
}
