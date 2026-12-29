//! 小米 MiMo（mimo.mi.com/studio）适配器。
//!
//! 协议依据：`work_tmp/webproto/mimo.md`（2026-11-30）。
//! - Studio 使用 mimo-mi-st_serviceToken、userId 和 mimo-mi-st_ph。
//!   POST 查询参数与 ph Cookie 同名，值去掉包裹引号后编码；
//! - 聊天 `POST /open-apis/react/chat`，msgId/conversationId 为 32 位 hex；
//! - 单一 `query` 字段承载纯文本；
//! - SSE：`event: message/finish/error/usage/dialogId`，`[DONE]` 结束；
//! - 图片：genUploadInfo → PUT → parse → multiMedias。
//!
//! 2026-12-09 官网实测：站点已整体迁到 `mimo.mi.com`（原 `aistudio.xiaomimimo.com`
//! 全部端点 302 到 `mimo.mi.com/studio/open-apis/*`；reqwest 跨 host 重定向会剥
//! Cookie 头，跟着重定向走凭据必丢）——BASE 直接钉到新域的 `/studio` 前缀，
//! 五处端点（react/chat、genUploadInfo、parse、bot/config、user/mi/get）路径不变。

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::util::SendWithCancel as _;
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::super::login::{MIMO_CHAT_URLS, MIMO_PH_COOKIE};
use super::super::projection::{WebMedia, WebPrompt};
use super::super::sse::{self, Control, SseLimits};
use super::super::{
    catalog::canonical_id, StreamEnd, WebCredential, WebErrorKind, WebModel, WebProvider, WebReply,
    WebVendor,
};
use super::util;

const BASE: &str = "https://mimo.mi.com/studio";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    let credential = provider.credential();
    let ph = ph_query(credential)?;

    let mut multi_medias = Vec::new();
    if !prompt.media.is_empty() {
        if !provider.model().vision && !provider.model().files {
            return Err(LlmError::Web {
                kind: WebErrorKind::Unavailable,
                message: format!("MiMo 模型 {} 不支持图片", provider.model().vendor_model),
            });
        }
        for media in &prompt.media {
            multi_medias.push(upload(provider, media).await?);
        }
    }

    // 2026-12-05 官网实测（react/chat 200）：body 只有 6 键，query 是**纯文本
    // 原文**（JSON 信封会被模型当字面文本）；modelConfig 只带
    // webSearchStatus/model（官网不发 enableThinking/reasoning_effort，是否思考
    // 由服务端模型自定，reasoningContent 照常分帧）。
    let model_config = json!({
        "webSearchStatus": if provider.search() { "enabled" } else { "disabled" },
        "model": provider.model().vendor_model,
    });

    let body = json!({
        "msgId": util::uuid_simple(),
        "conversationId": util::uuid_simple(),
        "query": prompt.plain_text(),
        "isEditedQuery": false,
        "modelConfig": model_config,
        "multiMedias": multi_medias
    });

    provider.check_active()?;

    let response = provider
        .client()
        .post(format!("{}?{ph}", MIMO_CHAT_URLS[0]))
        .headers(headers(credential, "cookie_chat")?)
        .json(&body)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    if response.status().as_u16() == 401 {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "MiMo 登录已失效，请重新登录".to_string(),
        });
    }
    let response = sse::ensure_success(response, "MiMo").await?;

    let mut state = StreamState::default();
    sse::read_sse_with(response, SseLimits::default(), false, false, |event| {
        handle_event(
            &mut state,
            event.event.as_str(),
            event.data.trim(),
            &on_text,
            &on_reasoning,
        )
    })
    .await?;

    let end = end_state(&state);
    Ok(WebReply {
        text: state.text,
        reasoning: state.reasoning,
        usage: state.usage,
        end,
        vendor_stop: state.vendor_stop,
        error: state.error,
        vendor_code: None,
    })
}

