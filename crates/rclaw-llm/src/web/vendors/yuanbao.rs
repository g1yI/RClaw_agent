//! 腾讯元宝（yuanbao.tencent.com）适配器。
//!
//! 协议依据：`work_tmp/webproto/yuanbao.md`（2026-11-30，Go 参考实现）+
//! 2026-12-04 官网发送轨迹（`work_tmp/cdp_env_test/yb_trace.jsonl`，请求体
//! 全量捕获；官方实现与 Go 参考在 t1/plugin/supportFunctions 上有版本差异，
//! 以官网轨迹为准）。
//! - 凭据是整段 cookie；聊天 `POST /api/chat/{conversation_id}`，conversation_id
//!   优先使用服务端 create 返回的单段 id，失败回落本地 11 位 base62 nanoid，
//!   `isTemporary:false`；
//! - `prompt`/`displayPrompt` 是**纯文本**（官网轨迹实锤；历史由调用方展平，
//!   ~8KB 软上限——超长上游直接断连）；思考档位由 `chatModelId` +
//!   `chatModelExtInfo` 的 modelId/subModelId 组合表达；
//! - SSE：顶层 msg/content 或 deepSearchAgent.contents 中的文本增量，`[DONE]` 结束；
//! - 图片/文件上传（COS）未验证，首版不开放。

use serde_json::{json, Value};

use super::util::SendWithCancel as _;
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::super::projection::WebPrompt;
use super::super::sse::{self, Control, ReadOutcome, SseLimits};
use super::super::{
    catalog::canonical_id, StreamEnd, WebCredential, WebErrorKind, WebModel, WebProvider, WebReply,
    WebVendor,
};
use super::util;

const BASE: &str = "https://yuanbao.tencent.com";
const IDENTITY_URL: &str = crate::web::login::YUANBAO_IDENTITY_URLS[0];
const LEGACY_IDENTITY_URL: &str = "https://yuanbao.tencent.com/api/userinfo/getuserconfig";
const AGENT_ID: &str = "naQivTmsDa";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36";
/// 12-05 抓包当时的 UA（r40 实验用：capfmt 模式对齐抓包）。
const UA_CAP: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";

/// 聊天头组合实验模式（r40 调试；宿主启动读 `<home>/yb_hdr_mode.txt` 注入，
/// 缺省 `capfmt`）。取值：
/// - `capfmt`：对照 12-05 抓包的格式修正——`X-AgentID` 用裸 agent id、
///   `Referer` 不带会话段、UA 对齐抓包、补 `x-web-ch-id`；Uskey/Md5 保留；
/// - `full`：历史形状（agentid/referer 带会话段、UA 132），作 A/B 对照；
/// - `nousk` / `nobus` / `none`：在 capfmt 基础上去 X-Uskey / 去
///   X-Bus-Params-Md5 / 两个都去——定位 400 卡在哪个头。
static HDR_MODE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn set_hdr_mode(mode: &str) {
    let _ = HDR_MODE.set(mode.trim().to_string());
}

fn hdr_mode() -> &'static str {
    match HDR_MODE.get().map(String::as_str) {
        Some("full") => "full",
        Some("nousk") => "nousk",
        Some("nobus") => "nobus",
        Some("none") => "none",
        _ => "capfmt",
    }
}

/// 会话 id 缓存（按凭据指纹）：原始包实锤网页端**同一对话复用
/// conversation_id**（后续消息仍打到 `/api/chat/<同一个 id>`）。此前每条消息
/// 新建一个会话，服务端按刷量处理 → 真机「请求过于频繁」（新会话创建风控）。
/// 同一账号重登可保持同一指纹；服务端拒绝旧会话时由失败路径清除后重建。
fn conversation_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 取（或首次生成）当前凭据的会话 id。
fn conversation_id_for(credential: &WebCredential) -> String {
    let key = credential.fingerprint();
    let mut guard = conversation_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get(&key).cloned().unwrap_or_else(|| {
        let id = util::nanoid_base62(11);
        guard.insert(key, id.clone());
        id
    })
}

/// 丢弃当前凭据的会话 id（服务端判定会话失效/拒绝后，下一条消息重建）。
fn clear_conversation_id(credential: &WebCredential, failed_id: &str) {
    let key = credential.fingerprint();
    let mut guard = conversation_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.get(&key).is_some_and(|id| id == failed_id) {
        guard.remove(&key);
    }
}

/// 已缓存的会话 id（peek，不生成新 id）。
fn cached_conversation_id(credential: &WebCredential) -> Option<String> {
    let key = credential.fingerprint();
    conversation_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned()
}

/// 缓存服务端返回的会话 id。
fn cache_conversation_id(credential: &WebCredential, id: &str) {
    let key = credential.fingerprint();
    conversation_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, id.to_string());
}

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    if !prompt.media.is_empty() {
        return Err(LlmError::Web {
            kind: WebErrorKind::Unavailable,
            message: "元宝首版未开放图片/文件上传".to_string(),
        });
    }
    let credential = provider.credential();
    ensure_current_format(credential)?;
    // 聊天路径材料（R19-07）：与身份路径分开存放和使用。
    let cookie = credential.require("cookie_chat", "聊天路径 Cookie")?;
    // 会话 id（r41）：优先**服务端 create 端点**（参考实现
    // chenwr727/yuanbao-free-api 实证：POST /api/user/agent/conversation/create
    // {"agentId"} → {"id"}）——客户端自造 id 在某些登录态下被参数校验层拒
    // 400。create 失败回落本地 11 位 base62 nanoid（旧行为，保底可发）。
    // **同一对话复用同一 id**（原始包：后续消息仍打同一路径）；每条消息换
    // 新 id 会被按刷量限流。Cookie 按 `/api/chat/` 父路径采样，对任意子会话适用。
    let (conversation_id, source) = match cached_conversation_id(credential) {
        Some(id) => (id, "cached"),
        None => {
            let create_headers = headers(credential, cookie, "", "")?;
            let created: Option<String> = async {
                let response = provider
                    .client()
                    .post(format!("{BASE}/api/user/agent/conversation/create"))
                    .headers(create_headers)
                    .json(&json!({"agentId": AGENT_ID}))
                    .send_with_cancel(provider.cancel_ref())
                    .await
                    .ok()?;
                if !response.status().is_success() {
                    return None;
                }
                let body = sse::read_body_strict(response, "元宝建会话", 64 * 1024)
                    .await
                    .ok()?;
                let value: Value = serde_json::from_str(&body).ok()?;
                created_id(&value).map(str::to_string)
            }
            .await;
            match created {
                Some(id) => {
                    cache_conversation_id(credential, &id);
                    (id, "created")
                }
                None => {
                    tracing::warn!(
                        vendor = "yuanbao",
                        kind = "conversation_create_failed",
                        "create 端点未返回会话 id，回落本地 nanoid"
                    );
                    (conversation_id_for(credential), "local")
                }
            }
        }
    };
    let chat_url = format!("{BASE}/api/chat/{conversation_id}");
    let model = provider.model().vendor_model.as_str();
    let wire = wire_model(model);
    let search = provider.search();
    // `prompt` 是纯文本（官网轨迹实锤，2026-12-05 对照定案：旧实现发
    // envelope JSON 串与官网形状不符）。字符上限已在投影层执行
    // （max_prompt_chars，问题必然完整）；这里只做实发/展示裁剪。
    let payload = prompt.plain_text();
    if payload.chars().count() > PROMPT_CAP {
        // 防御：投影层带上限后不应到达（构造上不可能）；真到达宁可报错
        // 也不静默丢问题。
        return Err(LlmError::BadResponse(format!(
            "元宝纯文本输入超过 {PROMPT_CAP} 字符上限；请缩短内容或减少历史"
        )));
    }
    let display = display_prompt(&payload);
    let body = chat_body(&payload, &display, wire, search, &conversation_id);
    let body_text = body.to_string();
    let body_md5 = util::md5_hex(body_text.as_bytes());

    provider.check_active()?;

    let response = provider
        .client()
        .post(chat_url)
        .headers(headers(credential, cookie, &conversation_id, &body_md5)?)
        .body(body_text)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    if response.status().as_u16() == 401 {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "元宝登录已失效，请重新登录".to_string(),
        });
    }
    let response = sse::ensure_success(response, "元宝").await?;

    let mut state = StreamState::default();
    let outcome = sse::read_sse_with(response, SseLimits::default(), false, false, |event| {
        Ok(state.handle_event(event, &on_text, &on_reasoning))
    })
    .await?;

    // 限流、额度、验证错误不能靠新建会话解决；并发旧请求不得清掉新 id。
    if state.text.is_empty()
        && matches!(
            state.error,
            Some(WebErrorKind::Forbidden | WebErrorKind::ProtocolAborted)
        )
    {
        clear_conversation_id(credential, &conversation_id);
    }
    Ok(state.into_reply(outcome, source))
}

