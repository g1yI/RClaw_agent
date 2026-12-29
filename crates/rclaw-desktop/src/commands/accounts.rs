//! 设置 → 账户与用量。只向界面提供可装配的账户、脱敏额度和固定的官方入口。

use rclaw_cli::config::Config;
use rclaw_llm::ProviderFlavor;
use rclaw_tools::QuotaTarget;
use serde::Serialize;
use tauri::State;

use crate::state::AppState;

const KIMI_CN: &str = "https://platform.kimi.com/console/recharge";
const KIMI_INTL: &str = "https://platform.kimi.ai/console/recharge";
const KIMI_CODE: &str = "https://www.kimi.com/code/console";

#[derive(Serialize)]
pub struct ProviderAccount {
    name: String,
    model: String,
    route_key: String,
    usage: Option<Vec<rclaw_store::usage::ProviderUsage>>,
    quota_label: &'static str,
    manual: Option<&'static str>,
    billing_url: Option<&'static str>,
    billing_qr: Option<String>,
}

// 不能按 provider 名或配置的兼容协议判断收款方。只认官方主机，绝不拼接
// base_url、密钥或账户信息。二维码只打开官网，订单和支付均由登录后的平台处理。
fn billing_url(base_url: &str) -> Option<&'static str> {
    let url = reqwest::Url::parse(base_url).ok()?;
    if url.scheme() != "https" || url.port().is_some() {
        return None;
    }
    Some(match url.host_str()? {
        "api.deepseek.com" => "https://platform.deepseek.com/top_up",
        "api.moonshot.cn" => KIMI_CN,
        "api.moonshot.ai" => KIMI_INTL,
        "api.kimi.com" | "api.kimi.ai" => KIMI_CODE,
        "open.bigmodel.cn" => "https://open.bigmodel.cn/console/overview",
        host if host == "dashscope.aliyuncs.com"
            || host.ends_with(".cn-beijing.maas.aliyuncs.com") =>
        {
            "https://billing-cost.console.aliyun.com/fortune/fund-management/recharge"
        }
        "dashscope-intl.aliyuncs.com" => {
            "https://billing-cost.console.alibabacloud.com/fortune/billing-account"
        }
        "tokenhub.tencentmaas.com" | "api.hunyuan.cloud.tencent.com" => {
            "https://console.cloud.tencent.com/expense"
        }
        "tokenhub-intl.tencentmaas.com" => "https://console.tencentcloud.com/expense",
        _ => return None,
    })
}

// 额度查询绑定列表读取时的路由和密钥，只向前端返回当前进程内有效的标识。
fn account_ticket(config: &rclaw_llm::ProviderConfig) -> String {
    use sha2::{Digest, Sha256};
    static SALT: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    let mut digest = Sha256::new();
    digest.update(SALT.get_or_init(rand::random));
    digest.update(config.usage_account_key());
    digest.update(config.route_key());
    format!("{:x}", digest.finalize())
}

// 仅向已知官方 HTTPS 地址自动查询，兼容代理不一定允许跨路径使用模型密钥。
fn quota_info(config: &rclaw_llm::ProviderConfig) -> (&'static str, Option<&'static str>) {
    let url = billing_url(&config.base_url);
    match config.flavor {
        _ if url.is_none() || ProviderFlavor::detect(&config.base_url) != config.flavor => {
            ("自定义账户", Some("请在服务商网站查看余额和充值。"))
        }
        ProviderFlavor::Hunyuan => (
            "腾讯云账户",
            Some("请前往费用中心查看余额，模型密钥无查询权限。"),
        ),
        ProviderFlavor::Generic => ("自定义账户", Some("请在服务商网站查看余额和充值。")),
        ProviderFlavor::Moonshot => match url {
            Some(KIMI_CODE) => ("Kimi Code", Some("请在控制台查看会员共享额度和加油包。")),
            Some(KIMI_CN) => ("账户余额 · 人民币", None),
            Some(KIMI_INTL) => ("账户余额 · 美元", None),
            _ => ("账户余额", None),
        },
        ProviderFlavor::DeepSeek => ("账户余额", None),
        ProviderFlavor::Qwen => ("模型限流配额 · 余额请在费用中心查看", None),
        ProviderFlavor::Zhipu => ("Coding Plan 用量 · 余额请在控制台查看", None),
    }
}

fn accounts(cfg: &Config, session: Option<&rclaw_store::SessionStore>) -> Vec<ProviderAccount> {
    cfg.llm
        .providers
        .iter()
        .filter_map(|entry| {
            let config = cfg.build_provider_config_for(&entry.name).ok()?;
            let url = billing_url(&config.base_url);
            let (quota_label, manual) = quota_info(&config);
            let billing_qr = url
                .filter(|_| !cfg!(target_os = "android"))
                .and_then(|url| super::sync::qr_png(url).ok())
                .map(|png| format!("data:image/png;base64,{}", super::encode_base64(&png)));
            Some(ProviderAccount {
                route_key: account_ticket(&config),
                usage: session.and_then(|s| s.provider_usage(&config.usage_account_key()).ok()),
                name: config.name,
                model: config.default_model,
                quota_label,
                manual,
                billing_url: url,
                billing_qr,
            })
        })
        .collect()
}