/// 单帧归约：`[DONE]` 只是传输分隔符，业务完成只认 `event: finish`。
fn handle_event(
    state: &mut StreamState,
    event: &str,
    data: &str,
    on_text: &OnText,
    on_reasoning: &OnReasoning,
) -> Result<Control> {
    if data == "[DONE]" {
        return Ok(Control::Stop);
    }
    // dialogId、quota_alert 等只是提示，数据不一定是 JSON。
    // 额度不足由 error 帧报告，提醒本身不能使完整回答失败。
    if data.is_empty()
        || !matches!(
            event,
            "message" | "" | "finish" | "error" | "usage" | "sensitive_query" | "sensitive_title"
        )
    {
        return Ok(Control::Continue);
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        state.business_error = true;
        state.error.get_or_insert(WebErrorKind::ProtocolAborted);
        return Ok(Control::Continue);
    };
    // Studio 也会在 message 帧内用 messageType 标识错误和提示。
    let event = match (event, value.get("messageType").and_then(Value::as_str)) {
        (
            "message" | "",
            Some(
                kind @ ("error" | "sensitive_query" | "sensitive_title" | "quota_alert"
                | "tip_ratio" | "tip_truncate"),
            ),
        ) => kind,
        _ => event,
    };
    state.apply(event, &value, on_text, on_reasoning);
    Ok(Control::Continue)
}

fn end_state(state: &StreamState) -> StreamEnd {
    if state.business_error {
        StreamEnd::BusinessError
    } else if state.done {
        StreamEnd::Completed
    } else {
        StreamEnd::TransportClosed
    }
}

#[derive(Debug, Default)]
struct StreamState {
    text: String,
    reasoning: Option<String>,
    done: bool,
    business_error: bool,
    error: Option<WebErrorKind>,
    vendor_stop: Option<String>,
    usage: Option<rclaw_core::TokenUsage>,
}

impl StreamState {
    fn apply(&mut self, event: &str, value: &Value, on_text: &OnText, on_reasoning: &OnReasoning) {
        // 截断优先于成功终止（§15.6）：任何厂商的 length/max_tokens 停止都不落库。
        if self.vendor_stop.is_none() && util::length_stop(value) {
            self.vendor_stop = Some("length".to_string());
        }
        match event {
            "finish" => {
                self.done = true;
            }
            "error" => {
                self.business_error = true;
                let content = value.get("content").and_then(Value::as_str).unwrap_or("");
                self.error = Some(util::classify_code(content).unwrap_or(WebErrorKind::Forbidden));
            }
            "sensitive_query" | "sensitive_title"
                // 截断原因保留最高优先级：已记录的 length 不被过滤事件覆盖。
                if self.vendor_stop.is_none() => {
                    self.vendor_stop = Some("content_filter".to_string());
                }
            "usage" => {
                let prompt_tokens = value
                    .get("promptTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let completion_tokens = value
                    .get("completionTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.usage = Some(rclaw_core::TokenUsage {
                    prompt_tokens,
                    completion_tokens,
                    total_tokens: prompt_tokens + completion_tokens,
                    ..Default::default()
                });
            }
            "message" | "" if !self.done => {
                // Studio 每帧只取一种增量，工具和思考帧内的 content 不是正文。
                if ["toolCalls", "responses"].iter().any(|key| {
                    value
                        .get(*key)
                        .and_then(Value::as_array)
                        .is_some_and(|items| !items.is_empty())
                }) {
                    return;
                }
                if let Some(content) = value.get("reasoningContent").and_then(Value::as_str) {
                    if !content.is_empty() {
                        self.reasoning
                            .get_or_insert_with(String::new)
                            .push_str(content);
                        on_reasoning(content);
                        return;
                    }
                }
                if let Some(content) = value.get("content").and_then(Value::as_str) {
                    if !content.is_empty() {
                        self.text.push_str(content);
                        on_text(content);
                    }
                }
            }
            _ => {}
        }
    }
}

/// 对齐 Studio 的 decodeURIComponent → 去引号 → URLSearchParams，保留字面加号。
pub(crate) fn encoded_ph(raw: &str) -> Option<String> {
    let decoded = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .ok()?;
    let ph = util::strip_wrap_quotes(&decoded).trim();
    (!ph.is_empty()).then(|| util::form_encode(ph))
}

/// 与 Studio 一样，POST 使用与 Cookie 同名的 ph 参数。旧凭据保留原服务名。
fn ph_query(credential: &WebCredential) -> Result<String> {
    let header = credential.get("cookie_chat").unwrap_or_default();
    for key in [MIMO_PH_COOKIE, "xiaomichatbot_ph"] {
        // 同名时以聊天路径为准，显式空值不能回退到身份路径的旧值。
        let raw = header
            .split(';')
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(name, _)| name.trim() == key)
            .map(|(_, value)| value.trim())
            .or_else(|| credential.get(key));
        if let Some(raw) = raw {
            if let Some(ph) = encoded_ph(raw) {
                return Ok(format!("{key}={ph}"));
            }
            break;
        }
    }
    // 材料不完整不等于身份失效，保留凭据并提示重登。
    Err(LlmError::Web {
        kind: WebErrorKind::MaterialIncomplete,
        message: "MiMo 登录材料缺少 ph，请重新登录".to_string(),
    })
}