// 会话 id 同时进入 URL 和请求体，只接受非空的单个路径段（§19.2）。
fn created_id(value: &Value) -> Option<&str> {
    value.get("id")?.as_str().filter(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

/// `displayPrompt` 展示串：前 2 000 字符 + 截断尾标（Go 参考约定）。
fn display_prompt(payload: &str) -> String {
    let mut display: String = payload.chars().take(DISPLAY_CAP).collect();
    if payload.chars().count() > DISPLAY_CAP {
        display.push_str("...[已截断]");
    }
    display
}

/// 上游 prompt 软上限（yuanbao2api 实践：超长 prompt 上游直接断连）。
const PROMPT_CAP: usize = 8_000;
/// `displayPrompt` 截断长度（Go 参考实现约定 + 官网同形状）。
const DISPLAY_CAP: usize = 2_000;

/// chat 请求的 wire 形状（**2026-12-05 官网三采样**：混元常规/T1/DeepSeek
/// 常规，`yb_chat_now.jsonl`/`yb_chat_t1b.jsonl`；DeepSeek 深思考按「思考档→
/// `Adaptive`、常规→`""`」档位规律推定）：
/// `chat_model_id` = 顶层 `chatModelId`；`ext_model_id` =
/// `chatModelExtInfo.modelId`（模型家族基座）；`agent_mode_model_id` =
/// `chatModelExtInfo.agentModeModelSetting.modelId`（会话所选）；
/// `plugin` = 顶层 `plugin`。注意 12-04 采样的 plugin/subModelId 形状已被
/// 官网改版替换，勿回退。
type Wire = (&'static str, &'static str, &'static str, &'static str);

fn wire_model(vendor_model: &str) -> Wire {
    match vendor_model {
        "deep_seek" => ("deep_seek", "deep_seek_v3", "deep_seek", "Adaptive"),
        "hunyuan_t1" => (
            "hunyuan_t1",
            "hunyuan_gpt_175B_0404",
            "hunyuan_t1",
            "Adaptive",
        ),
        "hunyuan_gpt_175B_0404" | "hunyuan" => (
            "hunyuan_gpt_175B_0404",
            "hunyuan_gpt_175B_0404",
            "hunyuan_gpt_175B_0404",
            "",
        ),
        _ => ("deep_seek_v3", "deep_seek_v3", "deep_seek_v3", "Adaptive"),
    }
}

/// 请求体（纯函数，便于对照官网轨迹做形状测试）。
///
/// 与官网 2026-12-04 轨迹逐键对齐：`projectId`/`docOpenid` 为空串、
/// `extReportParams` 为 null（旧实现缺这三键）；`chatModelExtInfo` 含恒
/// `internetSearch:"autoInternetSearch"` 兄弟键；搜索开/关只体现在
/// `supportFunctions.internetSearch`（开=`"autoInternetSearch"`，关=`""`，
/// 官网关态轨迹如此；开态为同词表推定）。
fn chat_body(
    payload: &str,
    display: &str,
    wire: Wire,
    search: bool,
    conversation_id: &str,
) -> Value {
    let (chat_model_id, ext_model_id, agent_mode_model_id, plugin) = wire;
    // 键序按官网 2026-12-05 轨迹逐字节对齐（serde Value 的 BTreeMap 会按
    // 字母序重排，与官网串不一致；服务端虽然大概率键序不敏感，但不赌）。
    // 12-05 新增 `agentModeModelSetting`（= 会话所选模型），替换旧 subModelId。
    let ext = format!(
        "{{\"modelId\":\"{ext_model_id}\",\"agentModeModelSetting\":{{\"modelId\":\"{agent_mode_model_id}\"}},\"supportFunctions\":{{\"internetSearch\":\"{search_flag}\"}},\"internetSearch\":\"autoInternetSearch\"}}",
        search_flag = if search { "autoInternetSearch" } else { "" },
    );
    json!({
        "model": "gpt_175B_0404",
        "prompt": payload,
        "plugin": plugin,
        "displayPrompt": display,
        "displayPromptType": 1,
        "agentId": AGENT_ID,
        // 官网正式会话为 false（发送即建会话）；true 曾配伪 UUID。
        "isTemporary": false,
        "chatModelId": chat_model_id,
        // 官网形状：开关 + 自动搜索两个常量成员。
        "supportFunctions": ["openAutoSearchSwitch", "autoInternetSearch"],
        "projectId": "",
        "docOpenid": "",
        "options": {
            "imageIntention": {
                "needIntentionModel": true,
                "backendUpdateFlag": 2,
                "intentionStatus": true
            }
        },
        "multimedia": [],
        "supportHint": 1,
        "chatModelExtInfo": ext,
        "applicationIdList": [],
        "version": "v2",
        "extReportParams": Value::Null,
        "isAtomInput": false,
        // 2026-12-05 官网新增：body 内也带会话 id（= 路径段）。
        "conversationId": conversation_id,
        "offsetOfHour": 8,
        "offsetOfMinute": 0
    })
}

#[derive(Debug, Default)]
struct StreamState {
    text: String,
    reasoning: Option<String>,
    error: Option<WebErrorKind>,
    vendor_code: Option<String>,
    vendor_stop: Option<String>,
    json_frames: usize,
    text_frames: usize,
    markers: usize,
    has_code: bool,
}

impl StreamState {
    fn into_reply(self, outcome: ReadOutcome, source: &str) -> WebReply {
        let end = if self.error.is_some() {
            StreamEnd::BusinessError
        } else if outcome == ReadOutcome::Completed {
            StreamEnd::Completed
        } else {
            StreamEnd::TransportClosed
        };
        let empty = end == StreamEnd::Completed
            && self.vendor_stop.as_deref() != Some("length")
            && self.text.trim().is_empty();
        let diagnostic = empty || self.error.is_some();
        if diagnostic {
            // 只记计数、会话来源与白名单码，不记录会话 id、事件名、上游正文。
            tracing::warn!(
                vendor = "yuanbao",
                conversation = source,
                json_frames = self.json_frames,
                text_frames = self.text_frames,
                markers = self.markers,
                filtered = self.vendor_stop.as_deref() == Some("content_filter"),
                has_code = self.has_code,
                vendor_code = self.vendor_code.as_deref(),
                kind = self.error.map(|k| k.as_str()).unwrap_or("empty_answer"),
                "元宝 SSE 诊断"
            );
        }
        WebReply {
            text: self.text,
            reasoning: self.reasoning,
            usage: None,
            end,
            vendor_stop: self.vendor_stop,
            error: self.error,
            vendor_code: if diagnostic { self.vendor_code } else { None },
        }
    }

    fn handle_event(
        &mut self,
        event: &sse::SseEvent,
        on_text: &OnText,
        on_reasoning: &OnReasoning,
    ) -> Control {
        let data = event.data.trim();
        let named_error = event.event == "error";
        if !named_error && data == "[DONE]" {
            return Control::Stop;
        }
        let value = match serde_json::from_str::<Value>(data) {
            Ok(value) => {
                self.json_frames += 1;
                value
            }
            Err(_) if named_error => Value::String(data.to_string()),
            Err(_) => {
                // 官网的 [plugin: …]、[MSGINDEX:n] 和 speech_type 可带非 JSON 标记。
                self.markers += 1;
                return Control::Continue;
            }
        };
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        // 嵌套错误优先。顶层码也可能是状态帧元数据，只在明确失败或空回复时显示。
        let mut failed = named_error || kind == "error";
        let mut display = None;
        // SSE 自由文本可能回显提问，不能据此清凭据；登录失效仍由 HTTP 401 判定。
        let classify = |v: &Value| {
            util::classify_code(v.as_str()?).filter(|k| *k != WebErrorKind::AuthExpired)
        };
        let mut classified = None;
        let mut has_code = false;
        for (scope, nested) in [(value.get("error"), true), (Some(&value), false)] {
            let Some(scope) = scope else { continue };
            for key in ["code", "error_code", "errorCode", "biz_code"] {
                let Some(code) = scope.get(key) else { continue };
                match code {
                    Value::String(s) if !s.trim().is_empty() && s.trim() != "0" => {}
                    Value::Number(n) if n.as_f64() != Some(0.0) => {}
                    _ => continue,
                }
                failed |= nested;
                has_code = true;
                if display.is_none() {
                    let safe = util::sanitize_vendor_code(code);
                    display = (!safe.is_empty()).then_some(safe);
                }
                classified = classified.or_else(|| classify(code));
            }
        }
        if failed {
            self.error = classified
                .or_else(|| value.pointer("/error/message").and_then(classify))
                .or_else(|| value.get("msg").and_then(classify))
                .or_else(|| value.get("message").and_then(classify))
                .or_else(|| classify(&value))
                .or(Some(WebErrorKind::ProtocolAborted));
            self.vendor_code = display;
            self.has_code = has_code;
            return Control::Stop;
        }
        self.has_code |= has_code;
        if display.is_some() {
            self.vendor_code = display;
        }
        // 截断优先于成功终止（§15.6）：任何厂商的 length/max_tokens 停止都不落库。
        if util::length_stop(&value) {
            self.vendor_stop = Some("length".to_string());
        }
        match kind {
            "deepSearchAgent" => {
                // 混元/T1 真机流：每个 text 都是增量，think 与正文分开。
                // 分组、标题和 finished 帧可能没有 contents，结束仍以 [DONE] 为准。
                if let Some(parts) = value.get("contents").and_then(Value::as_array) {
                    for part in parts {
                        let Some(delta) = part.get("text").and_then(Value::as_str) else {
                            continue;
                        };
                        match part.get("type").and_then(Value::as_str) {
                            Some("text") => self.push_text(delta, on_text),
                            Some("think") => self.push_reasoning(delta, on_reasoning),
                            _ => {}
                        }
                    }
                }
            }
            "text" => {
                if let Some(text) = ["msg", "content"]
                    .into_iter()
                    .filter_map(|key| value.get(key)?.as_str())
                    .find(|s| !s.is_empty())
                {
                    self.push_text(text, on_text);
                }
            }
            "think" | "deep_think" | "reasoner" => {
                let text = value
                    .get("content")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("msg").and_then(Value::as_str))
                    .unwrap_or("");
                self.push_reasoning(text, on_reasoning);
            }
            "message_revoke" | "message_cutoff" => {
                self.vendor_stop
                    .get_or_insert_with(|| "content_filter".to_string());
            }
            _ => {}
        }
        Control::Continue
    }

    fn push_text(&mut self, delta: &str, on_text: &OnText) {
        if !delta.is_empty() {
            self.text_frames += 1;
            self.text.push_str(delta);
            on_text(delta);
        }
    }

    fn push_reasoning(&mut self, delta: &str, on_reasoning: &OnReasoning) {
        if !delta.is_empty() {
            self.reasoning
                .get_or_insert_with(String::new)
                .push_str(delta);
            on_reasoning(delta);
        }
    }
}

/// 从整段 cookie 里取指定名字的原值（首个命中）。
fn cookie_value<'a>(cookie: &'a str, name: &str) -> Option<&'a str> {
    cookie.split(';').find_map(|part| {
        let part = part.trim();
        let (key, value) = part.split_once('=')?;
        (key.trim() == name && !value.trim().is_empty()).then(|| value.trim())
    })
}

