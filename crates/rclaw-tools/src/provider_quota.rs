//! provider_quota：查询已配置 LLM provider 的剩余额度。
//!
//! 按 [`ProviderFlavor`] 路由到各家的额度端点（URL 从条目 base_url 的
//! scheme+host 派生，key 只发回原域名）：
//! - DeepSeek：`GET {origin}/user/balance` —— 账户余额（官方公开接口）。
//! - Kimi/Moonshot：`GET {origin}/v1/users/me/balance` —— 可用/代金券/现金余额（官方公开接口）。
//! - 智谱：`GET {origin}/api/monitor/usage/quota/limit` —— Coding Plan 的 5 小时/每周
//!   Token 窗口已用百分比、MCP 月度配额与套餐档位（平台内部监控端点，未写入官方公开
//!   API 文档，结构可能调整；字段语义按 2026-12-18 线上实测定案，未知字段原样透出）。
//! - 千问（DashScope）：`GET {origin}/api/v1/quotas` 分页拉取 —— 各模型限流配额
//!   （TPM/周期）。注意：DashScope 的 `sk-` key **查不到账户余额**，这是 sk- key 侧
//!   能查的天花板（2026-12-18 GitHub 调研定案：社区方案要么走阿里云 BSS OpenAPI 的
//!   AK/SK 另一套凭据，要么走千问工作台登录态的逆向控制台接口，均超出 RClaw 凭据
//!   体系）；输出末尾会如实注明这一口径。
//! - 腾讯混元（TokenHub）/ Generic（自定义代理）：无公开的 key 侧额度接口，如实说明
//!   （TokenHub 的 sk- key 只暴露 /v1/models；账号余量需腾讯云 SecretId/SecretKey 的
//!   TC3 签名管控面 API，且 API 自动领取的账号连管控面也无余量接口——社区最深的
//!   接入 dsh-connect-tokenhub 同口径，只能逐模型 1-token 探测试）。
//!
//! 密钥安全：key 全程留在进程内（`SecretString`），只进 `Authorization` 头；任何上游
//! 内容（响应字段、错误文案、JSON 片段）在进入模型可见输出前先替换 key 再截断。
//! 响应体带上限（额度 JSON 只有 KB 级）。

use std::time::Duration;

use async_trait::async_trait;
use chrono::Local;
use futures::future::join_all;
use futures::StreamExt;
use rclaw_llm::ProviderFlavor;
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;

use crate::{Tool, ToolResult};

/// 单个额度请求的超时。多目标按 [`QUOTA_CONCURRENCY`] 分批并发（块内并发、块间串行）；
/// 千问单目标最多 [`MAX_QUOTA_PAGES`] 页串行（最坏 4×15s = 60s），其它族单请求。
/// 整体最坏耗时 ≈ ceil(目标数 / 并发数) × 15s（千问目标 ×4），没有跨目标的统一
/// deadline——工具层自身的调用超时兜底。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// 额度响应体的字节上限（正常为 KB 级 JSON；防异常网关把任意大体读进内存）。
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// 非 2xx 错误体的字节上限（只用于提取错误码，读完即丢）。
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;

/// 一个可查询额度的 provider 快照（来自 `[[llm.providers]]` 条目，只收有 api_key 的）。
#[derive(Clone)]
pub struct QuotaTarget {
    pub name: String,
    pub model: String,
    pub flavor: ProviderFlavor,
    pub base_url: String,
    pub api_key: SecretString,
}

impl From<rclaw_llm::ProviderConfig> for QuotaTarget {
    fn from(cfg: rclaw_llm::ProviderConfig) -> Self {
        QuotaTarget {
            name: cfg.name,
            model: cfg.default_model,
            flavor: cfg.flavor,
            base_url: cfg.base_url,
            api_key: cfg.api_key,
        }
    }
}

impl QuotaTarget {
    /// 设置页每个账户独立返回，不附加模型工具的标题。复用同一请求和脱敏流程。
    pub async fn report(&self) -> Result<String, String> {
        Ok(cap_output(query_target(&http_client()?, self).await))
    }
}

/// 查询已配置 LLM provider 的剩余额度。
pub struct ProviderQuotaTool {
    targets: Vec<QuotaTarget>,
    /// 有 key 但启动期装配失败的条目：工具如实呈现失败原因，而不是误导用户
    /// 「先填 key」（dsh r1 bootstrap P1）。reason 在装配点已对本条目 key 脱敏。
    failed: Vec<FailedQuotaTarget>,
}

/// 一个装配失败的 provider 条目快照。
#[derive(Clone)]
pub struct FailedQuotaTarget {
    pub name: String,
    pub reason: String,
}

impl ProviderQuotaTool {
    pub fn new(targets: Vec<QuotaTarget>, failed: Vec<FailedQuotaTarget>) -> Self {
        ProviderQuotaTool { targets, failed }
    }
}

#[async_trait]
impl Tool for ProviderQuotaTool {
    fn name(&self) -> &str {
        "provider_quota"
    }

    fn description(&self) -> &str {
        "查询已配置 API key 的 LLM provider 的实时剩余额度（不含免费网页模型）。\
         DeepSeek / Kimi 返回账户余额；智谱返回 Coding Plan 的 5 小时与每周 Token 窗口\
         已用百分比、重置时间、MCP 工具月度配额与套餐档位；千问（DashScope）返回各模型\
         限流配额（DashScope key 查不到账户余额）；腾讯混元（TokenHub）与自定义代理端点\
         无公开额度接口，会如实说明。入参 provider 可选：传条目名（如 zhipu）查单个，\
         缺省并发查询全部。"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "provider": {
                    "type": "string",
                    "description": "要查询的 provider 条目名（[[llm.providers]] 的 name，如 zhipu / deepseek / kimi）。缺省查询全部已配置 key 的 provider。"
                }
            }
        })
    }

    async fn execute(&self, input: Value) -> ToolResult {
        // 入参分类：缺失/null/空白串 = 查全部；字符串 = 过滤单个；其它类型 = 参数错误
        // （不做静默降级，避免「传了对象却查了全部」的假成功，dsh r1 P2-1）。
        let want = match input.get("provider") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => {
                let text = text.trim();
                if text.is_empty() {
                    None
                } else {
                    Some(text.to_string())
                }
            }
            Some(_) => {
                return ToolResult::err("入参 provider 必须是字符串（[[llm.providers]] 的条目名）");
            }
        };

        // 单查分支：先查可查询清单，再查装配失败清单，最后才是「不存在」。
        if let Some(want) = want.as_deref() {
            // 入参名不回显原文（超长名同样占上下文），统一截断。
            let want_display = truncate_chars(want, 80);
            if let Some(target) = self.targets.iter().find(|t| t.name == want) {
                let client = match http_client() {
                    Ok(client) => client,
                    Err(error) => return err_capped(error),
                };
                let report = query_target(&client, target).await;
                return ToolResult::ok(cap_output(format!(
                    "【{} · {}】\n{report}",
                    target.name, target.model
                )));
            }
            if let Some(failed) = self.failed.iter().find(|f| f.name == want) {
                return err_capped(format!(
                    "provider '{want_display}' 启动装配失败，无法查询额度（原因：{}）。\
                     请修复该条目配置后重启应用。",
                    failed.reason
                ));
            }
            return err_capped(format!(
                "provider '{want_display}' 未配置 api_key 或不存在；可查询的 provider：{}{}",
                join_names(&self.targets),
                failed_names_suffix(&self.failed)
            ));
        }

        // 全查分支。
        if self.targets.is_empty() && self.failed.is_empty() {
            return ToolResult::ok(
                "当前没有任何已配置 api_key 的 LLM provider 条目，无法查询额度。\
                 请先在 rclaw.toml 的 [[llm.providers]] 填入 api_key。",
            );
        }
        let mut out = String::new();
        if !self.targets.is_empty() {
            let client = match http_client() {
                Ok(client) => client,
                Err(error) => return err_capped(error),
            };
            // 并发上限 QUOTA_CONCURRENCY：按块并发（join_all 逐块等待），块内并发、
            // 块间串行，输出顺序与配置顺序一致（dsh r1 P2-3）。不用 buffer_unordered
            // ——async-trait 方法里「迭代器闭包返回 async 块 + 无序流」会触发
            // rustc「implementation of FnOnce is not general enough」（#102211）。
            // Client 内部是 Arc，clone 即共享连接池。
            let client = std::sync::Arc::new(client);
            let indexed: Vec<(usize, &QuotaTarget)> = self.targets.iter().enumerate().collect();
            let mut ordered_reports: Vec<String> = Vec::with_capacity(indexed.len());
            for chunk in indexed.chunks(QUOTA_CONCURRENCY) {
                let mut reports: Vec<(usize, String)> =
                    join_all(chunk.iter().map(|(index, target)| {
                        let client = std::sync::Arc::clone(&client);
                        async move { (*index, query_target(&client, target).await) }
                    }))
                    .await;
                reports.sort_by_key(|(index, _)| *index);
                ordered_reports.extend(reports.into_iter().map(|(_, report)| report));
            }
            for (target, report) in self.targets.iter().zip(ordered_reports) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&format!("【{} · {}】\n", target.name, target.model));
                out.push_str(&report);
            }
        }
        if !self.failed.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("【装配失败（无法查询，详见启动日志）】\n");
            for failed in &self.failed {
                out.push_str(&format!("- {}：{}\n", failed.name, failed.reason));
            }
            out.push_str("请修复上述条目配置后重启应用。");
        }
        ToolResult::ok(cap_output(out))
    }

    /// 纯只读 HTTP 查询，无共享可变状态，可与同批工具并发。
    fn parallel_safe(&self) -> bool {
        true
    }
}