#[tauri::command]
pub async fn provider_accounts(state: State<'_, AppState>) -> Result<Vec<ProviderAccount>, String> {
    let home = state.home.clone();
    let session = state.session();
    super::run_blocking("读取账户", move || {
        let cfg =
            Config::load_from_dir_readonly(&home).map_err(|_| "无法读取账户，请检查模型配置")?;
        Ok(accounts(&cfg, session.as_ref()))
    })
    .await
}

#[tauri::command]
pub async fn provider_account_quota(
    state: State<'_, AppState>,
    provider: String,
    route_key: String,
) -> Result<String, String> {
    let home = state.home.clone();
    let target = super::run_blocking("读取额度配置", move || {
        let cfg =
            Config::load_from_dir_readonly(&home).map_err(|_| "无法读取账户，请检查模型配置")?;
        let config = cfg
            .build_provider_config_for(&provider)
            .map_err(|_| "账户配置已更改，请刷新")?;
        // 等待查询时若切了端点，旧的币种标记和充值入口不能再与新余额配对。
        if account_ticket(&config) != route_key || quota_info(&config).1.is_some() {
            return Err("账户配置已更改，请刷新".into());
        }
        Ok(QuotaTarget::from(config))
    })
    .await?;
    target.report().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recharge_is_bound_to_official_host_and_region() {
        assert_eq!(
            billing_url("https://api.moonshot.cn/v1"),
            Some("https://platform.kimi.com/console/recharge")
        );
        assert_eq!(
            billing_url("https://api.moonshot.ai/v1"),
            Some("https://platform.kimi.ai/console/recharge")
        );
        assert_eq!(
            billing_url("https://api.kimi.com/coding/v1"),
            Some("https://www.kimi.com/code/console")
        );
        assert_eq!(
            billing_url("https://llm-test.cn-beijing.maas.aliyuncs.com/compatible-mode/v1"),
            billing_url("https://dashscope.aliyuncs.com/compatible-mode/v1")
        );
        for url in [
            "https://api.deepseek.com.example/v1",
            "https://tenant.cn-beijing.maas.aliyuncs.com.example/v1",
            "https://api.deepseek.com@example.org/v1",
            "http://api.deepseek.com",
            "https://proxy.example/deepseek",
        ] {
            assert!(billing_url(url).is_none());
        }
    }

    #[test]
    fn accounts_skip_empty_keys_and_keep_credentials_private() {
        let cfg = Config::parse_str(
            r#"
            [llm]
            provider = "one"
            [[llm.providers]]
            name = "one"
            base_url = "https://api.deepseek.com/v1"
            model = "deepseek-flash"
            api_key = "private-key"
            [[llm.providers]]
            name = "empty"
            base_url = "https://api.moonshot.cn/v1"
            model = "kimi-k3.2-flash"
            api_key = "   "
            [[llm.providers]]
            name = "deepseek"
            base_url = "https://proxy.example/v1"
            model = "sample"
            api_key = "another-private-key"
        "#,
        )
        .unwrap();
        let items = accounts(&cfg, None);
        let mut config = cfg.build_provider_config_for("one").unwrap();
        assert_eq!(items[0].route_key, account_ticket(&config));
        assert!(quota_info(&config).1.is_none());
        let mut proxy = config.clone();
        proxy.base_url = "https://proxy.example/tenant/v1".into();
        proxy.flavor = ProviderFlavor::DeepSeek;
        assert!(quota_info(&proxy).1.is_some());
        config.api_key = secrecy::SecretString::from(String::from("key-changed"));
        assert_ne!(items[0].route_key, account_ticket(&config));
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0].billing_url,
            Some("https://platform.deepseek.com/top_up")
        );
        assert!(items[1].billing_url.is_none() && items[1].manual.is_some());
        assert!(!serde_json::to_string(&items).unwrap().contains("private-"));
        #[cfg(not(target_os = "android"))]
        {
            use base64::Engine;
            let data = items[0]
                .billing_qr
                .as_deref()
                .unwrap()
                .strip_prefix("data:image/png;base64,")
                .unwrap();
            let png = base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap();
            let image = image::load_from_memory(&png).unwrap().to_luma8();
            let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(
                image.width() as usize,
                image.height() as usize,
                |x, y| image.get_pixel(x as u32, y as u32).0[0],
            );
            let grids = prepared.detect_grids();
            assert_eq!(grids[0].decode().unwrap().1, items[0].billing_url.unwrap());
        }
    }
}