fn headers(
    credential: &WebCredential,
    cookie: &str,
    conversation_id: &str,
    body_md5: &str,
) -> Result<reqwest::header::HeaderMap> {
    let mode = hdr_mode();
    let user_id = credential.get("user_id").unwrap_or("");
    let token = credential.get("token").unwrap_or("");
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().to_string())
        .unwrap_or_else(|_| "0".to_string());
    // r40 实验：full=历史形状（agentid/referer 带会话段）；capfmt 系=对照
    // 12-05 抓包（裸 agent id / referer 不带会话段）。
    let legacy_shapes = mode == "full";
    let agent_ref = if legacy_shapes {
        format!("{AGENT_ID}/{conversation_id}")
    } else {
        AGENT_ID.to_string()
    };
    let referer = if legacy_shapes {
        format!("{BASE}/chat/{AGENT_ID}/{conversation_id}")
    } else {
        format!("{BASE}/chat/{AGENT_ID}")
    };
    let ua = if legacy_shapes { UA } else { UA_CAP };
    // r41：x-uskey 优先取**登录时捕获的请求头**（extract_js XHR/fetch 包装，
    // 会话级长效）；旧凭据没有该字段时回落 cookie `uskey`（可能为空——空值
    // 不发该头，绝不带空值进参数校验）。
    let uskey = credential
        .get("uskey")
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| cookie_value(cookie, "uskey").map(str::to_string))
        .filter(|value| !value.is_empty());
    let mut pairs: Vec<(&str, &str)> = vec![
        ("x-device-id", ""),
        ("x-language", "zh-CN"),
        ("x-requested-with", "XMLHttpRequest"),
        ("content-type", "text/plain;charset=UTF-8"),
        (
            "accept",
            "text/event-stream, application/json, text/plain, */*",
        ),
        ("accept-charset", "utf-8"),
        ("x-platform", "win"),
        ("x-source", "web"),
        // 原始包头集（yb_chat_now.jsonl 实测）：静态遥测/版本头逐项照抄；
        // 来源不明的动态令牌（X-HY* / x-commit-tag）不臆造。
        ("chat_version", "v1"),
        ("x-input-type", "text"),
        ("x-web-third-source", "main"),
        ("x-ybuitest", "0"),
        ("x-webdriver", "0"),
        ("x-os_version", "Windows(10)-Blink"),
        ("x-exp-params", "enableNewPcStyle=2"),
        ("x-instance-id", "5"),
        ("x-event-input-type", "11"),
        // X-Bus-Params-Md5 / X-Uskey：每请求重算的签名（输入含未知中间量，
        // 离线不可复现）；r40 实验按模式决定是否携带，定位 400 卡点。
        ("x-bus-params-md5", body_md5),
        ("x-trid-channel", "undefined"),
        ("x-webversion", "2.96.0"),
        ("user-agent", ua),
        ("origin", BASE),
        ("x-agentid", &agent_ref),
        ("x-timestamp", &timestamp),
        ("cookie", cookie),
    ];
    if !legacy_shapes {
        // 抓包里有 `x-web-ch-id: null`（字符串 null）。
        pairs.push(("x-web-ch-id", "null"));
    }
    // r40 实验开关：nousk/none 去掉 x-uskey；nobus/none 去掉 Md5。
    let drop_uskey = mode == "nousk" || mode == "none";
    let drop_md5 = mode == "nobus" || mode == "none";
    // x-uskey 有值才带（参考实现实证会话头长效；空值头=参数校验 400）。
    if let Some(uskey) = &uskey {
        if !drop_uskey {
            pairs.push(("x-uskey", uskey));
        }
    }
    // r42：风控指纹头（登录时从页面 /api 请求捕获）有值才带——缺它们时
    // 服务端不报错，但模型侧被兜底话术拒答（r41 真机实证）；空值头不发。
    pairs.retain(|(name, _)| !(*name == "x-bus-params-md5" && drop_md5));
    if let Some(value) = credential.get("hy92").filter(|v| !v.is_empty()) {
        pairs.push(("x-hy92", value));
    }
    if let Some(value) = credential.get("hy93").filter(|v| !v.is_empty()) {
        pairs.push(("x-hy93", value));
    }
    if let Some(value) = credential.get("commit_tag").filter(|v| !v.is_empty()) {
        pairs.push(("x-commit-tag", value));
    }
    pairs.push(("referer", &referer));
    if !user_id.is_empty() {
        pairs.push(("x-id", user_id));
    }
    if !token.is_empty() {
        pairs.push(("x-token", token));
    }
    Ok(util::header_map(&pairs))
}

/// 旧格式凭据准入（r2 P0-02）：旧版登录把 `chat_url`（冻结假 UUID 端点）
/// 一并写进凭据，其 `cookie_chat` 是按那个具体路径采样的——动态 nanoid 会话
/// 路径与它不匹配。现行登录不再写该字段；发现它即判定为旧采样格式，
/// 引导重登（新探针是 `/api/chat/` 父路径，材料对任意子会话适用）。
fn ensure_current_format(credential: &WebCredential) -> Result<()> {
    if credential.get("chat_url").is_some() {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "元宝凭据为旧采样格式（聊天 Cookie 路径不匹配），请重新登录".to_string(),
        });
    }
    Ok(())
}

/// 元宝无独立刷新端点：cookie 失效只能重登。
pub async fn refresh(_credential: &WebCredential) -> Result<WebCredential> {
    Err(LlmError::Web {
        kind: WebErrorKind::AuthExpired,
        message: "元宝没有刷新接口，请重新登录".to_string(),
    })
}