fn headers(
    credential: &WebCredential,
    purpose: &'static str,
) -> Result<reqwest::header::HeaderMap> {
    let cookie = credential.require(purpose, "端点 Cookie")?;
    Ok(util::header_map(&[
        ("accept", "*/*"),
        ("content-type", "application/json"),
        ("origin", WebVendor::Mimo.api_origin()),
        ("referer", &format!("{BASE}/")),
        ("user-agent", UA),
        ("x-timezone", "Asia/Shanghai"),
        ("cookie", cookie),
    ]))
}

async fn upload(provider: &WebProvider, media: &WebMedia) -> Result<Value> {
    provider.check_active()?;
    // R16-06：规则为空 = 上传能力关闭，**在 prepare 请求之前**拒绝——
    // genUploadInfo 是有副作用的厂商端点，不能在注定失败的上传里先打一发。
    {
        const MIMO_UPLOAD_RULES: &[util::UploadTargetRule] = &[];
        if MIMO_UPLOAD_RULES.is_empty() {
            return Err(upload_error(
                "MiMo 附件上传尚未通过真实账号验收（缺少获准目的地规则），已关闭该能力",
            ));
        }
    }
    let credential = provider.credential();
    let ph = ph_query(credential)?;
    let file_name = format!(
        "{}.{}",
        util::uuid_simple(),
        media
            .name
            .rsplit_once('.')
            .map(|(_, ext)| ext)
            .unwrap_or("bin")
    );
    provider.check_active()?;
    let response = provider
        .client()
        .post(format!("{BASE}/open-apis/resource/genUploadInfo?{ph}"))
        .headers(headers(credential, "cookie_chat")?)
        .json(&json!({"fileName": file_name}))
        .send_with_cancel(provider.cancel_ref())
        .await?;
    let value = util::read_json(response, "MiMo", 64 * 1024).await?;
    let upload_url = util::str_at(&value, &["data", "uploadUrl"])
        .ok_or_else(|| upload_error("MiMo 上传信息缺少 uploadUrl"))?;
    let resource_url = util::str_at(&value, &["data", "resourceUrl"])
        .ok_or_else(|| upload_error("MiMo 上传信息缺少 resourceUrl"))?;
    let object_name = util::str_at(&value, &["data", "objectName"])
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| upload_error("MiMo 上传信息缺少 objectName"))?;

    // 上传目标只能落在**已验收的精确规则**内（origin + bucket 路径前缀 + 签名方案）。
    // 规则为空 = 尚未用真实账号验收过任何目的地 → 该厂商的附件上传关闭，
    // 而不是拿 prepare 响应自证（A10）。
    const MIMO_UPLOAD_RULES: &[util::UploadTargetRule] = &[];
    let Some((target, parsed_url)) = util::derive_upload_target(upload_url, MIMO_UPLOAD_RULES)
    else {
        return Err(upload_error(
            "MiMo 附件上传尚未通过真实账号验收（缺少获准目的地规则），已关闭该能力",
        ));
    };
    // 对象 key 必须按段精确匹配路径尾部（不同父路径的同名 key 一律拒绝）。
    if !util::object_path_matches(&parsed_url, object_name) {
        return Err(upload_error("MiMo 上传地址与准备响应的对象路径不一致"));
    }
    // 上传必须发生在**同一账号**下：把稳定账号指纹绑进授权（R14-02/A10）。
    let account_fingerprint = crate::web::catalog::account_fingerprint(WebVendor::Mimo, credential);
    let grant_id = util::uuid_simple();
    util::register_upload_grant(
        &grant_id,
        util::UploadGrant {
            method: "PUT".to_string(),
            url: parsed_url.as_str().to_string(),
            vendor: "mimo-web".to_string(),
            send_id: media.send_id.clone(),
            upload_id: media.upload_id.clone(),
            origin: target.origin,
            bucket_path: target.bucket_path,
            object_name: target.object_name,
            signature_scheme: target.signature_scheme,
            account_fingerprint: account_fingerprint.clone(),
        },
    );
    if !util::consume_upload_grant(
        &grant_id,
        "PUT",
        parsed_url.as_str(),
        "mimo-web",
        &media.send_id,
        &media.upload_id,
        &account_fingerprint,
    ) {
        return Err(upload_error("MiMo 上传授权缺失，拒绝上传"));
    }
    provider.check_active()?;
    // 长上传按 64KiB 分块，每块检查撤销；发送点本身也复核令牌（§19.1）。
    let payload = bytes::Bytes::from(media.bytes.clone());
    let total = payload.len();
    let cancel = provider.cancel_ref().cloned();
    let stream = futures::stream::unfold((payload, 0usize), move |(payload, offset)| {
        let cancel = cancel.clone();
        async move {
            if cancel
                .as_ref()
                .map(|token| token.is_cancelled())
                .unwrap_or(false)
            {
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "upload cancelled",
                    )),
                    (payload, offset),
                ));
            }
            if offset >= payload.len() {
                return None;
            }
            let end = (offset + 64 * 1024).min(payload.len());
            Some((Ok(payload.slice(offset..end)), (payload, end)))
        }
    });
    let put = provider
        .client()
        .put(parsed_url)
        .header("content-type", "application/octet-stream")
        .header("content-length", total)
        .body(reqwest::Body::wrap_stream(stream))
        .send_with_cancel(provider.cancel_ref())
        .await?;
    if !put.status().is_success() {
        return Err(upload_error(&format!(
            "MiMo 上传 PUT 失败（HTTP {}）",
            put.status().as_u16()
        )));
    }

    let mut parsed = Value::Null;
    for attempt in 0..5 {
        provider.check_active()?;
        let response = provider
            .client()
            .post(format!(
                "{BASE}/open-apis/resource/parse?fileUrl={}&objectName={}&model={}&{ph}",
                util::form_encode(resource_url),
                util::form_encode(object_name),
                util::form_encode(&provider.model().vendor_model)
            ))
            .headers(headers(credential, "cookie_chat")?)
            .json(&json!({}))
            .send_with_cancel(provider.cancel_ref())
            .await?;
        let value = util::read_json(response, "MiMo", 128 * 1024).await?;
        if value.get("code").and_then(Value::as_i64).unwrap_or(-1) == 0 {
            parsed = value;
            break;
        }
        if attempt == 4 {
            return Err(upload_error("MiMo 附件解析失败"));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let id = util::str_at(&parsed, &["data", "id"]).unwrap_or("");
    Ok(json!({
        "mediaType": media_kind(&media.mime),
        "fileUrl": resource_url,
        "compressedVideoUrl": "",
        "audioTrackUrl": "",
        "name": &media.name,
        "size": media.bytes.len(),
        "status": "completed",
        "objectName": object_name,
        "tokenUsage": parsed.get("data").and_then(|data| data.get("tokenUsage")).cloned().unwrap_or(json!(0)),
        "url": id
    }))
}

fn media_kind(mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        "image"
    } else if mime.starts_with("video/") {
        "video"
    } else if mime.starts_with("audio/") {
        "audio"
    } else {
        "file"
    }
}