fn join_names(targets: &[QuotaTarget]) -> String {
    if targets.is_empty() {
        "（无——没有可查询的 provider 条目）".to_string()
    } else {
        targets
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn failed_names_suffix(failed: &[FailedQuotaTarget]) -> String {
    if failed.is_empty() {
        String::new()
    } else {
        let names: Vec<&str> = failed.iter().map(|f| f.name.as_str()).collect();
        format!("；装配失败不可查：{}", names.join(", "))
    }
}

/// 并发查询上限：llm.providers 是人工维护的小清单，4 足够且不放大突发流量。
const QUOTA_CONCURRENCY: usize = 4;
/// 汇总输出的字符上限（防条目过多时把大量上下文塞给模型）。
const MAX_OUTPUT_CHARS: usize = 32 * 768;

fn cap_output(text: String) -> String {
    if text.chars().count() > MAX_OUTPUT_CHARS {
        let cut: String = text.chars().take(MAX_OUTPUT_CHARS).collect();
        format!("{cut}\n…（输出超过 {MAX_OUTPUT_CHARS} 字符上限，已截断）")
    } else {
        text
    }
}

/// 错误出口也过同一道输出上限（dsh r2 P2-6：未知 provider 名、装配原因等
/// 错误分支此前可绕过 cap_output）。
fn err_capped(message: String) -> ToolResult {
    ToolResult::err(cap_output(message))
}

/// HTTP 客户端：总超时 + 禁跟随重定向（跨源重定向可能把带 Authorization 的请求
/// 带到别的主机，reqwest 默认跟随并按自身规则剥离头部，显式禁掉更稳，dsh r2 P2-5）。
/// 构造失败显式报错而非回退到无超时的默认客户端（Client::new() 在 TLS 初始化失败时
/// 本身会 panic，dsh r1 P2-2）。
fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("HTTP 客户端初始化失败：{error}"))
}

/// 查询单个目标，返回多行文本（成功内容或失败原因，两者都是「数据」而非工具错误）。
async fn query_target(client: &reqwest::Client, target: &QuotaTarget) -> String {
    let key = target.api_key.expose_secret();
    let text = match quota_endpoint(&target.flavor, &target.base_url) {
        EndpointPlan::Unsupported(reason) => reason,
        EndpointPlan::Get { url } => {
            tracing::debug!(provider = %target.name, endpoint = %url, "provider_quota 查询开始");
            match send_quota_request(client, &url, key).await {
                Ok(body) => render_body(&target.flavor, &body, key),
                Err(error) => format!("查询失败：{error}"),
            }
        }
        EndpointPlan::QwenPages { origin } => {
            tracing::debug!(provider = %target.name, %origin, "provider_quota 千问分页查询开始");
            match qwen_quotas(client, &origin, key).await {
                Ok(body) => render_body(&target.flavor, &body, key),
                Err(error) => format!("查询失败：{error}"),
            }
        }
    };
    // 脱敏咽喉点：上游返回的任何字段（成功信封的 message/未知项/分项名等）与错误串
    // 都可能意外携带 key，进入模型可见输出前统一替换（dsh r1 P0-2/P1-1 兜底）。
    sanitize(&text, key)
}

/// 渲染响应体。body 先脱敏再解析/渲染（dsh r2 P1-1）：渲染器内部的 JSON 片段截断
/// 不会把跨截断边界的 key 片段漏出去。
fn render_body(flavor: &ProviderFlavor, body: &str, key: &str) -> String {
    let mut text = render_quota_payload(flavor, &sanitize(body, key), key);
    if text.is_empty() {
        text = "响应成功但未包含可识别的额度字段（可能该 key 无套餐/额度数据）".to_string();
    }
    text
}