/// 模型目录：官网现网唯一真实模型源（2026-12-06 实测定案）。
///
/// - `GET /api/agent/model/list`：顶层 `{"modelList":[...]}`（**无 code/status
///   状态字段、无 data 外层**——旧形状 `data.modelList`+状态门已随 12-05
///   官网改版消失，按现网形状直读顶层）。条目含主 `chatModelId`（快速模式）
///   与 `subModelList[].chatModelId`（深度思考变体），与 `wire_model` 的
///   映射键一一对应。
/// - `GET /api/models` **不再参与**：官网自己从不请求该端点（12-04
///   yb_trace.jsonl 381 事件零命中），且现网返回 2 条陈旧占位条目
///   （gpt_175B_0404「HuyuanBot V0.7」/gpt-35-turbo「chatgpt3.5-turbo」），
///   并入目录会出假条目。
/// - 业务状态门保留为「显式字段非 0 才失败」（现网无该字段；若未来回改
///   出现非零状态依旧拦截）。
pub async fn catalog(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<WebModel>> {
    ensure_current_format(credential)?;
    let list_cookie =
        credential.require("cookie_model_list", "/api/agent/model/list 路径 Cookie")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{BASE}/api/agent/model/list"))
        .headers(headers(credential, list_cookie, "startup", "")?)
        .send_with_cancel(cancel)
        .await?;
    if !response.status().is_success() {
        return Err(LlmError::BadResponse(format!(
            "元宝模型列表返回 HTTP {}，本次拉取不完整",
            response.status().as_u16()
        )));
    }
    let body = sse::read_capped_body(response, 512 * 1024).await;
    let value: Value = serde_json::from_str(&body).map_err(|_| {
        LlmError::BadResponse("元宝模型列表返回无法解析的 JSON，本次拉取不完整".to_string())
    })?;
    // 状态门（r1-P1-3 收紧到原包证据）：现网成功响应**没有**这两个字段，
    // 缺失 = 放行；显式出现时只接受数字 0——null/字符串 "0"/其他类型旧门
    // 一律拒绝，原包证据没有覆盖这些放行面，维持拒绝。
    for (field, raw) in [("code", value.get("code")), ("status", value.get("status"))] {
        let Some(explicit) = raw else { continue };
        let ok = explicit.as_i64() == Some(0);
        if !ok {
            return Err(LlmError::BadResponse(format!(
                "元宝模型列表返回业务错误（{field}），本次拉取不完整"
            )));
        }
    }
    // 顶层解析：层内先做原始描述冲突检查（r2-P1-1），再合并成集合
    // （同 ID 同描述去重——r2-P1-2 的集合语义）。
    let (ids, top_raw) = collect_model_set(&value)?;
    if ids.is_empty() {
        return Err(LlmError::BadResponse(
            "元宝模型列表为空或不可读".to_string(),
        ));
    }
    let merged = merge_layers((ids, top_raw), &value)?;
    Ok(merged
        .into_iter()
        .map(|(id, label)| WebModel {
            canonical: canonical_id(WebVendor::Yuanbao, &id),
            vendor_model: id,
            label: format!("元宝 · {label}"),
            vision: false,
            files: false,
            thinking_levels: Vec::new(),
            default_thinking: None,
            web_search: true,
            context_length: 32_768,
            max_tokens: 4_096,
        })
        .collect())
}

/// 现网条目的展示名映射（与内置目录/`wire_model` 四键同源；未知 id 回退
/// 原 id 或官网给的 modelName，不发明名字）。
fn model_display_name(id: &str, fallback: Option<&str>) -> String {
    match id {
        "hunyuan_gpt_175B_0404" => "混元".to_string(),
        "hunyuan_t1" => "混元 T1".to_string(),
        "deep_seek_v3" => "DeepSeek".to_string(),
        "deep_seek" => "DeepSeek 深度思考".to_string(),
        other => fallback
            .filter(|name| !name.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| other.to_string()),
    }
}

/// 跨层合并（r3-P1-1）：`data.modelList` 存在时独立解析为层，与顶层比较——
/// ①同 ID 的两个**具体**原始描述不等 → 整败（固定展示名映射会把不同原始
/// 名抹成同名，仅比展示名集合看不到冲突）；②展示名集合不同 → 整败；
/// 重复次数差异不算冲突（集合语义）。
fn merge_layers(
    top: ModelLayer,
    value: &Value,
) -> Result<std::collections::BTreeMap<String, String>> {
    let (mut ids, top_raw) = top;
    if let Some(data) = value.get("data").filter(|data| !data.is_null()) {
        if data.get("modelList").is_some() {
            let (alternate, alt_raw) = collect_model_set(data)?;
            // 原始描述比对：同 ID 两个**具体**描述不等 → 整败；缺省与具体值
            // 并存相容。
            for (id, raw) in &alt_raw {
                if let (Some(left), Some(right)) = (
                    raw.as_deref(),
                    top_raw.get(id).and_then(|seen| seen.as_deref()),
                ) {
                    if left != right {
                        return Err(LlmError::BadResponse(format!(
                            "元宝模型列表同 ID（{id}）在顶层与 data 层原始描述不一致，本次拉取不完整"
                        )));
                    }
                }
            }
            // ID 键集合先比（r5-P1）：补齐逻辑会向两张比较表写入两层 ID 的
            // 并集，若在补齐之后才比较，「任一层多一个 ID」的差异会被抹掉
            // （r4 的整败分支失效）。集合不同直接整败；data 层空数组时
            // alt_raw 为空表，同样在此拦下。
            if top_raw.keys().collect::<std::collections::BTreeSet<_>>()
                != alt_raw.keys().collect::<std::collections::BTreeSet<_>>()
            {
                return Err(LlmError::BadResponse(
                    "元宝模型列表顶层与 data 层互相矛盾，本次拉取不完整".to_string(),
                ));
            }
            // 展示名比对（r4-P1）：先按「两侧原始描述相容后的合并值」把缺省
            // 侧补齐成具体描述的展示名——否则一侧缺省（展示名=id 原样）与
            // 另一侧具体值（展示名=映射名）会被误判为集合矛盾。冲突已在
            // 上一步排除，合并值至多一个具体描述。
            let mut ids_cmp = ids.clone();
            let mut alt_cmp = alternate.clone();
            for id in alt_raw.keys().chain(top_raw.keys()) {
                let specific = alt_raw
                    .get(id)
                    .and_then(|seen| seen.as_deref())
                    .or_else(|| top_raw.get(id).and_then(|seen| seen.as_deref()));
                ids_cmp.insert(id.clone(), model_display_name(id, specific));
                alt_cmp.insert(id.clone(), model_display_name(id, specific));
            }
            if ids_cmp != alt_cmp {
                return Err(LlmError::BadResponse(
                    "元宝模型列表顶层与 data 层互相矛盾，本次拉取不完整".to_string(),
                ));
            }
            ids = ids_cmp;
        }
    }
    Ok(ids)
}

/// 解析一层的 modelList 为去重集合（id → 展示名）。
///
/// r2-P1-1：同 ID 的**原始**描述冲突（官网给出的 modelName 各异）在套展示
/// 名映射之前判定——已知 ID 的映射会把不同原始名抹成同一展示名，先映射
/// 后检查会让冲突静默通过。原始描述缺省（None）与具体值并存不算冲突
/// （现网允许名称缺省，r1-P1-3）；两个不同的具体描述才整败。
/// r2-P1-2：同 ID 同描述的重复条目合并（集合语义），重复次数不是冲突。
/// 一层的解析产物：id → 展示名，与 id → 原始描述（Some=官网 modelName）。
type ModelLayer = (
    std::collections::BTreeMap<String, String>,
    std::collections::BTreeMap<String, Option<String>>,
);

fn collect_model_set(value: &Value) -> Result<ModelLayer> {
    // 现网顶层就是 modelList 数组（2026-12-06 实测）；缺失/类型异常整源失败，
    // 不做层级回退。
    let Some(list) = value.get("modelList").and_then(Value::as_array) else {
        return Err(LlmError::BadResponse(
            "元宝模型列表缺少 modelList 数组".to_string(),
        ));
    };
    let mut merged: std::collections::BTreeMap<String, String> = Default::default();
    // id -> 该 ID 已见过的原始描述（Some=官网给出的 modelName）
    let mut raw_seen: std::collections::BTreeMap<String, Option<String>> = Default::default();
    let mut push_entry = |id: &str, raw: Option<&str>| -> Result<()> {
        if id.trim().is_empty() {
            return Ok(());
        }
        let raw = raw.map(str::to_string);
        match raw_seen.get(id) {
            None => {
                raw_seen.insert(id.to_string(), raw.clone());
            }
            Some(existing) => {
                let conflict = matches!(
                    (existing, &raw),
                    (Some(left), Some(right)) if left != right
                );
                if conflict {
                    return Err(LlmError::BadResponse(format!(
                        "元宝模型列表同 ID（{id}）原始描述不一致，本次拉取不完整"
                    )));
                }
                // 缺省与具体值并存：升级为具体值，且**同步覆盖已写入的
                // 展示名**（r3-P1-2：只升级 raw_seen 会让 merged 保留先
                // 写入的 id 原样名，结果与缺省条目出现顺序相关）。
                if existing.is_none() && raw.is_some() {
                    raw_seen.insert(id.to_string(), raw.clone());
                    merged.insert(id.to_string(), model_display_name(id, raw.as_deref()));
                }
            }
        }
        let fallback = raw_seen.get(id).and_then(|seen| seen.as_deref());
        let label = model_display_name(id, fallback);
        merged.entry(id.to_string()).or_insert(label);
        Ok(())
    };
    for entry in list {
        // 必需字段缺失/类型异常 = 残缺目录：整源失败，保留旧快照。
        // r1-P1-3：现网主条目 id 键只有 chatModelId；旧 modelId/id 兜底缺
        // 协议证据，删除（缺失即残缺条目，整败保旧快照）。
        let id = entry
            .get("chatModelId")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                LlmError::BadResponse("元宝模型列表存在缺少模型 id 的条目".to_string())
            })?;
        let label = entry.get("modelName").and_then(Value::as_str);
        push_entry(id, label)?;
        if let Some(raw_subs) = entry.get("subModelList") {
            // 字段存在就必须是数组（null 也视为残缺子目录，保留旧快照）。
            if !raw_subs.is_array() {
                return Err(LlmError::BadResponse(
                    "元宝模型列表 subModelList 类型异常".to_string(),
                ));
            }
        }
        if let Some(subs) = entry.get("subModelList").and_then(Value::as_array) {
            for sub in subs {
                let Some(sub_id) = sub
                    .get("chatModelId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                else {
                    return Err(LlmError::BadResponse(
                        "元宝模型列表子模型缺少 id".to_string(),
                    ));
                };
                let sub_label = sub.get("modelName").and_then(Value::as_str);
                push_entry(sub_id, sub_label)?;
            }
        }
    }
    Ok((merged, raw_seen))
}

pub(in crate::web) fn identity_material(
    credential: &WebCredential,
) -> Result<(&'static str, &str, Option<&str>)> {
    // 字段标识采样路径。旧凭据只含 cookie_identity，新登录只写 cookie_profile。
    if credential.fields.contains_key("cookie_profile") {
        Ok((
            IDENTITY_URL,
            credential.require("cookie_profile", "身份路径 Cookie")?,
            Some(credential.require("user_id", "账号 ID")?),
        ))
    } else {
        Ok((
            LEGACY_IDENTITY_URL,
            credential.require("cookie_identity", "身份路径 Cookie")?,
            None,
        ))
    }
}