fn upload_error(message: &str) -> LlmError {
    LlmError::Web {
        kind: WebErrorKind::UploadFailed,
        message: message.to_string(),
    }
}

pub async fn refresh(_credential: &WebCredential) -> Result<WebCredential> {
    Err(LlmError::Web {
        kind: WebErrorKind::AuthExpired,
        message: "MiMo 没有刷新接口，请重新登录".to_string(),
    })
}

pub async fn catalog(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<WebModel>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{BASE}/open-apis/bot/config"))
        .headers(headers(credential, "cookie_config")?)
        .send_with_cancel(cancel)
        .await?;
    let value = util::read_json(response, "MiMo", 512 * 1024).await?;
    let models = collect_models(&value);
    if models.is_empty() {
        return Err(LlmError::BadResponse("MiMo 模型列表为空".to_string()));
    }
    Ok(models)
}

fn collect_models(value: &Value) -> Vec<WebModel> {
    // Studio 的新目录同时含语音模型和旧型号跳转。只展示可直连 react/chat
    // 的聊天模型。旧版配置才读 modelConfigList / models，不递归收集音色 id。
    let data = value.get("data").unwrap_or(value);
    let studio = data.get("modelConfigListNg").and_then(Value::as_array);
    let models = studio
        .or_else(|| data.get("modelConfigList").and_then(Value::as_array))
        .or_else(|| data.get("models").and_then(Value::as_array));
    let default = data.get("defaultModel").filter(|_| studio.is_none());
    let mut seen = std::collections::BTreeSet::new();
    default
        .into_iter()
        .chain(models.into_iter().flatten())
        .filter_map(|row| {
            if row
                .get("pageType")
                .and_then(Value::as_str)
                .unwrap_or("chat")
                != "chat"
                || row
                    .get("redirectTo")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            {
                return None;
            }
            let id = row
                .get("model")
                .or_else(|| row.get("modelId"))
                .or_else(|| row.get("id"))?
                .as_str()?
                .trim();
            // UltraSpeed 走独立的 fastchat 接口，不能发到 react/chat。
            if id.is_empty() || id == "mimo-v2.6-pro-ultraspeed-studio" || !seen.insert(id) {
                return None;
            }
            let label = row
                .get("name")
                .or_else(|| row.get("displayName"))
                .and_then(Value::as_str)
                .unwrap_or(id);
            Some(WebModel {
                canonical: canonical_id(WebVendor::Mimo, id),
                vendor_model: id.to_string(),
                label: format!("MiMo · {label}"),
                vision: row.get("vision").and_then(Value::as_bool).unwrap_or(false),
                files: true,
                // Studio 由模型自行决定是否思考，不提供关闭开关。
                thinking_levels: Vec::new(),
                default_thinking: None,
                web_search: row.pointer("/features/webSearch").and_then(Value::as_u64) != Some(0),
                context_length: 131_072,
                max_tokens: 8_192,
            })
        })
        .collect()
}