/// 千问分页拉取：page_size 压小（单页远小于 64KB 响应上限），按 total 翻页，
/// 最多 [`MAX_QUOTA_PAGES`] 页，超出如实标注（dsh r2 P2-1）。聚合结果重新包成
/// 渲染器认识的信封。
async fn qwen_quotas(client: &reqwest::Client, origin: &str, key: &str) -> Result<String, String> {
    let mut all: Vec<Value> = Vec::new();
    let mut total: Option<i64> = None;
    let mut capped = false;
    // 页级失败信封透传（dsh r3 P1-1）：HTTP 200 但带 code/message 的失败页不能被
    // 当成空页聚合吞掉。首个「空数据 + 显式错误码」页直接透传原始信封；否则把
    // 最后见到的 code/message 一并带回，交渲染器按「显式状态优先」标注。
    let mut last_code = String::new();
    let mut last_message = String::new();
    for page in 1..=MAX_QUOTA_PAGES {
        let url = format!("{origin}/api/v1/quotas?page_no={page}&page_size={QUOTA_PAGE_SIZE}");
        let body = send_quota_request(client, &url, key).await?;
        let root: Value = serde_json::from_str(body.trim())
            .map_err(|error| format!("响应不是合法 JSON：{error}"))?;
        let page_code = root["code"].as_str().unwrap_or_default();
        let page_message = root["message"].as_str().unwrap_or_default();
        let page_quotas = root["output"]["quotas"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if (!page_code.is_empty() || !page_message.is_empty())
            && page_quotas.is_empty()
            && all.is_empty()
        {
            // 还没有任何数据就遇到失败信封：无数据可展示，直接透传。
            return Ok(root.to_string());
        }
        if !page_code.is_empty() {
            last_code = page_code.to_string();
        }
        if !page_message.is_empty() {
            last_message = page_message.to_string();
        }
        total = root["output"]["total"].as_i64().or(total);
        let fetched = page_quotas.len();
        all.extend(page_quotas);
        if fetched < QUOTA_PAGE_SIZE {
            break;
        }
        if total.is_some_and(|total| all.len() as i64 >= total) {
            break;
        }
        if page == MAX_QUOTA_PAGES {
            capped = true;
        }
    }
    let wrapper = serde_json::json!({
        "output": { "quotas": all, "total": total.unwrap_or(all.len() as i64) },
        "_capped": capped,
        "code": last_code,
        "message": last_message,
    });
    Ok(wrapper.to_string())
}

/// 按 flavor 推导额度端点 URL 或给出「不支持」说明。
fn quota_endpoint(flavor: &ProviderFlavor, base_url: &str) -> EndpointPlan {
    // 不支持的族先返回：不要求 base_url 可解析，也绝不回显原始 base_url
    //（畸形 URL 的 userinfo/query 可能携带敏感内容，dsh r1 P2-4）。
    match flavor {
        // TokenHub 的 sk- key 只暴露 /v1/models，无额度查询接口；账号余量在腾讯云
        // 管控面（SecretId/SecretKey 的 TC3 签名 API，另一套凭据），且 API 自动领取
        // 的账号连管控面也无余量接口（GitHub 调研定案 2026-12-18）。
        ProviderFlavor::Hunyuan => {
            return EndpointPlan::Unsupported(
                "腾讯混元（TokenHub）的 API key 侧没有额度查询接口：sk- key 只暴露\
                 /v1/models 模型目录；账号余量走腾讯云管控面的另一套凭据\
                （SecretId/SecretKey TC3 签名），且 API 自动领取额度的账号连管控面也\
                 没有余量接口，无法查询。"
                    .to_string(),
            )
        }
        // 自定义代理端点的额度语义由代理自身定义，RClaw 不猜测。
        ProviderFlavor::Generic => {
            return EndpointPlan::Unsupported(
                "自定义/代理端点（generic）没有公开的额度查询接口，无法查询。".to_string(),
            )
        }
        _ => {}
    }
    let Some(origin) = origin_of(base_url) else {
        return EndpointPlan::Unsupported(
            "查询失败：base_url 无法解析出可用的 https origin（明文 http 仅允许本机回环\
             地址，远端 http 会以明文发送 key，已拒绝；请检查 rclaw.toml 的 base_url）"
                .to_string(),
        );
    };
    match flavor {
        // 官方余额端点在 origin 根下（不在 /v1 前缀内）。
        ProviderFlavor::DeepSeek => EndpointPlan::Get {
            url: format!("{origin}/user/balance"),
        },
        // 智谱的监控端点与 base_url 同源（coding / paas 端点都在该 host 下）。
        ProviderFlavor::Zhipu => EndpointPlan::Get {
            url: format!("{origin}/api/monitor/usage/quota/limit"),
        },
        // Moonshot 平台余额端点在 /v1 前缀下；Kimi Code 端点（api.kimi.com）可能不存在，
        // 失败时如实报错。
        ProviderFlavor::Moonshot => EndpointPlan::Get {
            url: format!("{origin}/v1/users/me/balance"),
        },
        // DashScope 限流配额走分页流（key 侧唯一可查的额度信息）。
        ProviderFlavor::Qwen => EndpointPlan::QwenPages { origin },
        // 上面的早返回已拦掉 Hunyuan/Generic，这里只是 match 完备性兜底。
        _ => EndpointPlan::Unsupported("该 provider 族不支持额度查询。".to_string()),
    }
}

enum EndpointPlan {
    Get {
        url: String,
    },
    /// 千问：按页拉取（page_size 压小防超响应上限），origin 由调用方逐页拼 URL。
    QwenPages {
        origin: String,
    },
    Unsupported(String),
}

/// 千问分页参数：单页条数与页数上限（dsh r2 P2-1）。
const QUOTA_PAGE_SIZE: usize = 50;
const MAX_QUOTA_PAGES: usize = 4;

/// 从 base_url 派生 scheme+host(+非默认端口)。只保留原点，丢弃路径/query/fragment。
/// 明文 `http://` 只放行本机回环地址（本地代理/测试用）：远端 http 会以明文发送
/// Bearer key，直接拒绝（dsh r2 P2-5）。
fn origin_of(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    let serialized = url.origin().ascii_serialization();
    if serialized.starts_with("https://") {
        return Some(serialized);
    }
    if serialized.starts_with("http://") && url.host_str().is_some_and(is_loopback_host) {
        return Some(serialized);
    }
    None
}

/// 本机回环判定：localhost / *.localhost / 回环 IP（127.0.0.0/8、::1）。
/// 必须走 `IpAddr::is_loopback()` 而不是字符串前缀——`127.` 前缀会把
/// `127.evil.com` 这类普通域名误放行（dsh r3 P1-2）；IPv6 的 `host_str()`
/// 带方括号（`[::1]`），先剥括号再解析。
fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// 发起 GET 请求并返回成功响应体文本；非 2xx / 超限 / 网络错误归一为可读错误串。
async fn send_quota_request(
    client: &reqwest::Client,
    url: &str,
    key: &str,
) -> Result<String, String> {
    let resp = client
        .get(url)
        .header("Authorization", format!("Bearer {key}"))
        .send()
        .await
        .map_err(|error| {
            format!(
                "网络错误：{}",
                truncate_chars(&sanitize(&error.to_string(), key), 120)
            )
        })?;
    let status = resp.status();
    if !status.is_success() {
        let body = read_capped(resp, MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_default();
        let body = String::from_utf8_lossy(&body).into_owned();
        return Err(error_summary(status.as_u16(), &body, key));
    }
    let bytes = read_capped(resp, MAX_RESPONSE_BYTES).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// 带上限地读响应体；超限返回错误（额度接口不该有大体）。
async fn read_capped(resp: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    let mut stream = resp.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| error.to_string())?;
        if out.len().saturating_add(chunk.len()) > max {
            return Err(format!("响应体超过 {max} 字节上限，已中止读取"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// 把非 2xx 收敛为「状态码 + 受控错误码/短消息」：正文可能回显任意内容，先脱敏再截断。
fn error_summary(status: u16, body: &str, key: &str) -> String {
    let mut parts = vec![format!("HTTP {status}")];
    let mut snippet = String::new();
    if let Ok(root) = serde_json::from_str::<Value>(body.trim()) {
        // 常见信封：{error:{code,message}} / {code,msg} / {message}。
        let code = root["error"]["code"]
            .as_str()
            .map(str::to_string)
            .or_else(|| root["code"].as_i64().map(|code| code.to_string()))
            .or_else(|| root["code"].as_str().map(str::to_string));
        if let Some(code) = code.as_deref().filter(|code| !code.is_empty()) {
            // code 同样来自上游正文：先脱敏再截断（dsh r1 P0-1）。
            parts.push(format!("code={}", truncate_chars(&sanitize(code, key), 64)));
        }
        for field in ["message", "msg"] {
            let message = root["error"][field]
                .as_str()
                .or_else(|| root[field].as_str())
                .unwrap_or_default();
            if !message.is_empty() {
                snippet = message.to_string();
                break;
            }
        }
    }
    let snippet = truncate_chars(&sanitize(&snippet, key), 120);
    if snippet.is_empty() {
        parts.push("错误正文已省略".to_string());
    } else {
        parts.push(snippet);
    }
    parts.join("，")
}

/// 把 key 出现处替换为占位符（响应/错误文案理论上不该带 key，双保险）。
fn sanitize(text: &str, key: &str) -> String {
    if key.is_empty() {
        text.to_string()
    } else {
        text.replace(key, "<redacted>")
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

// ---------------------------------------------------------------------------
// 各 flavor 的响应渲染
// ---------------------------------------------------------------------------

/// 按 flavor 渲染额度响应体。空串表示没有可识别字段（调用方给出兜底文案）。
fn render_quota_payload(flavor: &ProviderFlavor, body: &str, key: &str) -> String {
    let Ok(root) = serde_json::from_str::<Value>(body.trim()) else {
        return format!(
            "响应不是合法 JSON：{}",
            truncate_chars(&sanitize(body, key), 120)
        );
    };
    match flavor {
        ProviderFlavor::DeepSeek => render_deepseek(&root),
        ProviderFlavor::Zhipu => render_zhipu(&root),
        ProviderFlavor::Moonshot => render_moonshot(&root),
        ProviderFlavor::Qwen => render_qwen(&root),
        // Unsupported 分支不发请求，走不到这里。
        _ => String::new(),
    }
}

fn render_deepseek(root: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(available) = root["is_available"].as_bool() {
        lines.push(if available {
            "账户可用".to_string()
        } else {
            "账户余额不足（is_available=false），API 调用将失败".to_string()
        });
    }
    if let Some(infos) = root["balance_infos"].as_array() {
        for info in infos {
            // total_balance 缺失时如实跳过，不用「?」伪造数值（dsh r1 P2-5）。
            let Some(total) = info["total_balance"].as_str() else {
                lines.push("余额条目缺少 total_balance 字段，已跳过".to_string());
                continue;
            };
            let currency = info["currency"].as_str().unwrap_or("币种未知");
            let mut line = format!("总余额 {total} {currency}");
            let granted = info["granted_balance"].as_str().unwrap_or_default();
            let topped = info["topped_up_balance"].as_str().unwrap_or_default();
            if !granted.is_empty() && granted != "0.00" {
                line.push_str(&format!("（其中赠金 {granted}）"));
            }
            if !topped.is_empty() && topped != "0.00" {
                line.push_str(&format!("（其中充值 {topped}）"));
            }
            lines.push(line);
        }
    }
    lines.join("\n")
}

/// 智谱 Coding Plan 窗口语义（2026-12-18 线上实测定案，dsh 战役沉淀）：
/// - `type=TOKENS_LIMIT` + `unit=3`（number=5）→ 5 小时 Token 窗口
/// - `type=TOKENS_LIMIT` + `unit=6`（number=1）→ 每周 Token 窗口
/// - `type=TIME_LIMIT` + `unit=5` → MCP 工具月度配额
///
/// `percentage` 一律是已用百分比（0-100）；`nextResetTime` 为毫秒时间戳。
fn render_zhipu(root: &Value) -> String {
    let limits = root["data"]["limits"].as_array();
    let explicit_fail = root["success"].as_bool() == Some(false)
        || root["code"]
            .as_i64()
            .map(|code| code != 200)
            .unwrap_or(false);
    let message = root["msg"]
        .as_str()
        .or_else(|| root["message"].as_str())
        .unwrap_or("（无错误信息）");
    // 显式失败态优先：先报失败；响应若同时带数据则附上并标注「可能不可信」，
    // 不让数据静默盖过失败态（dsh r2 P2-2）。
    let mut lines = Vec::new();
    if explicit_fail {
        lines.push(format!("接口返回失败：{message}"));
        if limits.is_none() {
            return lines.join("\n");
        }
        lines.push("（响应同时附带数据，以下内容可能不可信）".to_string());
    }
    if let Some(level) = root["data"]["level"].as_str() {
        lines.push(format!("套餐档位：{level}"));
    }
    let Some(limits) = limits else {
        return lines.join("\n");
    };
    for limit in limits {
        let kind = limit["type"].as_str().unwrap_or_default();
        let unit = limit["unit"].as_i64().unwrap_or(-1);
        let percentage = limit["percentage"].as_f64();
        match (kind, unit) {
            ("TOKENS_LIMIT", 3) => {
                lines.push(window_line("5 小时 Token 窗口", limit, percentage));
            }
            ("TOKENS_LIMIT", 6) => {
                lines.push(window_line("每周 Token 窗口", limit, percentage));
            }
            ("TIME_LIMIT", 5) => {
                // 实测线上数据（2026-12-18）：usage=月度上限（Pro=1000）、
                // currentValue=已用、remaining=剩余、percentage=已用百分比；
                // number/unit 是「周期数」（unit=5 + number=1 = 1 个月），不是上限
                // ——早期解读（number=次数上限）与线上不符，按实测为准。
                let quota = limit["usage"].as_f64();
                let used = limit["currentValue"].as_f64();
                let remaining = limit["remaining"].as_f64();
                let mut line = match (used, quota) {
                    (Some(used), Some(quota)) => {
                        format!("MCP 月度配额：已用 {used:.0}/{quota:.0}")
                    }
                    (None, Some(quota)) => {
                        format!("MCP 月度配额：上限 {quota:.0}，用量未知")
                    }
                    (Some(used), None) => format!("MCP 月度配额：已用 {used:.0}"),
                    _ => "MCP 月度配额：用量未知".to_string(),
                };
                if let Some(remaining) = remaining {
                    line.push_str(&format!("（剩余 {remaining:.0}）"));
                }
                if let Some(reset) = reset_line(limit) {
                    line.push_str(&format!("，{reset}"));
                }
                lines.push(line);
                if let Some(details) = limit["usageDetails"].as_array() {
                    let mut parts: Vec<String> = Vec::new();
                    for detail in details {
                        if let (Some(model), Some(used)) =
                            (detail["modelCode"].as_str(), detail["usage"].as_f64())
                        {
                            parts.push(format!("{model} {used:.0}"));
                        }
                    }
                    if !parts.is_empty() {
                        lines.push(format!("  分项：{}", parts.join("，")));
                    }
                }
            }
            // 未知 type/unit：原样透出，不猜语义。
            _ => {
                let compact = truncate_chars(&limit.to_string(), 200);
                lines.push(format!("未知额度项：{compact}"));
            }
        }
    }
    lines.join("\n")
}

/// Token 窗口（5 小时/每周）统一渲染：已用百分比 + 剩余 + 重置时间。
fn window_line(label: &str, limit: &Value, percentage: Option<f64>) -> String {
    let mut line = match percentage {
        Some(pct) => {
            let remaining = (100.0 - pct).max(0.0);
            format!("{label}：已用 {pct:.0}%（剩余 {remaining:.0}%）")
        }
        None => format!("{label}：用量未知"),
    };
    if let Some(reset) = reset_line(limit) {
        line.push_str(&format!("，{reset}"));
    }
    line
}

/// `nextResetTime`（毫秒）→ 本地时间 + 剩余时长。
fn reset_line(limit: &Value) -> Option<String> {
    let ms = limit["nextResetTime"].as_i64()?;
    let reset = chrono::DateTime::from_timestamp_millis(ms)?;
    let local = reset.with_timezone(&Local);
    let diff = reset - chrono::Utc::now();
    let suffix = if diff.num_seconds() > 0 {
        let hours = diff.num_hours();
        let minutes = diff.num_minutes() % 60;
        format!("（约 {hours}小时{minutes}分后重置）")
    } else {
        "（已到重置时间，即将刷新）".to_string()
    };
    Some(format!("重置于 {}{suffix}", local.format("%Y-%m-%d %H:%M")))
}

fn render_moonshot(root: &Value) -> String {
    // 信封：{code:0, data:{available_balance, voucher_balance, cash_balance}, status:true}。
    // 显式状态优先、数据其次（dsh r2 P2-2）：code=0 但无数据是「成功无数据」不是失败；
    // code!=0 但带数据先报失败再附数据并标注可能不可信。
    let data = &root["data"];
    let has_balance = data["available_balance"].as_f64().is_some()
        || data["voucher_balance"].as_f64().is_some()
        || data["cash_balance"].as_f64().is_some();
    let code = root["code"].as_i64();
    let message = root["message"]
        .as_str()
        .or_else(|| root["msg"].as_str())
        .unwrap_or("（无错误信息）");
    let mut lines = Vec::new();
    if let Some(code) = code.filter(|code| *code != 0) {
        lines.push(format!("接口返回失败：code={code}，{message}"));
        if !has_balance {
            return lines.join("\n");
        }
        lines.push("（响应同时附带余额数据，以下内容可能不可信）".to_string());
    } else if code == Some(0) && !has_balance {
        return "接口返回成功，但响应不含余额字段".to_string();
    } else if code.is_none() && !has_balance {
        // code 缺失/非数字时不丢弃 message——HTTP 200 的 {"message":"..."} 也要
        // 带出真实原因（dsh r3 P2-3）。
        let code_text = root["code"]
            .as_str()
            .map(|text| format!("code={text}"))
            .unwrap_or_else(|| "（信封无数字 code）".to_string());
        return if message.is_empty() {
            format!("接口返回失败：{code_text}，也无余额字段")
        } else {
            format!("接口返回失败：{code_text}，{message}")
        };
    }
    if let Some(available) = data["available_balance"].as_f64() {
        lines.push(format!("可用余额 {available:.2}"));
    }
    if let Some(voucher) = data["voucher_balance"].as_f64() {
        lines.push(format!("代金券余额 {voucher:.2}"));
    }
    if let Some(cash) = data["cash_balance"].as_f64() {
        lines.push(if cash < 0.0 {
            format!("现金余额 {cash:.2}（欠费）")
        } else {
            format!("现金余额 {cash:.2}")
        });
    }
    lines.join("\n")
}

/// DashScope 限流配额：每模型 usage_limit / request_limit / 周期。非账户余额。
/// 入参可以是单页响应，也可以是 [`qwen_quotas`] 聚合后的包装信封（多 `_capped` 标记）。
fn render_qwen(root: &Value) -> String {
    let quotas = &root["output"]["quotas"];
    let code = root["code"].as_str().unwrap_or_default();
    let message = root["message"].as_str().unwrap_or_default();
    let explicit_error = !code.is_empty() || !message.is_empty();
    // 失败行尽量带上 code + message（message 可能是无信息量的占位串）。
    let failure_line = || {
        let detail = match (!code.is_empty(), !message.is_empty()) {
            (true, true) => format!("code={code}，{message}"),
            (true, false) => format!("code={code}"),
            _ => message.to_string(),
        };
        format!("接口返回失败：{detail}")
    };
    let Some(items) = quotas.as_array() else {
        // output 缺失：带 code/message 的失败信封如实转述，否则按未知结构报失败。
        if explicit_error {
            return failure_line();
        }
        return "接口返回失败：（响应无 output.quotas，也无错误信息）".to_string();
    };
    let mut lines = Vec::new();
    if explicit_error {
        // 显式状态优先（dsh r3 P1-1）：分页层透传回来的失败码不能被数据静默盖过。
        lines.push(failure_line());
        if items.is_empty() {
            return lines.join("\n");
        }
        lines.push("（响应同时附带配额数据，以下内容可能不可信）".to_string());
    }
    lines.push("模型限流配额（非账户余额）：".to_string());
    // sk- key 侧的口径脚注紧跟标题（2026-12-18 GitHub 调研定案）：余额与 Token Plan
    // 窗口需要 BSS AK/SK 或千问工作台登录态，RClaw 未接入。放条目前，防 cap_output
    // 尾部截断把它裁掉（dsh r3 P2-1）。
    lines.push(
        "（账户余额与 Token Plan 窗口需阿里云 BSS AK/SK 或千问工作台登录凭据，\
         本工具凭 sk- key 不查询）"
            .to_string(),
    );
    if items.is_empty() {
        lines.push("该 key 名下没有返回任何模型的限流配额".to_string());
    }
    for item in items {
        let model = item["model"].as_str().unwrap_or("?");
        let mut sections: Vec<String> = Vec::new();
        // model_limit 可为 null（此时配额挂在 workspace_limit 下）：两者分别渲染，
        // 不能把「有 workspace 限额」误报成「无配额明细」（dsh r1 P1-2）。
        if let Some(ml) = item["model_limit"].as_object() {
            let parts = limit_parts(ml);
            if !parts.is_empty() {
                sections.push(format!("模型级：{}", parts.join("，")));
            }
        }
        if let Some(wl) = item["workspace_limit"].as_object() {
            let parts = limit_parts(wl);
            if !parts.is_empty() {
                sections.push(format!("工作空间级：{}", parts.join("，")));
            }
        }
        if sections.is_empty() {
            lines.push(format!(
                "{model}：无配额明细（{}）",
                truncate_chars(&item.to_string(), 120)
            ));
        } else {
            lines.push(format!("{model}：{}", sections.join("；")));
        }
    }
    // 截断标注独立判定（dsh r3 P2-1）：_capped 时无论 total 是否存在都提示；
    // 未到页帽但 total 显示还有更多时给出「仅返回前 N 条」。
    if root["_capped"].as_bool() == Some(true) {
        lines.push(format!(
            "（分页上限 {} 个模型，结果可能不完整）",
            QUOTA_PAGE_SIZE * MAX_QUOTA_PAGES
        ));
    } else if let Some(total) = root["output"]["total"].as_i64() {
        if total as usize > items.len() {
            lines.push(format!(
                "（配额共 {total} 个模型，仅返回前 {} 条）",
                items.len()
            ));
        }
    }
    lines.join("\n")
}

/// 限额对象的统一字段渲染（model_limit / workspace_limit 同构）。周期字段只在
/// 对应限额存在时输出；缺周期时如实标注（dsh r2 P2-3）。字段访问必须走 `get()`：
/// `Map["k"]` 在缺键时 panic，而真实响应的可选字段随时可能缺省。
fn limit_parts(limit: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(usage) = limit.get("usage_limit").and_then(Value::as_f64) {
        let field = limit
            .get("usage_limit_field")
            .and_then(Value::as_str)
            .unwrap_or("tokens");
        if let Some(period) = limit.get("usage_limit_period").and_then(Value::as_i64) {
            parts.push(format!("用量上限 {usage:.0} {field}/{period}s"));
        } else {
            parts.push(format!("用量上限 {usage:.0} {field}（周期未知）"));
        }
    }
    if let Some(requests) = limit.get("request_limit").and_then(Value::as_f64) {
        if let Some(period) = limit.get("request_limit_period").and_then(Value::as_i64) {
            parts.push(format!("请求上限 {requests:.0}/{period}s"));
        } else {
            parts.push(format!("请求上限 {requests:.0}（周期未知）"));
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(flavor: ProviderFlavor, base_url: &str) -> QuotaTarget {
        QuotaTarget {
            name: "test".into(),
            model: "m1".into(),
            flavor,
            base_url: base_url.into(),
            api_key: SecretString::from(String::from("sk-test-key")),
        }
    }

    #[test]
    fn origin_drops_path_query_and_keeps_explicit_port() {
        assert_eq!(
            origin_of("https://open.bigmodel.cn/api/coding/paas/v4").as_deref(),
            Some("https://open.bigmodel.cn")
        );
        assert_eq!(
            origin_of("https://api.deepseek.com/v1").as_deref(),
            Some("https://api.deepseek.com")
        );
        assert_eq!(
            origin_of("http://127.0.0.1:8080/v1").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            origin_of(" https://dashscope.aliyuncs.com/compatible-mode/v1 ").as_deref(),
            Some("https://dashscope.aliyuncs.com")
        );
        // 非网络 scheme 无法派生。
        assert_eq!(origin_of("file:///tmp/config"), None);
        assert_eq!(origin_of("not a url"), None);
    }

    #[test]
    fn endpoints_match_official_paths_per_flavor() {
        match quota_endpoint(&ProviderFlavor::DeepSeek, "https://api.deepseek.com/v1") {
            EndpointPlan::Get { url } => {
                assert_eq!(url, "https://api.deepseek.com/user/balance")
            }
            _ => panic!("deepseek 应支持"),
        }
        match quota_endpoint(&ProviderFlavor::Moonshot, "https://api.moonshot.cn/v1") {
            EndpointPlan::Get { url } => {
                assert_eq!(url, "https://api.moonshot.cn/v1/users/me/balance")
            }
            _ => panic!("moonshot 应支持"),
        }
        match quota_endpoint(
            &ProviderFlavor::Zhipu,
            "https://open.bigmodel.cn/api/coding/paas/v4",
        ) {
            EndpointPlan::Get { url } => assert_eq!(
                url,
                "https://open.bigmodel.cn/api/monitor/usage/quota/limit"
            ),
            _ => panic!("zhipu 应支持"),
        }
        match quota_endpoint(
            &ProviderFlavor::Qwen,
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
        ) {
            EndpointPlan::QwenPages { origin } => {
                assert_eq!(origin, "https://dashscope.aliyuncs.com")
            }
            _ => panic!("qwen 应走分页流"),
        }
        // dsh r2 P2-5：明文 http 只放行本机回环；远端 http 拒绝（避免明文发 key）。
        match quota_endpoint(&ProviderFlavor::DeepSeek, "http://api.deepseek.com/v1") {
            EndpointPlan::Unsupported(reason) => assert!(reason.contains("明文"), "{reason}"),
            _ => panic!("远端 http 不应放行"),
        }
        match quota_endpoint(&ProviderFlavor::DeepSeek, "http://localhost:8080/v1") {
            EndpointPlan::Get { url } => assert_eq!(url, "http://localhost:8080/user/balance"),
            _ => panic!("回环 http 应放行"),
        }
        for flavor in [ProviderFlavor::Hunyuan, ProviderFlavor::Generic] {
            match quota_endpoint(&flavor, "https://example.com/v1") {
                EndpointPlan::Unsupported(reason) => assert!(reason.contains("无法查询")),
                _ => panic!("{flavor:?} 不应发请求"),
            }
        }
        // P2-4：不支持的族即使 base_url 畸形也直接给「不支持」；可查询族 base_url
        // 畸形时报「无法解析」且绝不回显原始 URL（userinfo/query 可能带敏感内容）。
        for flavor in [
            ProviderFlavor::Hunyuan,
            ProviderFlavor::Generic,
            ProviderFlavor::DeepSeek,
        ] {
            match quota_endpoint(&flavor, "https://user:pass@host.example/v1?token=x") {
                EndpointPlan::Get { url } => {
                    // 可查询族只保留 origin：userinfo/query 已剥离。
                    assert_eq!(url, "https://host.example/user/balance");
                    assert!(!url.contains("user:pass"), "{url}");
                }
                EndpointPlan::QwenPages { origin } => {
                    assert!(!origin.contains("user:pass"), "{origin}");
                }
                EndpointPlan::Unsupported(reason) => {
                    assert!(!reason.contains("user:pass"), "{reason}");
                }
            }
        }
        match quota_endpoint(&ProviderFlavor::DeepSeek, "not a url") {
            EndpointPlan::Unsupported(reason) => {
                assert!(reason.contains("无法解析"), "{reason}");
                assert!(!reason.contains("not a url"), "{reason}");
            }
            _ => panic!("畸形 URL 不应派生端点"),
        }
    }

    #[test]
    fn renders_deepseek_balance_from_official_shape() {
        let body = r#"{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"110.00","granted_balance":"10.00","topped_up_balance":"100.00"}]}"#;
        let text = render_quota_payload(&ProviderFlavor::DeepSeek, body, "sk-test-key");
        assert!(text.contains("账户可用"), "{text}");
        assert!(text.contains("总余额 110.00 CNY"), "{text}");
        assert!(text.contains("赠金 10.00"), "{text}");
    }

    #[test]
    fn renders_zhipu_coding_plan_windows() {
        // 实测响应（2026-12-18，本地 pro 档 key）的脱敏结构。
        let body = r#"{"code":200,"msg":"操作成功","data":{"limits":[
            {"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":60,"nextResetTime":1797603036365},
            {"type":"TOKENS_LIMIT","unit":6,"number":1,"percentage":21,"nextResetTime":1798160340968},
            {"type":"TIME_LIMIT","unit":5,"number":1,"usage":1000,"currentValue":24,"remaining":976,"percentage":2,"nextResetTime":1797818434983,"usageDetails":[{"modelCode":"search-prime","usage":24},{"modelCode":"web-reader","usage":0}]}],
            "level":"pro"},"success":true}"#;
        let text = render_quota_payload(&ProviderFlavor::Zhipu, body, "sk-test-key");
        assert!(text.contains("套餐档位：pro"), "{text}");
        assert!(
            text.contains("5 小时 Token 窗口：已用 60%（剩余 40%）"),
            "{text}"
        );
        assert!(
            text.contains("每周 Token 窗口：已用 21%（剩余 79%）"),
            "{text}"
        );
        assert!(
            text.contains("MCP 月度配额：已用 24/1000（剩余 976）"),
            "{text}"
        );
        assert!(text.contains("search-prime 24"), "{text}");
        assert!(text.contains("重置于"), "{text}");
    }

    #[test]
    fn renders_zhipu_failure_envelope() {
        let body = r#"{"success":false,"code":401,"msg":"未授权"}"#;
        let text = render_quota_payload(&ProviderFlavor::Zhipu, body, "sk-test-key");
        assert!(text.contains("接口返回失败"), "{text}");
        assert!(text.contains("未授权"), "{text}");
    }

    #[test]
    fn renders_moonshot_balance_from_official_shape() {
        let body = r#"{"code":0,"data":{"available_balance":49.58894,"voucher_balance":46.58893,"cash_balance":3.00001},"scode":"0x0","status":true}"#;
        let text = render_quota_payload(&ProviderFlavor::Moonshot, body, "sk-test-key");
        assert!(text.contains("可用余额 49.59"), "{text}");
        assert!(text.contains("代金券余额 46.59"), "{text}");
        assert!(text.contains("现金余额 3.00"), "{text}");
    }

    #[test]
    fn renders_moonshot_negative_cash_as_arrears() {
        let body = r#"{"code":0,"data":{"available_balance":1.0,"voucher_balance":1.0,"cash_balance":-0.5},"status":true}"#;
        let text = render_quota_payload(&ProviderFlavor::Moonshot, body, "sk-test-key");
        assert!(text.contains("欠费"), "{text}");
    }

    #[test]
    fn renders_qwen_rate_limit_quotas() {
        let body = r#"{"output":{"total":4,"quotas":[
            {"model":"qwen4-max","workspace_id":"ws1","model_limit":{"usage_limit":1000000,"usage_limit_field":"tokens","usage_limit_period":60,"request_limit":1200,"request_limit_period":60}},
            {"model":"qwen4-flash","model_limit":null,"workspace_limit":{"usage_limit":500000,"usage_limit_field":"tokens","usage_limit_period":60,"request_limit":600,"request_limit_period":60}},
            {"model":"qwen3-vl","model_limit":{"usage_limit":800000,"usage_limit_field":"tokens","request_limit":300}}]},
            "request_id":"x","code":""}"#;
        let text = render_quota_payload(&ProviderFlavor::Qwen, body, "sk-test-key");
        assert!(text.contains("非账户余额"), "{text}");
        assert!(
            text.contains("qwen4-max：模型级：用量上限 1000000 tokens/60s，请求上限 1200/60s"),
            "{text}"
        );
        // model_limit=null 时配额挂在 workspace_limit 下：不得误报「无配额明细」。
        assert!(
            text.contains("qwen4-flash：工作空间级：用量上限 500000 tokens/60s，请求上限 600/60s"),
            "{text}"
        );
        // dsh r2 P2-3：缺 period 时如实标注，不再输出无周期的孤立数字。
        assert!(
            text.contains(
                "qwen3-vl：模型级：用量上限 800000 tokens（周期未知），请求上限 300（周期未知）"
            ),
            "{text}"
        );
        assert!(text.contains("配额共 4 个模型，仅返回前 3 条"), "{text}");
        // sk- key 口径脚注（GitHub 调研定案）。
        assert!(text.contains("本工具凭 sk- key 不查询"), "{text}");
    }

    /// dsh r2 P2-2：千问显式失败信封（带 code/message）不再误报成「没有配额」。
    /// 走 render_body（生产管线：解析前整体脱敏）验证脱敏与失败判定。
    #[test]
    fn renders_qwen_failure_envelope() {
        let body = r#"{"code":"InvalidApiKey","message":"bad key sk-test-key","request_id":"x"}"#;
        let text = render_body(&ProviderFlavor::Qwen, body, "sk-test-key");
        assert!(text.contains("接口返回失败"), "{text}");
        assert!(!text.contains("sk-test-key"), "{text}");
        let body = r#"{"output":{"quotas":[]},"code":"NoQuota","message":"none"}"#;
        let text = render_body(&ProviderFlavor::Qwen, body, "sk-test-key");
        assert!(text.contains("接口返回失败：code=NoQuota"), "{text}");
    }

    #[test]
    fn error_summary_redacts_key_and_keeps_codes() {
        let summary = error_summary(
            401,
            r#"{"error":{"code":"invalid_api_key","message":"bad key sk-test-key"}}"#,
            "sk-test-key",
        );
        assert!(summary.contains("HTTP 401"), "{summary}");
        assert!(summary.contains("code=invalid_api_key"), "{summary}");
        assert!(!summary.contains("sk-test-key"), "{summary}");
        // 非 JSON 错误页：正文省略，只留状态码。
        let summary = error_summary(502, "<html>gateway</html>", "sk-test-key");
        assert_eq!(summary, "HTTP 502，错误正文已省略");
    }

    /// P0-1 回归：key 藏在 error.code 里也必须被脱敏。
    #[test]
    fn error_summary_redacts_key_hidden_in_code_field() {
        let summary = error_summary(
            403,
            r#"{"error":{"code":"sk-test-key leaked","message":"denied"}}"#,
            "sk-test-key",
        );
        assert!(!summary.contains("sk-test-key"), "{summary}");
        assert!(summary.contains("code=<redacted> leaked"), "{summary}");
    }

    /// 同一批调用里 provider 名过滤：未知名字报错并给出候选；已知名字只查该条。
    #[tokio::test]
    async fn execute_filters_by_provider_name() {
        let tool = ProviderQuotaTool::new(
            vec![target(ProviderFlavor::Hunyuan, "https://example.com/v1")],
            Vec::new(),
        );
        let unknown = tool.execute(serde_json::json!({"provider": "nope"})).await;
        assert!(unknown.is_error);
        assert!(unknown.content.contains("未配置 api_key 或不存在"));

        // 已知名字：混元不发网络请求，直接返回不支持说明。
        let known = tool.execute(serde_json::json!({"provider": "test"})).await;
        assert!(!known.is_error);
        assert!(known.content.contains("【test · m1】"));
        assert!(known.content.contains("无法查询"));
    }

    /// P2-1：非字符串 provider 入参显式报错（不静默降级成「查全部」）；空白串查全部。
    #[tokio::test]
    async fn execute_validates_provider_input_type() {
        let tool = ProviderQuotaTool::new(
            vec![target(ProviderFlavor::Hunyuan, "https://example.com/v1")],
            Vec::new(),
        );
        let non_string = tool
            .execute(serde_json::json!({"provider": {"a": 1}}))
            .await;
        assert!(non_string.is_error, "{}", non_string.content);
        assert!(non_string.content.contains("必须是字符串"));

        // 空白串等价于缺省：走全部（混元不支持 → 数据性说明，非工具错误）。
        let blank = tool.execute(serde_json::json!({"provider": "   "})).await;
        assert!(!blank.is_error);
        assert!(blank.content.contains("【test · m1】"));
    }

    /// bootstrap P1：装配失败条目如实呈现——全查带「装配失败」段、点查返回失败原因，
    /// 不再误导用户「先填 key」。
    #[tokio::test]
    async fn execute_surfaces_failed_targets() {
        let failed = FailedQuotaTarget {
            name: "broken".into(),
            reason: "provider 'broken' 缺少 model".into(),
        };
        let tool = ProviderQuotaTool::new(Vec::new(), vec![failed]);

        // 只有失败条目：全查不再是「请先填 api_key」，而是列明失败原因。
        let all = tool.execute(serde_json::json!({})).await;
        assert!(!all.is_error, "{}", all.content);
        assert!(all.content.contains("装配失败"), "{}", all.content);
        assert!(all.content.contains("broken：provider 'broken' 缺少 model"));
        assert!(!all.content.contains("请先在 rclaw.toml"));

        // 点查失败条目：报装配原因而非「未配置」。
        let single = tool
            .execute(serde_json::json!({"provider": "broken"}))
            .await;
        assert!(single.is_error);
        assert!(single.content.contains("启动装配失败"));
        assert!(single.content.contains("缺少 model"));

        // 全空：真正没有条目时才提示填 key。
        let empty = ProviderQuotaTool::new(Vec::new(), Vec::new());
        let none = empty.execute(serde_json::json!({})).await;
        assert!(none.content.contains("请先在 rclaw.toml"));
    }

    /// P0-2 回归：HTTP 200 信封里的 message 携带 key 也不得进入模型可见输出。
    #[tokio::test]
    async fn execute_redacts_key_in_success_envelope() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/monitor/usage/quota/limit"))
            // 同时验证鉴权头发送形态（P2-6：Bearer + 本条目 key）。
            .and(header("authorization", "Bearer sk-test-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"success":false,"code":403,"msg":"bad key sk-test-key"}"#),
            )
            .mount(&server)
            .await;

        let t = target(ProviderFlavor::Zhipu, &server.uri());
        let report = t.report().await.unwrap();
        assert!(report.contains("接口返回失败") && report.contains("<redacted>"));
        assert!(!report.contains("sk-test-key"));
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(!result.is_error);
        assert!(
            result.content.contains("接口返回失败"),
            "{}",
            result.content
        );
        assert!(
            !result.content.contains("sk-test-key"),
            "{}",
            result.content
        );
        assert!(result.content.contains("<redacted>"), "{}", result.content);
    }

    /// wiremock 端到端：智谱监控端点的成功响应渲染 + 401 错误路径脱敏。
    #[tokio::test]
    async fn execute_hits_mocked_zhipu_endpoint() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/monitor/usage/quota/limit"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"code":200,"msg":"操作成功","data":{"limits":[{"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":42,"nextResetTime":1797603036365}],"level":"pro"},"success":true}"#,
            ))
            .mount(&server)
            .await;

        let mut t = target(ProviderFlavor::Zhipu, &server.uri());
        t.name = "zhipu".into();
        t.model = "glm-5.3-flash".into();
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("【zhipu · glm-5.3-flash】"));
        assert!(
            result.content.contains("已用 42%（剩余 58%）"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn execute_reports_http_error_without_key_leak() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(401).set_body_string(
                r#"{"error":{"code":"authentication_error","message":"invalid key sk-test-key"}}"#,
            ))
            .mount(&server)
            .await;

        let mut t = target(ProviderFlavor::DeepSeek, &server.uri());
        t.name = "deepseek".into();
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(
            !result.is_error,
            "单家失败仍是数据，不应整体报错：{}",
            result.content
        );
        assert!(result.content.contains("HTTP 401"), "{}", result.content);
        assert!(result.content.contains("code=authentication_error"));
        assert!(
            !result.content.contains("sk-test-key"),
            "{}",
            result.content
        );
    }

    /// P2-6：响应体超过 64KB 上限时中止读取并如实报错。
    #[tokio::test]
    async fn execute_aborts_oversized_response() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(70_000)))
            .mount(&server)
            .await;

        let t = target(ProviderFlavor::DeepSeek, &server.uri());
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(!result.is_error);
        assert!(result.content.contains("响应体超过"), "{}", result.content);
    }

    /// P2-6：origin 派生必须丢弃 userinfo / query / fragment。
    #[test]
    fn origin_strips_userinfo_query_fragment() {
        assert_eq!(
            origin_of("https://user:pass@api.example.com/v1?x=1#frag").as_deref(),
            Some("https://api.example.com")
        );
    }

    /// P2-5：信封字段缺失但有数据时不误判失败。
    #[test]
    fn tolerant_renders_when_envelope_fields_missing() {
        // 智谱：success/code 都缺失但 limits 在 → 正常渲染。
        let body = r#"{"data":{"limits":[{"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":10}],"level":"pro"}}"#;
        let text = render_quota_payload(&ProviderFlavor::Zhipu, body, "sk-test-key");
        assert!(text.contains("5 小时 Token 窗口：已用 10%"), "{text}");

        // Moonshot：code 缺失但余额在 → 正常渲染。
        let body = r#"{"data":{"available_balance":9.5}}"#;
        let text = render_quota_payload(&ProviderFlavor::Moonshot, body, "sk-test-key");
        assert!(text.contains("可用余额 9.50"), "{text}");

        // DeepSeek：total_balance 缺失 → 跳过该条目并如实说明，不出「?」。
        let body = r#"{"is_available":true,"balance_infos":[{"currency":"CNY"}]}"#;
        let text = render_quota_payload(&ProviderFlavor::DeepSeek, body, "sk-test-key");
        assert!(text.contains("缺少 total_balance"), "{text}");
        assert!(!text.contains("总余额 ?"), "{text}");

        // Moonshot：data 为空且 code 显式非 0 → 失败信封带 code。
        let body = r#"{"code":401,"message":"unauthorized"}"#;
        let text = render_quota_payload(&ProviderFlavor::Moonshot, body, "sk-test-key");
        assert!(text.contains("code=401"), "{text}");
    }

    /// P2-3：汇总输出超长时截断并注明。
    #[test]
    fn cap_output_truncates_long_text() {
        let long = "a".repeat(MAX_OUTPUT_CHARS + 10);
        let capped = cap_output(long);
        assert!(capped.chars().count() <= MAX_OUTPUT_CHARS + 40);
        assert!(capped.contains("已截断"));
        // 不超长时原样返回。
        assert_eq!(cap_output("short".to_string()), "short");
    }

    /// dsh r2 P2-2：显式状态与数据并存时的优先级。
    #[test]
    fn explicit_status_takes_priority_over_data() {
        // Moonshot：code=0 但无余额字段 → 「成功但无数据」，不报失败。
        let body = r#"{"code":0,"data":{},"status":true}"#;
        let text = render_quota_payload(&ProviderFlavor::Moonshot, body, "sk-test-key");
        assert!(text.contains("成功，但响应不含余额字段"), "{text}");

        // Moonshot：code=401 且带数据 → 先报失败，数据标注「可能不可信」仍附上。
        let body = r#"{"code":401,"message":"denied","data":{"available_balance":5.0}}"#;
        let text = render_quota_payload(&ProviderFlavor::Moonshot, body, "sk-test-key");
        assert!(text.contains("接口返回失败：code=401"), "{text}");
        assert!(text.contains("可能不可信"), "{text}");
        assert!(text.contains("可用余额 5.00"), "{text}");

        // 智谱：success=false 且带 limits → 先报失败，数据标注后仍渲染。
        let body = r#"{"success":false,"code":500,"msg":"upstream","data":{"limits":[{"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":10}],"level":"pro"}}"#;
        let text = render_quota_payload(&ProviderFlavor::Zhipu, body, "sk-test-key");
        assert!(text.contains("接口返回失败：upstream"), "{text}");
        assert!(text.contains("可能不可信"), "{text}");
        assert!(text.contains("5 小时 Token 窗口：已用 10%"), "{text}");
    }

    /// dsh r2 P1-1 回归：key 出现在渲染器内被截断的 JSON 片段里（截断边界落在
    /// key 中段）也不得漏出片段——body 在解析前已整体脱敏，片段里只可能有
    /// `<redacted` 标记（可能被截断），不可能有 key 的任何前缀。
    #[test]
    fn key_inside_truncated_fragment_is_redacted() {
        // item 序列化后 key 恰好横跨 120 字符截断边界（22 字符头 + 88 个 x + key…）。
        let prefix = "x".repeat(88);
        let item = format!(
            r#"{{"model":"m","other":"{prefix}sk-test-key-tail-{}"}}"#,
            "y".repeat(40)
        );
        let body = format!(r#"{{"output":{{"quotas":[{item}]}}}}"#);
        // 走生产管线 render_body（解析前整体脱敏）。
        let text = render_body(&ProviderFlavor::Qwen, &body, "sk-test-key");
        assert!(!text.contains("sk-test"), "{text}");
        assert!(text.contains("<redacted"), "{text}");
    }

    /// dsh r2 P2-6：未知 provider 的超长入参名在错误分支同样受输出上限约束。
    #[tokio::test]
    async fn err_paths_are_capped() {
        let long_name = "p".repeat(5000);
        let tool = ProviderQuotaTool::new(Vec::new(), Vec::new());
        let result = tool
            .execute(serde_json::json!({"provider": long_name}))
            .await;
        assert!(result.is_error);
        assert!(
            result.content.chars().count() <= MAX_OUTPUT_CHARS + 60,
            "{}",
            result.content.chars().count()
        );
    }

    /// dsh r2 P2-1：千问分页流——第 1 页满页继续翻，第 2 页不满页停止，聚合渲染。
    #[tokio::test]
    async fn qwen_pagination_accumulates_pages() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let page_items = |start: usize, count: usize| -> String {
            (0..count)
                .map(|i| {
                    format!(
                        r#"{{"model":"m{}","model_limit":{{"usage_limit":{}}}}}"#,
                        start + i,
                        1000 + start + i
                    )
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        // 第 1 页：满页 50 条（触发继续翻页）；第 2 页：3 条 + total=53（触发停止）。
        Mock::given(method("GET"))
            .and(path("/api/v1/quotas"))
            .and(query_param("page_no", "1"))
            .and(query_param("page_size", QUOTA_PAGE_SIZE.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"{{"output":{{"quotas":[{}],"total":53}},"code":""}}"#,
                page_items(0, QUOTA_PAGE_SIZE)
            )))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/quotas"))
            .and(query_param("page_no", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"{{"output":{{"quotas":[{}],"total":53}},"code":""}}"#,
                page_items(50, 3)
            )))
            .mount(&server)
            .await;

        let t = target(ProviderFlavor::Qwen, &server.uri());
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(!result.is_error, "{}", result.content);
        // 聚合了 53 条：首页 m0 与次页 m52 都在（无配额明细字段 → 周期未知标注）。
        assert!(result
            .content
            .contains("m0：模型级：用量上限 1000 tokens（周期未知）"));
        assert!(result
            .content
            .contains("m52：模型级：用量上限 1052 tokens（周期未知）"));
        assert!(!result.content.contains("分页上限"), "{}", result.content);
    }

    /// dsh r2 P2-1：翻满 MAX_QUOTA_PAGES 页仍未见底时如实标注截断。
    #[tokio::test]
    async fn qwen_pagination_marks_page_cap() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        // 所有页都满页 → 翻满上限（MAX_QUOTA_PAGES 页 × QUOTA_PAGE_SIZE 条）后停止。
        let items: Vec<String> = (0..QUOTA_PAGE_SIZE)
            .map(|i| format!(r#"{{"model":"m{i}","model_limit":{{"usage_limit":1}}}}"#))
            .collect();
        let page = format!(
            r#"{{"output":{{"quotas":[{}],"total":9999}},"code":""}}"#,
            items.join(",")
        );
        Mock::given(method("GET"))
            .and(path("/api/v1/quotas"))
            .respond_with(ResponseTemplate::new(200).set_body_string(page))
            .mount(&server)
            .await;

        let t = target(ProviderFlavor::Qwen, &server.uri());
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("分页上限"), "{}", result.content);
    }

    /// dsh r3 P2-3：code 缺失/非数字但带 message 时不丢弃真实原因。
    #[test]
    fn renders_moonshot_message_without_numeric_code() {
        let body = r#"{"code":"Unauthorized","message":"bad key sk-test-key"}"#;
        let text = render_body(&ProviderFlavor::Moonshot, body, "sk-test-key");
        assert!(text.contains("code=Unauthorized"), "{text}");
        assert!(text.contains("bad key"), "{text}");
        assert!(!text.contains("sk-test-key"), "{text}");
    }

    /// dsh r3 P1-2：回环判定必须走 IpAddr——字符串前缀会放行 127.evil.com，
    /// 且 IPv6 host_str 带方括号。
    #[test]
    fn loopback_host_rejects_lookalike_domains() {
        assert!(!is_loopback_host("127.evil.com"));
        assert!(!is_loopback_host("127.0.0.1.example.com"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("[::1]"));
        assert!(is_loopback_host("localhost"));
        // 远端 http 域名被拒；回环 http 放行（origin 级判定）。
        assert_eq!(origin_of("http://127.evil.com/v1"), None);
        assert_eq!(
            origin_of("http://[::1]:8080/v1").as_deref(),
            Some("http://[::1]:8080")
        );
    }

    /// dsh r3 P1-1：千问 HTTP 200 失败信封经分页流不得被吞成「没有配额」。
    #[tokio::test]
    async fn qwen_pagination_surfaces_page_failure() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 第 1 页即失败信封：直接透传原始信封报失败。
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/quotas"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"code":"InvalidApiKey","message":"bad key sk-test-key"}"#),
            )
            .mount(&server)
            .await;
        let t = target(ProviderFlavor::Qwen, &server.uri());
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("接口返回失败"),
            "{}",
            result.content
        );
        assert!(
            !result.content.contains("没有返回任何模型的限流配额"),
            "{}",
            result.content
        );
        assert!(
            !result.content.contains("sk-test-key"),
            "{}",
            result.content
        );

        // 第 2 页失败：已取到的第 1 页数据仍展示，但带失败标注。
        let server2 = MockServer::start().await;
        let items: Vec<String> = (0..QUOTA_PAGE_SIZE)
            .map(|i| format!(r#"{{"model":"m{i}","model_limit":{{"usage_limit":1}}}}"#))
            .collect();
        let items = items.join(",");
        Mock::given(method("GET"))
            .and(path("/api/v1/quotas"))
            .and(wiremock::matchers::query_param("page_no", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"{{"output":{{"quotas":[{items}],"total":99}},"code":""}}"#
            )))
            .mount(&server2)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/quotas"))
            .and(wiremock::matchers::query_param("page_no", "2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"code":"InnerError","message":"page failed"}"#),
            )
            .mount(&server2)
            .await;
        let t = target(ProviderFlavor::Qwen, &server2.uri());
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("接口返回失败：code=InnerError"),
            "{}",
            result.content
        );
        assert!(result.content.contains("可能不可信"), "{}", result.content);
        assert!(result.content.contains("m0：模型级"), "{}", result.content);
    }

    /// dsh r3 P2-1：无 total 时翻满页帽也要给出「分页上限」标注。
    #[tokio::test]
    async fn qwen_pagination_marks_cap_without_total() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let items: Vec<String> = (0..QUOTA_PAGE_SIZE)
            .map(|i| format!(r#"{{"model":"m{i}","model_limit":{{"usage_limit":1}}}}"#))
            .collect();
        let page = format!(
            r#"{{"output":{{"quotas":[{}]}},"code":""}}"#,
            items.join(",")
        );
        Mock::given(method("GET"))
            .and(path("/api/v1/quotas"))
            .respond_with(ResponseTemplate::new(200).set_body_string(page))
            .mount(&server)
            .await;

        let t = target(ProviderFlavor::Qwen, &server.uri());
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("分页上限"), "{}", result.content);
    }

    /// dsh r3 P2-5：重定向不跟随（302 原样作为 HTTP 错误呈现）。
    #[tokio::test]
    async fn redirects_are_not_followed() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user/balance"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", "/elsewhere")
                    .set_body_string(""),
            )
            .mount(&server)
            .await;

        let t = target(ProviderFlavor::DeepSeek, &server.uri());
        let tool = ProviderQuotaTool::new(vec![t], Vec::new());
        let result = tool.execute(serde_json::json!({})).await;
        assert!(result.content.contains("HTTP 302"), "{}", result.content);
    }
}