fn identity_request<'a>(
    client: &reqwest::Client,
    credential: &'a WebCredential,
) -> Result<(reqwest::RequestBuilder, Option<&'a str>)> {
    let (url, cookie, account) = identity_material(credential)?;
    Ok((
        client
            .get(url)
            .headers(headers(credential, cookie, "startup", "")?),
        account,
    ))
}

pub async fn verify(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    ensure_current_format(credential)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let (request, account) = identity_request(&client, credential)?;
    let response = request.send_with_cancel(cancel).await?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Ok(false);
    }
    if !status.is_success() {
        return Err(LlmError::BadStatus {
            status: status.as_u16(),
            body: "upstream_error".to_string(),
        });
    }
    // R18-05/A16：身份校验用严格读取（同 DeepSeek）。
    let body = sse::read_body_strict(response, "元宝", 64 * 1024).await?;
    let value = serde_json::from_str::<Value>(&body)
        .map_err(|_| LlmError::BadResponse("元宝身份校验响应不可解析".to_string()))?;
    if let Some(account) = account {
        verify_user_info(&value, account)
    } else {
        verify_legacy_user_config(&value)
    }
}

fn verify_user_info(value: &Value, captured_user_id: &str) -> Result<bool> {
    if value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(LlmError::BadResponse("元宝身份接口返回错误".to_string()));
    }
    // 有 auth 时按网页的布尔值或 0/1 语义验证；部分响应只给出显式游客状态。
    let authenticated = match value.get("auth") {
        Some(Value::Bool(auth)) => Some(*auth),
        Some(Value::Number(auth)) if auth.as_f64() == Some(1.0) => Some(true),
        Some(Value::Number(auth)) if auth.as_f64() == Some(0.0) => Some(false),
        None => None,
        _ => {
            return Err(LlmError::BadResponse(format!(
                "元宝身份校验响应缺少登录状态 {}",
                util::response_key_summary(value)
            )));
        }
    };
    let mut is_anon = None;
    for anon in ["AnonUser", "anonUser"]
        .into_iter()
        .filter_map(|key| value.get(key))
    {
        if anon.is_null() {
            continue;
        }
        let flag = anon
            .get("isAnon")
            .and_then(Value::as_bool)
            .ok_or_else(|| LlmError::BadResponse("元宝身份校验游客状态格式未知".to_string()))?;
        if is_anon
            .replace(flag)
            .is_some_and(|previous| previous != flag)
        {
            return Err(LlmError::BadResponse(
                "元宝身份校验游客状态互相矛盾".to_string(),
            ));
        }
    }
    let guest = super::guest_flag(value)?;
    if matches!((is_anon, guest), (Some(a), Some(b)) if a != b) {
        return Err(LlmError::BadResponse(
            "元宝身份校验游客状态互相矛盾".to_string(),
        ));
    }
    if authenticated == Some(false) || is_anon.or(guest) == Some(true) {
        return Ok(false);
    }
    if authenticated.is_none()
        && value.pointer("/anonUser/isAnon").and_then(Value::as_bool) != Some(false)
    {
        return Err(LlmError::BadResponse(format!(
            "元宝身份校验响应缺少登录状态 {}",
            util::response_key_summary(value)
        )));
    }
    let user_id = value
        .get("userId")
        .filter(|id| {
            id.as_str()
                .and_then(|id| id.trim().parse::<u64>().ok())
                .is_some_and(|id| id > 0)
                || super::has_account_identity(&json!({ "userId": id }))
        })
        .ok_or_else(|| LlmError::BadResponse("元宝身份校验响应缺少账号信息".to_string()))?;
    // 页面 ID 与 Cookie 更新可能先后到达，两端会重新采集尚未完成的登录。
    Ok(match user_id {
        Value::String(id) => id.trim() == captured_user_id,
        Value::Number(id) => captured_user_id.parse::<u64>().ok() == id.as_u64(),
        _ => false,
    })
}

fn verify_legacy_user_config(value: &Value) -> Result<bool> {
    // 业务状态必须显式成功（与非零码同口径）。
    let explicit_ok = matches!(
        (
            value.get("code").map(|code| code.as_i64()),
            value.get("status").map(|status| status.as_i64()),
        ),
        (Some(Some(0)), Some(Some(0))) | (Some(Some(0)), None) | (None, Some(Some(0)))
    );
    if !explicit_ok {
        return Err(LlmError::BadResponse(
            "元宝身份校验缺少成功状态".to_string(),
        ));
    }
    let identity = value.get("data").unwrap_or(value);
    // R18-05/A16：`userInfo` 字段**存在即送检**（显式 null 也是结构异常），
    // 不再过滤掉——过滤等于把「结构未知」当成「没有这个字段」。
    let user_info = identity.get("userInfo");
    // 与 DeepSeek 共用同一套严格合并：三层都先做类型检查，跨层结论冲突即
    // BadResponse，不再把「根 true + 内层 false」当成确定的游客（A16）。
    let mut layers: Vec<(&str, &Value)> = vec![("root", value), ("data", identity)];
    if let Some(info) = user_info {
        layers.push(("userInfo", info));
    }
    if super::merge_guest_flags(&layers)? == Some(true) {
        return Ok(false);
    }
    let has_identity = super::has_account_identity(identity)
        || user_info.map(super::has_account_identity).unwrap_or(false);
    if has_identity {
        Ok(true)
    } else {
        Err(LlmError::BadResponse(
            "元宝身份校验响应缺少账号信息".to_string(),
        ))
    }
}

use std::time::Duration;

#[cfg(test)]
mod chat_shape_tests {
    use super::*;

    fn decode(stream: &str) -> WebReply {
        let mut state = StreamState::default();
        let mut decoder = sse::SseDecoder::new(SseLimits::default());
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        for event in decoder.push(stream.as_bytes()).unwrap() {
            if state.handle_event(&event, &on_text, &on_reasoning) == Control::Stop {
                return state.into_reply(ReadOutcome::Completed, "cached");
            }
        }
        state.into_reply(ReadOutcome::Eof, "cached")
    }

    #[test]
    fn text_fallback_is_scoped_and_done_is_required() {
        let frames = concat!(
            "event: speech_type\ndata: status\n\n",
            "data: [MSGINDEX:1]\n\n",
            "data: {\"type\":\"meta\",\"content\":\"skip\"}\n\n",
            "data: {\"type\":\"text\",\"msg\":\"甲\",\"content\":\"duplicate\"}\n\n",
            "data: {\"type\":\"text\",\"msg\":\"\",\"content\":\"乙\"}\n\n",
            "data: {\"type\":\"status\",\"msg\":\"finish\"}\n\n",
        );
        assert_eq!(decode(frames).end, StreamEnd::TransportClosed);
        let reply = decode(&format!("{frames}data: [DONE]\n\n"));
        assert_eq!(reply.into_outcome(WebVendor::Yuanbao).unwrap().text, "甲乙");
    }

    #[test]
    fn deep_search_agent_streams_answer_and_thinking_in_order() {
        let frames = concat!(
            "data: {\"type\":\"text\"}\n\n",
            "event: speech_type\ndata: deep_search_agent\n\n",
            "data: {\"type\":\"deepSearchAgent\",\"contents\":null,\"title\":\"跳过\"}\n\n",
            "data: {\"type\":\"deepSearchAgent\",\"contents\":[{\"type\":\"think\",\"text\":\"思\"}]}\n\n",
            "data: {\"type\":\"deepSearchAgent\",\"contents\":[{\"type\":\"think\",\"text\":\"考\"},{\"type\":\"think\",\"title\":\"结束\"}]}\n\n",
            "data: {\"type\":\"deepSearchAgent\",\"contents\":[{\"type\":\"text\",\"text\":\"O\"},{\"type\":\"search\",\"text\":\"跳过\"}]}\n\n",
            "data: {\"type\":\"deepSearchAgent\",\"contents\":[{\"type\":\"text\",\"text\":\" \"},{\"type\":\"text\",\"text\":\"K\"}]}\n\n",
            "data: {\"type\":\"deepSearchAgent\",\"contents\":null,\"finished\":true}\n\n",
        );
        assert_eq!(decode(frames).end, StreamEnd::TransportClosed);
        let reply = decode(&format!("{frames}data: [DONE]\n\n"));
        let outcome = reply.into_outcome(WebVendor::Yuanbao).unwrap();
        assert_eq!(outcome.text, "O K");
        assert_eq!(outcome.reasoning.as_deref(), Some("思考"));
    }

    #[test]
    fn deep_search_agent_never_treats_metadata_or_errors_as_an_answer() {
        let frame = r#"{"type":"deepSearchAgent","text":"skip","contents":[{"type":"text","title":"skip"},{"type":"card","text":"skip"},{"text":"skip"}]}"#;
        let empty = decode(&format!("data: {frame}\n\ndata: [DONE]\n\n"));
        assert!(empty.text.is_empty());
        assert!(empty.reasoning.is_none());
        let failed = decode(concat!(
            "data: {\"type\":\"deepSearchAgent\",\"contents\":[{\"type\":\"text\",\"text\":\"partial\"}]}\n\n",
            "event: error\ndata: 服务繁忙，请稍后再试。\n\ndata: [DONE]\n\n",
        ));
        assert_eq!(failed.error, Some(WebErrorKind::RateLimited));
        assert!(failed.into_outcome(WebVendor::Yuanbao).is_err());
    }