pub async fn verify(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{BASE}/open-apis/user/mi/get"))
        .headers(headers(credential, "cookie_identity")?)
        .send_with_cancel(cancel)
        .await?;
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
    let body = sse::read_capped_body(response, 64 * 1024).await;
    let value = serde_json::from_str::<Value>(&body)
        .map_err(|_| LlmError::BadResponse("MiMo 身份校验响应不可解析".to_string()))?;
    let identity = value.get("data").unwrap_or(&value);
    let has_identity = super::has_account_identity(identity);
    if has_identity {
        Ok(true)
    } else {
        Err(LlmError::BadResponse(
            "MiMo 身份校验响应缺少账号信息".to_string(),
        ))
    }
}

#[allow(dead_code)]
fn unused(_: Instant, _: &str) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[test]
    fn studio_chat_uses_current_sid_and_encodes_ph_once() {
        let credential = WebCredential::new(
            WebVendor::Mimo,
            BTreeMap::from([
                (
                    "cookie_chat".into(),
                    r#"userId=42; mimo-mi-st_ph="a+/==""#.into(),
                ),
                ("mimo-mi-st_ph".into(), "from-identity".into()),
            ]),
        );
        assert_eq!(
            ph_query(&credential).unwrap(),
            "mimo-mi-st_ph=a%2B%2F%3D%3D"
        );
        assert_eq!(
            encoded_ph("%22a%2B%2F%3D%3D%22").as_deref(),
            Some("a%2B%2F%3D%3D")
        );
        let headers = headers(&credential, "cookie_chat").unwrap();
        assert_eq!(headers["origin"], "https://mimo.mi.com");
        assert_eq!(headers["cookie"], r#"userId=42; mimo-mi-st_ph="a+/==""#);
    }

    #[test]
    fn chat_ph_prefers_the_chat_cookie_header_source() {
        for key in [MIMO_PH_COOKIE, "xiaomichatbot_ph"] {
            let query = |header: &str| {
                ph_query(&WebCredential::new(
                    WebVendor::Mimo,
                    BTreeMap::from([
                        ("cookie_chat".into(), header.into()),
                        (key.into(), "from-field".into()),
                    ]),
                ))
            };
            assert_eq!(
                query(&format!("a=1; {key}=\"from-chat\"")).unwrap(),
                format!("{key}=from-chat")
            );
            assert_eq!(query("a=1").unwrap(), format!("{key}=from-field"));
            for empty in ["", "\"\"", "%22%22"] {
                assert!(matches!(
                    query(&format!("a=1; {key}={empty}")),
                    Err(LlmError::Web {
                        kind: WebErrorKind::MaterialIncomplete,
                        ..
                    })
                ));
            }
        }
        assert!(ph_query(&WebCredential::new(WebVendor::Mimo, Default::default())).is_err());
    }

    fn noops() -> (OnText, OnReasoning) {
        (Arc::new(|_: &str| {}), Arc::new(|_: &str| {}))
    }

    #[test]
    fn collect_models_dedupes_non_adjacent_duplicate_ids() {
        // 2026-12-05 真机缺陷：同一 model id 出现在 config 的两个块（默认模型
        // 引用 + 列表条目，不相邻）——旧 `dedup_by` 只压相邻重复，live 目录
        // 出现两行同 id，选择器双选中。回归：跨块重复按首现保留。
        let config = json!({
            "data": {
                "defaultModel": {"model": "mimo-v2.6-flash", "name": "默认"},
                "version": 3,
                "models": [
                    {"model": "mimo-v2.6-pro", "name": "Pro"},
                    {"model": "mimo-v2.6-flash", "name": "Flash"}
                ]
            }
        });
        let models = collect_models(&config);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].vendor_model, "mimo-v2.6-flash");
        assert_eq!(models[0].label, "MiMo · 默认");
        assert_eq!(models[1].vendor_model, "mimo-v2.6-pro");
    }

    #[test]
    fn mimo_fallback_matches_studio_chat_models() {
        let fallback = crate::web::catalog::builtin_catalog(WebVendor::Mimo);
        let ids: Vec<_> = fallback.iter().map(|m| m.vendor_model.as_str()).collect();
        assert_eq!(ids, ["mimo-v2.6-pro", "mimo-v2.6-flash"]);
        assert!(fallback.iter().all(|m| !m.web_search));
    }

    #[test]
    fn studio_lists_only_active_chat_models() {
        let models = collect_models(&json!({"data": {
            "modelConfigList": [{"model": "old", "name": "Old"}],
            "modelConfigListNg": [
                {"model": "old", "pageType": "chat", "redirectTo": "current"},
                {"model": "current", "pageType": "chat", "features": {"webSearch": 0}},
                {"model": "voice", "pageType": "tts"},
                {"model": "mimo-v2.6-pro-ultraspeed-studio", "pageType": "chat"}
            ],
            "ttsVoices": [{"id": "voice1", "name": "Voice"}]
        }}));
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].vendor_model, "current");
        assert!(!models[0].web_search);
    }

    #[test]
    fn mimo_metadata_is_not_answer_text() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        for (event, data) in [
            ("dialogId", r#"{"content":"1234"}"#),
            ("message", r#"{"messageType":"tip_ratio","content":"0.5"}"#),
            ("quota_alert", "low"),
            ("message", r#"{"toolCalls":[{}],"content":"call"}"#),
            ("message", r#"{"responses":[{}],"content":"result"}"#),
            (
                "message",
                r#"{"reasoningContent":"think","content":"trace"}"#,
            ),
            ("message", r#"{"content":"O"}"#),
            ("message", r#"{"content":"K"}"#),
            ("finish", "{}"),
            ("message", r#"{"content":"K"}"#),
        ] {
            handle_event(&mut state, event, data, &on_text, &on_reasoning).unwrap();
        }
        assert_eq!(state.text, "OK");
        assert_eq!(state.reasoning.as_deref(), Some("think"));
        assert_eq!(end_state(&state), StreamEnd::Completed);
    }

    #[test]
    fn message_type_error_is_not_a_successful_answer() {
        let (on_text, on_reasoning) = noops();
        for (content, kind) in [
            ("busy", WebErrorKind::RateLimited),
            ("quota_exhausted", WebErrorKind::QuotaExhausted),
        ] {
            let mut state = StreamState::default();
            let data = json!({"messageType": "error", "content": content}).to_string();
            handle_event(&mut state, "message", &data, &on_text, &on_reasoning).unwrap();
            handle_event(&mut state, "finish", "{}", &on_text, &on_reasoning).unwrap();
            assert!(state.text.is_empty());
            assert_eq!(end_state(&state), StreamEnd::BusinessError);
            assert_eq!(state.error, Some(kind));
        }
    }

    #[test]
    fn done_marker_alone_is_transport_close() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        let control =
            handle_event(&mut state, "message", "[DONE]", &on_text, &on_reasoning).unwrap();
        assert!(matches!(control, Control::Stop));
        assert_eq!(end_state(&state), StreamEnd::TransportClosed);
    }

    #[test]
    fn finish_event_completes() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_event(&mut state, "finish", "{}", &on_text, &on_reasoning).unwrap();
        assert_eq!(end_state(&state), StreamEnd::Completed);
    }

    #[test]
    fn error_event_wins_over_finish() {
        let mut state = StreamState::default();
        let (on_text, on_reasoning) = noops();
        handle_event(&mut state, "finish", "{}", &on_text, &on_reasoning).unwrap();
        handle_event(
            &mut state,
            "error",
            r#"{"content":"frequent"}"#,
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(end_state(&state), StreamEnd::BusinessError);
    }
}