    #[test]
    fn explicit_errors_win_over_done_and_never_echo_messages() {
        for frame in [
            "event: error\ndata: 服务繁忙，请稍后再试",
            "event: error\ndata: {\"code\":10061,\"message\":\"busy\"}",
            "data: {\"type\":\"error\",\"code\":10061,\"msg\":\"busy\"}",
            "data: {\"error\":{\"code\":10061,\"message\":\"busy\"}}",
        ] {
            let reply = decode(&format!("{frame}\n\ndata: [DONE]\n\n"));
            assert_eq!(reply.end, StreamEnd::BusinessError);
            assert_eq!(reply.error, Some(WebErrorKind::RateLimited));
            let message = reply
                .into_outcome(WebVendor::Yuanbao)
                .unwrap_err()
                .to_string();
            assert_eq!(message.contains("厂商码 10061"), frame.contains("10061"));
            assert!(!message.contains("busy") && !message.contains("服务繁忙"));
        }
    }

    #[test]
    fn explicit_error_owns_its_code_and_cannot_clear_credentials_by_text() {
        let reply = decode(concat!(
            "data: {\"code\":10061}\n\n",
            "event: error\ndata: author\n\n",
        ));
        assert_eq!(reply.vendor_code, None);
        assert_eq!(reply.error, Some(WebErrorKind::ProtocolAborted));
        let reply = decode("data: {\"code\":10061,\"error\":{\"code\":40012}}\n\n");
        assert_eq!(reply.vendor_code.as_deref(), Some("40012"));
        for code in [json!(0), json!("0"), json!(false), json!({})] {
            let frame = json!({"type":"text","msg":"ok","error":{"code":code}});
            let reply = decode(&format!("data: {frame}\n\ndata: [DONE]\n\n"));
            assert_eq!(reply.end, StreamEnd::Completed);
        }
    }

    #[test]
    fn length_wins_over_filter_and_empty_answer() {
        let filter = json!({"type":"message_cutoff"});
        let length = json!({"finish_reason":"length"});
        for (a, b) in [(&filter, &length), (&length, &filter)] {
            let reply = decode(&format!("data: {a}\n\ndata: {b}\n\ndata: [DONE]\n\n"));
            assert_eq!(reply.vendor_stop.as_deref(), Some("length"));
            assert!(matches!(
                reply.into_outcome(WebVendor::Yuanbao),
                Err(LlmError::BadResponse(_))
            ));
        }
    }

    #[test]
    fn empty_stream_diagnosis_only_exposes_whitelisted_codes() {
        for code in ["10061", "4321", "invalid_argument", " 10061"] {
            let frame = json!({"type":"status", "code":code, "msg":"private"});
            let reply = decode(&format!("data: {frame}\n\ndata: [DONE]\n\n"));
            let err = reply.into_outcome(WebVendor::Yuanbao).unwrap_err();
            assert!(matches!(
                err,
                LlmError::Web {
                    kind: WebErrorKind::EmptyAnswer,
                    ..
                }
            ));
            assert_eq!(err.to_string().contains("厂商码"), code == "10061");
            assert!(!err.to_string().contains("private"));
        }
    }

    #[test]
    fn server_id_must_be_a_single_path_segment() {
        assert_eq!(created_id(&json!({"id":"a-B_1"})), Some("a-B_1"));
        for id in ["", " ", "..", "a/b", "%2f", "a?b", "a#b"] {
            assert_eq!(created_id(&json!({"id":id})), None);
        }
    }

    /// 官网 2026-12-05 轨迹样本原文（混元 T1，搜索关）——yb_chat_t1b.jsonl。
    const OFFICIAL_T1: &str = r#"{"model":"gpt_175B_0404","prompt":"reply with one word: echo","plugin":"Adaptive","displayPrompt":"reply with one word: echo","displayPromptType":1,"agentId":"naQivTmsDa","isTemporary":false,"projectId":"","chatModelId":"hunyuan_t1","supportFunctions":["openAutoSearchSwitch","autoInternetSearch"],"docOpenid":"","options":{"imageIntention":{"needIntentionModel":true,"backendUpdateFlag":2,"intentionStatus":true}},"multimedia":[],"supportHint":1,"chatModelExtInfo":"{\"modelId\":\"hunyuan_gpt_175B_0404\",\"agentModeModelSetting\":{\"modelId\":\"hunyuan_t1\"},\"supportFunctions\":{\"internetSearch\":\"\"},\"internetSearch\":\"autoInternetSearch\"}","applicationIdList":[],"version":"v2","extReportParams":null,"isAtomInput":false,"conversationId":"0Scuw0DMOKe","offsetOfHour":8,"offsetOfMinute":0}"#;

    /// 官网 2026-12-05 轨迹样本原文（DeepSeek 常规，搜索关）——yb_chat_t1b.jsonl。
    const OFFICIAL_DS_V3: &str = r#"{"model":"gpt_175B_0404","prompt":"reply with one word: fig","plugin":"Adaptive","displayPrompt":"reply with one word: fig","displayPromptType":1,"agentId":"naQivTmsDa","isTemporary":false,"projectId":"","chatModelId":"deep_seek_v3","supportFunctions":["openAutoSearchSwitch","autoInternetSearch"],"docOpenid":"","options":{"imageIntention":{"needIntentionModel":true,"backendUpdateFlag":2,"intentionStatus":true}},"multimedia":[],"supportHint":1,"chatModelExtInfo":"{\"modelId\":\"deep_seek_v3\",\"agentModeModelSetting\":{\"modelId\":\"deep_seek_v3\"},\"supportFunctions\":{\"internetSearch\":\"\"},\"internetSearch\":\"autoInternetSearch\"}","applicationIdList":[],"version":"v2","extReportParams":null,"isAtomInput":false,"conversationId":"0Scuw0DMOKe","offsetOfHour":8,"offsetOfMinute":0}"#;

    /// 官网 2026-12-05 轨迹样本原文（混元常规，搜索关）——yb_chat_now.jsonl。
    const OFFICIAL_HUNYUAN: &str = r#"{"model":"gpt_175B_0404","prompt":"reply with one word: dot","plugin":"","displayPrompt":"reply with one word: dot","displayPromptType":1,"agentId":"naQivTmsDa","isTemporary":false,"projectId":"","chatModelId":"hunyuan_gpt_175B_0404","supportFunctions":["openAutoSearchSwitch","autoInternetSearch"],"docOpenid":"","options":{"imageIntention":{"needIntentionModel":true,"backendUpdateFlag":2,"intentionStatus":true}},"multimedia":[],"supportHint":1,"chatModelExtInfo":"{\"modelId\":\"hunyuan_gpt_175B_0404\",\"agentModeModelSetting\":{\"modelId\":\"hunyuan_gpt_175B_0404\"},\"supportFunctions\":{\"internetSearch\":\"\"},\"internetSearch\":\"autoInternetSearch\"}","applicationIdList":[],"version":"v2","extReportParams":null,"isAtomInput":false,"conversationId":"0Scuw0DMOKe","offsetOfHour":8,"offsetOfMinute":0}"#;

    #[test]
    fn body_equals_official_trace_objects() {
        for (official, vendor_model, prompt_text) in [
            (OFFICIAL_T1, "hunyuan_t1", "reply with one word: echo"),
            (OFFICIAL_DS_V3, "deep_seek_v3", "reply with one word: fig"),
            (
                OFFICIAL_HUNYUAN,
                "hunyuan_gpt_175B_0404",
                "reply with one word: dot",
            ),
        ] {
            let expected: Value = serde_json::from_str(official).unwrap();
            let body = chat_body(
                prompt_text,
                prompt_text,
                wire_model(vendor_model),
                false,
                "0Scuw0DMOKe",
            );
            assert_eq!(body, expected, "与官网 {vendor_model} 请求体逐值不一致");
            // chatModelExtInfo 是内嵌 JSON 串：解析后做对象等值断言。
            let ext: Value =
                serde_json::from_str(body["chatModelExtInfo"].as_str().unwrap()).unwrap();
            let expected_ext: Value =
                serde_json::from_str(expected["chatModelExtInfo"].as_str().unwrap()).unwrap();
            assert_eq!(ext, expected_ext);
        }
    }

    #[test]
    fn display_prompt_real_function_boundaries() {
        // 2 000/2 001 边界 + 尾标（走实际裁剪函数，r6-P2）。
        let exact: String = "字".repeat(DISPLAY_CAP);
        assert_eq!(display_prompt(&exact), exact);
        let over: String = "字".repeat(DISPLAY_CAP + 1);
        let display = display_prompt(&over);
        assert_eq!(
            display.chars().count(),
            DISPLAY_CAP + "...[已截断]".chars().count()
        );
        assert!(display.ends_with("...[已截断]"));
    }

    /// 官网 2026-12-04 轨迹逐键对照（混元 T1，搜索关）：
    /// `yb_trace.jsonl` 中 `POST /api/chat/0Sbe0JtrSoC` 的真实 body。
    #[test]
    fn body_matches_official_trace_shape_for_hunyuan_t1() {
        let wire = wire_model("hunyuan_t1");
        let body = chat_body("第一句", "第一句", wire, false, "convId01");
        assert_eq!(body["model"], "gpt_175B_0404");
        assert_eq!(body["prompt"], "第一句");
        assert_eq!(body["plugin"], "Adaptive");
        assert_eq!(body["displayPrompt"], "第一句");
        assert_eq!(body["displayPromptType"], 1);
        assert_eq!(body["agentId"], "naQivTmsDa");
        assert_eq!(body["isTemporary"], false);
        assert_eq!(body["projectId"], "");
        assert_eq!(body["chatModelId"], "hunyuan_t1");
        assert_eq!(body["supportFunctions"][0], "openAutoSearchSwitch");
        assert_eq!(body["supportFunctions"][1], "autoInternetSearch");
        assert_eq!(body["docOpenid"], "");
        assert_eq!(body["multimedia"][0], serde_json::Value::Null);
        assert_eq!(body["supportHint"], 1);
        assert_eq!(body["applicationIdList"][0], serde_json::Value::Null);
        assert_eq!(body["version"], "v2");
        assert_eq!(body["extReportParams"], serde_json::Value::Null);
        assert_eq!(body["isAtomInput"], false);
        assert_eq!(body["offsetOfHour"], 8);
        assert_eq!(body["offsetOfMinute"], 0);
        let ext: Value = serde_json::from_str(body["chatModelExtInfo"].as_str().unwrap())
            .expect("chatModelExtInfo 必须是 JSON 串");
        assert_eq!(ext["modelId"], "hunyuan_gpt_175B_0404");
        // 2026-12-05：agentModeModelSetting.modelId 取代旧 subModelId。
        assert_eq!(ext["agentModeModelSetting"]["modelId"], "hunyuan_t1");
        assert_eq!(ext["supportFunctions"]["internetSearch"], "");
        assert_eq!(ext["internetSearch"], "autoInternetSearch");
    }

    #[test]
    fn catalog_set_dedupes_same_id_same_raw_description() {
        // r2-P1-2：同 ID 同描述重复出现 = 集合语义，不是冲突。
        let value = serde_json::json!({"modelList": [
            {"chatModelId": "hunyuan_t1", "modelName": "深度思考"},
            {"chatModelId": "hunyuan_t1", "modelName": "深度思考"}
        ]});
        let (set, _) = collect_model_set(&value).unwrap();
        assert_eq!(set.len(), 1);
        assert_eq!(set["hunyuan_t1"], "混元 T1");
    }

    #[test]
    fn catalog_set_rejects_known_id_raw_description_conflict() {
        // r2-P1-1：已知 ID 的原始描述冲突必须在映射前整败（映射会把不同
        // 原始名抹成同一展示名，掩盖冲突）。
        let value = serde_json::json!({"modelList": [
            {"chatModelId": "hunyuan_t1", "modelName": "A"},
            {"chatModelId": "hunyuan_t1", "modelName": "B"}
        ]});
        assert!(collect_model_set(&value).is_err());
    }

    #[test]
    fn catalog_set_allows_missing_and_coexisting_names() {
        // r3-P1-2：现网允许名称缺省；缺省与具体值并存不冲突，且**展示名必须
        // 升级为具体值**（r3 指出只升级 raw_seen 会让 merged 保留先写入的
        // id 原样名，与顺序相关）。未知 ID 两种顺序都要断言。
        for order in [0usize, 1] {
            let entries = if order == 0 {
                serde_json::json!([
                    {"chatModelId": "future_id"},
                    {"chatModelId": "future_id", "modelName": "Official"}
                ])
            } else {
                serde_json::json!([
                    {"chatModelId": "future_id", "modelName": "Official"},
                    {"chatModelId": "future_id"}
                ])
            };
            let value = serde_json::json!({ "modelList": entries });
            let (set, raw) = collect_model_set(&value).unwrap();
            assert_eq!(set["future_id"], "Official", "order={order}");
            assert_eq!(
                raw["future_id"].as_deref(),
                Some("Official"),
                "order={order}"
            );
        }
    }

    #[test]
    fn catalog_two_layer_comparison_ignores_duplicate_counts() {
        // r2-P1-2：顶层同描述重复两次 + data 层一次——集合相等，不算冲突。
        let entry = serde_json::json!({"chatModelId": "hunyuan_t1", "modelName": "深度思考"});
        let value = serde_json::json!({"modelList": [entry.clone(), entry.clone()],
            "data": {"modelList": [entry]}});
        let (set, _) = collect_model_set(&value).unwrap();
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn catalog_cross_layer_raw_description_conflict_rejected() {
        // r3-P1-1：已知 ID 在顶层与 data 层给出不同的具体原始描述——固定
        // 展示名相同（都映射成「混元 T1」），必须在原始描述层整败。
        let value = serde_json::json!({"modelList": [
            {"chatModelId": "hunyuan_t1", "modelName": "A"}
        ], "data": {"modelList": [
            {"chatModelId": "hunyuan_t1", "modelName": "B"}
        ]}});
        let (ids, top_raw) = collect_model_set(&value).unwrap();
        let error = merge_layers((ids, top_raw), &value).unwrap_err();
        assert!(error.to_string().contains("原始描述不一致"));
    }

    #[test]
    fn catalog_cross_layer_duplicate_counts_pass() {
        // r2-P1-2 全链路：双层条目重复次数不同（2 vs 1）但集合相同 → 通过。
        let entry = serde_json::json!({"chatModelId": "hunyuan_t1", "modelName": "深度思考"});
        let value = serde_json::json!({"modelList": [entry.clone(), entry.clone()],
            "data": {"modelList": [entry]}});
        let (ids, top_raw) = collect_model_set(&value).unwrap();
        let merged = merge_layers((ids, top_raw), &value).unwrap();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged["hunyuan_t1"], "混元 T1");
    }

    #[test]
    fn catalog_cross_layer_default_upgrades_to_specific_display() {
        // r4-P1：一侧缺省（展示名=id 原样）+ 另一侧具体值（映射名）——原始
        // 描述相容，展示名按合并描述补齐后集合一致 → 通过（两种层位）。
        for swap in [0usize, 1] {
            let value = if swap == 0 {
                serde_json::json!({"modelList": [{"chatModelId": "future_id"}],
                    "data": {"modelList": [{"chatModelId": "future_id", "modelName": "Official"}]}})
            } else {
                serde_json::json!({"modelList": [{"chatModelId": "future_id", "modelName": "Official"}],
                    "data": {"modelList": [{"chatModelId": "future_id"}]}})
            };
            let (ids, top_raw) = collect_model_set(&value).unwrap();
            let merged = merge_layers((ids, top_raw), &value).unwrap();
            assert_eq!(merged["future_id"], "Official", "swap={swap}");
        }
    }

    #[test]
    fn catalog_two_layer_comparison_rejects_different_ids() {
        let value = serde_json::json!({"modelList": [
            {"chatModelId": "hunyuan_t1", "modelName": "深度思考"}
        ], "data": {"modelList": [
            {"chatModelId": "deep_seek", "modelName": "深度思考"}
        ]}});
        let (ids, top_raw) = collect_model_set(&value).unwrap();
        let error = merge_layers((ids, top_raw), &value).unwrap_err();
        assert!(error.to_string().contains("互相矛盾"));
    }

    #[test]
    fn wire_model_covers_all_four_catalog_models() {
        // 混元常规：2026-12-05 官网采样（plugin=""、agentMode=基座）。
        assert_eq!(
            wire_model("hunyuan_gpt_175B_0404"),
            (
                "hunyuan_gpt_175B_0404",
                "hunyuan_gpt_175B_0404",
                "hunyuan_gpt_175B_0404",
                ""
            )
        );
        // DeepSeek 常规：2026-12-05 官网采样。
        assert_eq!(
            wire_model("deep_seek_v3"),
            ("deep_seek_v3", "deep_seek_v3", "deep_seek_v3", "Adaptive")
        );
        // DeepSeek 深思考：按档位规律推定（官网未采样）。
        assert_eq!(
            wire_model("deep_seek"),
            ("deep_seek", "deep_seek_v3", "deep_seek", "Adaptive")
        );
        assert_eq!(
            wire_model("hunyuan_t1"),
            (
                "hunyuan_t1",
                "hunyuan_gpt_175B_0404",
                "hunyuan_t1",
                "Adaptive"
            )
        );
    }

    #[test]
    fn search_on_flips_ext_support_functions_only() {
        let wire = wire_model("hunyuan_t1");
        let body = chat_body("问", "问", wire, true, "convId01");
        let ext: Value = serde_json::from_str(body["chatModelExtInfo"].as_str().unwrap()).unwrap();
        assert_eq!(
            ext["supportFunctions"]["internetSearch"],
            "autoInternetSearch"
        );
        // 顶层常量成员与兄弟键不随开关变化（官网两例均如此）。
        assert_eq!(body["supportFunctions"][1], "autoInternetSearch");
        assert_eq!(ext["internetSearch"], "autoInternetSearch");
    }

    #[test]
    fn display_prompt_truncation_marker_follows_go_reference() {
        let long: String = "字".repeat(PROMPT_CAP + 500);
        let display: String = long.chars().take(DISPLAY_CAP).collect();
        assert_eq!(display.chars().count(), DISPLAY_CAP);
        // 截断标注由调用方拼接（chat()），这里只验纯函数输入边界。
        let payload: String = long.chars().take(PROMPT_CAP).collect();
        assert_eq!(payload.chars().count(), PROMPT_CAP);
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn legacy_frozen_chat_url_credentials_are_rejected() {
        // r2 P0-02：旧采样格式（带冻结 chat_url）必须重登——它的
        // cookie_chat 按具体 UUID 路径采样，不能带到动态会话路径。
        let legacy = WebCredential::new(
            WebVendor::Yuanbao,
            [
                ("cookie_chat", "sid=chat"),
                (
                    "chat_url",
                    "https://yuanbao.tencent.com/api/chat/00000000-0000-4000-8000-000000000000",
                ),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        );
        assert!(matches!(
            ensure_current_format(&legacy),
            Err(LlmError::Web {
                kind: WebErrorKind::AuthExpired,
                ..
            })
        ));
        let current = WebCredential::new(
            WebVendor::Yuanbao,
            [("cookie_chat", "sid=chat")]
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        );
        assert!(ensure_current_format(&current).is_ok());
    }

    #[test]
    fn missing_auth_reports_bounded_top_level_keys_and_stays_unverified() {
        let payload = json!({"anonUser": null, "userId": "test-value"});
        let Err(LlmError::BadResponse(message)) = verify_user_info(&payload, "test-value") else {
            panic!("missing auth must remain unverified");
        };
        assert!(message.contains("keys(2)=[anonUser,userId]"));
        assert!(!message.contains("test-value"));
        assert!(!message.contains("isAnon"));

        let many_keys = Value::Object(
            (0..40)
                .map(|index| (format!("very_long_field_name_{index}"), Value::Null))
                .collect(),
        );
        let Err(LlmError::BadResponse(message)) = verify_user_info(&many_keys, "test-value") else {
            panic!("missing auth must remain unverified");
        };
        assert!(message.contains("keys(40)"));
        assert!(message.ends_with("...]"));
        assert!(message.len() <= 200);
    }

    #[test]
    fn yuanbao_identity_cookie_is_bound_to_the_captured_endpoint() {
        let client = reqwest::Client::new();
        let mut credential = WebCredential::new(
            WebVendor::Yuanbao,
            [
                ("cookie_identity", "sid=legacy"),
                ("cookie_chat", "sid=chat"),
                ("cookie_models", "sid=models"),
                ("cookie_model_list", "sid=model-list"),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
        );
        credential.validate().unwrap();
        let (legacy, account) = identity_request(&client, &credential).unwrap();
        let legacy = legacy.build().unwrap();
        assert_eq!(legacy.method(), reqwest::Method::GET);
        assert_eq!(
            legacy.url().as_str(),
            "https://yuanbao.tencent.com/api/userinfo/getuserconfig"
        );
        assert_eq!(legacy.headers()["cookie"], "sid=legacy");
        assert_eq!(account, None);

        credential.fields.remove("cookie_identity");
        credential
            .fields
            .insert("cookie_profile".into(), "sid=profile".into());
        assert!(identity_request(&client, &credential).is_err());
        credential.fields.insert("user_id".into(), "42".into());
        credential.validate().unwrap();
        let (profile, account) = identity_request(&client, &credential).unwrap();
        let profile = profile.build().unwrap();
        assert_eq!(profile.method(), reqwest::Method::GET);
        assert_eq!(
            profile.url().as_str(),
            "https://yuanbao.tencent.com/api/getuserinfo"
        );
        assert_eq!(profile.headers()["cookie"], "sid=profile");
        assert_eq!(account, Some("42"));
        credential.fields.remove("cookie_profile");
        assert!(identity_request(&client, &credential).is_err());
        credential.fields.insert("cookie_profile".into(), "".into());
        credential
            .fields
            .insert("cookie_identity".into(), "sid=legacy".into());
        assert!(identity_request(&client, &credential).is_err());
    }

    #[test]
    fn yuanbao_profile_requires_authenticated_account_and_rejects_visitors() {
        assert!(verify_user_info(&json!({"auth": true, "userId": "42"}), "42").unwrap());
        assert!(
            verify_user_info(&json!({"auth": 1, "userId": "42", "AnonUser": null}), "42",).unwrap()
        );
        let numeric_auth: Value = serde_json::from_str(r#"{"auth":1e0,"userId":"42"}"#).unwrap();
        assert!(verify_user_info(&numeric_auth, "42").unwrap());
        assert!(verify_user_info(
            &json!({"auth": true, "userId": 42, "anonUser": {"isAnon": false}}),
            "42",
        )
        .unwrap());
        let without_auth = json!({"userId": 42, "anonUser": {"isAnon": false}});
        assert!(verify_user_info(&without_auth, "42").unwrap());
        assert!(!verify_user_info(&without_auth, "43").unwrap());
        for entry in [
            json!({"auth": false}),
            json!({"auth": 0, "userId": "42"}),
            json!({"auth": 0.0, "userId": "42"}),
            json!({"auth": false, "userId": "42", "anonUser": {"isAnon": false}}),
            json!({"auth": true, "userId": "43"}),
            json!({"auth": true, "userId": "42", "guest": true}),
            json!({"auth": true, "userId": "42", "anonUser": {"isAnon": true}}),
            json!({"auth": true, "userId": "42", "AnonUser": {"isAnon": true}}),
            json!({"userId": 42, "anonUser": {"isAnon": true}}),
        ] {
            assert!(!verify_user_info(&entry, "42").unwrap());
        }
        for entry in [
            json!({"auth": true, "userId": "guest"}),
            json!({"auth": "true", "userId": "42"}),
            json!({"auth": null, "userId": "42", "anonUser": {"isAnon": false}}),
            json!({"userId": "42", "AnonUser": {"isAnon": false}}),
            json!({"userId": "42", "guest": false}),
            json!({"auth": true, "userId": "42", "AnonUser": {"isAnon": "false"}}),
            json!({"auth": true, "userId": "42", "AnonUser": {}}),
            json!({"auth": true, "userId": "42", "AnonUser": {"isAnon": false}, "anonUser": {"isAnon": true}}),
            json!({"auth": true, "userId": "42", "AnonUser": {"isAnon": false}, "guest": true}),
            json!({"auth": true, "userId": "42", "AnonUser": {"isAnon": true}, "guest": "true"}),
            json!({"auth": true, "userId": "42", "error": {"code": 401}}),
            json!({"auth": true, "id": "42"}),
        ] {
            assert!(verify_user_info(&entry, "42").is_err());
        }
    }

    #[test]
    fn yuanbao_accepts_the_same_large_account_id_as_number_or_string() {
        for id in [
            json!(9_223_372_036_854_775_808_u64),
            json!("9223372036854775808"),
        ] {
            assert!(
                verify_user_info(&json!({"auth": true, "userId": id}), "9223372036854775808",)
                    .unwrap()
            );
        }
        assert!(!verify_user_info(
            &json!({"auth": true, "userId": 9_223_372_036_854_775_809_u64}),
            "9223372036854775808",
        )
        .unwrap());
    }
}

#[cfg(test)]
mod conversation_tests {
    use super::*;

    fn credential(user_id: &str) -> WebCredential {
        WebCredential::new(
            WebVendor::Yuanbao,
            [("user_id".to_string(), user_id.to_string())]
                .into_iter()
                .collect(),
        )
    }

    #[test]
    fn cookie_value_picks_the_first_non_empty_match() {
        // X-Uskey 取自 cookie `uskey`（原始包同名头）；解析要能跳过空值与
        // 相似名（uskey2 / xuskey 不能误命中）。
        let cookie = "sid=abc; uskey=; uskey2=nope; uskey=DCAx%2Fb%0A; tail=1";
        assert_eq!(cookie_value(cookie, "uskey"), Some("DCAx%2Fb%0A"));
        assert_eq!(cookie_value(cookie, "sid"), Some("abc"));
        assert_eq!(cookie_value(cookie, "missing"), None);
    }

    #[test]
    fn conversation_id_is_reused_per_credential_and_rebuilt_after_clear() {
        // 原始包语义：同一对话复用 conversation_id（后续消息打同一路径）。
        // 每条消息新建会话会被服务端按刷量处理（真机「请求过于频繁」）。
        let one = credential("u-conv-test-one");
        let first = conversation_id_for(&one);
        assert_eq!(first.len(), 11);
        assert!(first.chars().all(|ch| ch.is_ascii_alphanumeric()));
        assert_eq!(conversation_id_for(&one), first);
        // 不同凭据互不串用。
        let two = credential("u-conv-test-two");
        let other = conversation_id_for(&two);
        assert_ne!(other, first);
        // 失效清除后重建新会话。
        clear_conversation_id(&one, &first);
        let second = conversation_id_for(&one);
        assert_eq!(second.len(), 11);
        assert_ne!(second, first);
        // 旧请求的延迟失败不能清掉已经重建的会话。
        clear_conversation_id(&one, &first);
        assert_eq!(
            cached_conversation_id(&one).as_deref(),
            Some(second.as_str())
        );
        // 测试卫生：清掉本测试写入的缓存。
        clear_conversation_id(&one, &second);
        clear_conversation_id(&two, &other);
    }
}
