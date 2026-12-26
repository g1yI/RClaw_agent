//! Kimi 网页版（www.kimi.com）适配器。
//!
//! 协议依据：`work_tmp/webproto/kimi.md`（2026-11-30）。
//! - 聊天是 Connect RPC（`application/connect+json`）：`0x00 + u32 BE 长度 + JSON`；
//!   响应帧同构，`0x02` 为 Connect trailer；
//! - 历史/当前问题以 JSON 载荷放进单个 text block（无 system 角色）；
//! - 成功终止 = 无 error 的 Connect trailer；无 trailer 的 EOF 视为传输关闭；
//! - 图片走 `/apiv2-files/file/upload` 上传 + 解析进度轮询，再以 file block 引用。

use std::time::{Duration, Instant};

use bytes::Bytes;
use serde_json::{json, Value};

use super::util::SendWithCancel as _;
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::super::projection::{WebMedia, WebPrompt};
use super::super::sse::{self, read_capped_body};
use super::super::{
    catalog::canonical_id, StreamEnd, WebCredential, WebErrorKind, WebModel, WebProvider, WebReply,
    WebVendor,
};
use super::util;

const BASE: &str = "https://www.kimi.com";
const CHAT_PATH: &str = "/apiv2/kimi.gateway.chat.v1.ChatService/Chat";
// 仅限 Kimi 的 Connect error.code，逐值匹配，不扩大其他厂商的显示白名单。
// https://connectrpc.com/docs/protocol/#error-codes
pub(in crate::web) const CONNECT_CODES: &[&str] = &[
    "canceled",
    "unknown",
    "invalid_argument",
    "deadline_exceeded",
    "not_found",
    "already_exists",
    "permission_denied",
    "resource_exhausted",
    "failed_precondition",
    "aborted",
    "out_of_range",
    "unimplemented",
    "internal",
    "unavailable",
    "data_loss",
    "unauthenticated",
];
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    let credential = provider.credential();
    let token = credential.require("token", "access token")?;
    let scenario = scenario_for(&provider.model().vendor_model);

    let mut blocks = vec![json!({
        "message_id": "",
        "text": {"content": prompt.envelope_json()},
    })];
    let mut file_ids = Vec::new();
    if !prompt.media.is_empty() {
        if !provider.model().vision && !provider.model().files {
            return Err(LlmError::Web {
                kind: WebErrorKind::Unavailable,
                message: format!("Kimi 模型 {} 不支持图片", provider.model().vendor_model),
            });
        }
        for media in &prompt.media {
            let file_id = upload_file(provider, token, media).await?;
            wait_parse(provider, token, &file_id).await?;
            blocks.push(json!({
                "file": {"id": file_id, "status": "SUCCESS", "failReason": ""}
            }));
            file_ids.push(file_id);
        }
    }

    let mut options = json!({});
    if let Some(effort) = provider.effort() {
        let thinking = !matches!(effort, "off" | "none");
        options["thinking"] = json!(thinking);
        let level = match effort {
            "low" => Some("REASONING_EFFORT_LOW"),
            "high" => Some("REASONING_EFFORT_HIGH"),
            "max" => Some("REASONING_EFFORT_MAX"),
            _ => None,
        };
        if let Some(level) = level {
            options["reasoningEffort"] = json!(level);
        }
    }

    let tools = if provider.search() {
        json!([{"type": "TOOL_TYPE_SEARCH", "search": {}}])
    } else {
        json!([])
    };

    let mut body = json!({
        "scenario": scenario,
        "tools": tools,
        "message": {
            "role": "user",
            "blocks": blocks,
            "scenario": scenario,
        },
        "options": options,
    });
    if !file_ids.is_empty() {
        body["fileIds"] = json!(file_ids);
    }

    provider.check_active()?;

    let response = provider
        .client()
        .post(format!("{BASE}{CHAT_PATH}"))
        .headers(headers(credential, token)?)
        .header("content-type", "application/connect+json")
        .header("connect-protocol-version", "1")
        .body(connect_frame(&body))
        .send_with_cancel(provider.cancel_ref())
        .await?;
    let response = sse::ensure_success(response, "Kimi").await?;

    let mut state = StreamState::default();
    read_connect(response, |frame| {
        state.apply(&frame, &on_text, &on_reasoning);
        Ok(())
    })
    .await?;

    Ok(state.into_reply())
}

fn scenario_for(vendor_model: &str) -> &'static str {
    if vendor_model.starts_with("k3") || vendor_model.starts_with("k28") {
        "SCENARIO_OK_COMPUTER"
    } else {
        "SCENARIO_CHAT"
    }
}

#[derive(Debug, Default)]
struct StreamState {
    text: String,
    reasoning: Option<String>,
    trailer_seen: bool,
    error: Option<WebErrorKind>,
    vendor_code: Option<String>,
    vendor_stop: Option<String>,
}

impl StreamState {
    fn end(&self) -> StreamEnd {
        if self.error.is_some() {
            StreamEnd::BusinessError
        } else if self.trailer_seen {
            StreamEnd::Completed
        } else {
            StreamEnd::TransportClosed
        }
    }

    fn into_reply(self) -> WebReply {
        WebReply {
            end: self.end(),
            text: self.text,
            reasoning: self.reasoning,
            usage: None,
            vendor_stop: self.vendor_stop,
            error: self.error,
            vendor_code: self.vendor_code,
        }
    }

    fn apply(&mut self, frame: &ConnectFrame, on_text: &OnText, on_reasoning: &OnReasoning) {
        // 只有帧头 flag 才是 trailer 的类型来源；正文帧里伪造 `__trailer`
        // 之类字段不能改变终止语义（§15.6/§17.5）。
        let value = match frame {
            ConnectFrame::Trailer(value) => {
                self.trailer_seen = true;
                value
            }
            ConnectFrame::Data(value) => value,
        };
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            let code = error
                .get("code")
                .filter(|value| value.is_number() || value.as_str().is_some_and(|s| !s.is_empty()));
            let raw = code.and_then(Value::as_str);
            let frame_code = match raw {
                Some(text) if CONNECT_CODES.contains(&text) => Some(text.to_string()),
                _ => code
                    .map(util::sanitize_vendor_code)
                    .filter(|s| !s.is_empty()),
            };
            // 续期/清凭据只认明确的鉴权码，不能由自由文本的 auth 子串触发。
            let classified = raw
                .or_else(|| {
                    error
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|_| !self.trailer_seen)
                })
                .and_then(util::classify_code)
                .filter(|kind| {
                    *kind != WebErrorKind::AuthExpired || raw == Some("unauthenticated")
                });
            if matches!(frame, ConnectFrame::Trailer(_)) {
                tracing::warn!(
                    vendor = "kimi",
                    vendor_code = frame_code.as_deref(),
                    has_code = code.is_some(),
                    "Kimi 返回了错误终止帧"
                );
            }
            // 新码即使不能显示也要覆盖旧分类；空错误不覆盖先前的诊断。
            if self.error.is_none() || code.is_some() || classified.is_some() {
                self.error = Some(classified.unwrap_or(WebErrorKind::Forbidden));
                self.vendor_code = frame_code;
            }
            return;
        }
        if self.trailer_seen || self.error.is_some() {
            return;
        }
        // 截断优先于成功终止（§15.6）：任何厂商的 length/max_tokens 停止都不落库。
        if self.vendor_stop.is_none() && util::length_stop(value) {
            self.vendor_stop = Some("length".to_string());
        }
        if value.get("done").is_some() || value.get("heartbeat").is_some() {
            return;
        }
        let Some(block) = value.get("block") else {
            return;
        };

        let stage_thinking = block
            .get("multiStage")
            .and_then(|multi| multi.get("stages"))
            .and_then(Value::as_array)
            .and_then(|stages| stages.first())
            .is_some_and(|stage| {
                stage.get("name").and_then(Value::as_str) == Some("STAGE_NAME_THINKING")
                    && stage.get("status").and_then(Value::as_str) != Some("completed")
            });

        let mask = value.get("mask").and_then(Value::as_str).unwrap_or("");
        if let Some(text) = block
            .get("think")
            .and_then(|think| think.get("content"))
            .and_then(Value::as_str)
        {
            if !text.is_empty() {
                self.reasoning
                    .get_or_insert_with(String::new)
                    .push_str(text);
                on_reasoning(text);
            }
            return;
        }
        let Some(text_block) = block.get("text") else {
            return;
        };
        let Some(content) = text_block.get("content").and_then(Value::as_str) else {
            return;
        };
        if content.is_empty() {
            return;
        }
        let flags = text_block
            .get("flags")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_reasoning = mask.contains("block.think")
            || flags == "thinking"
            || (flags != "answer" && stage_thinking);
        if is_reasoning {
            self.reasoning
                .get_or_insert_with(String::new)
                .push_str(content);
            on_reasoning(content);
        } else {
            self.text.push_str(content);
            on_text(content);
        }
    }
}

fn connect_frame(value: &Value) -> Vec<u8> {
    let payload = value.to_string().into_bytes();
    let mut frame = Vec::with_capacity(payload.len() + 5);
    frame.push(0x00);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    frame
}

/// Connect 帧：`Data` 为正文帧；`Trailer` 由帧头 `0x02` 标记，
/// 与正文内容无关（防止正文伪造终止字段）。
enum ConnectFrame {
    Data(Value),
    Trailer(Value),
}

/// Connect 流读取器：按帧解析，`0x02` 为 trailer。
async fn read_connect(
    response: reqwest::Response,
    mut on_event: impl FnMut(ConnectFrame) -> Result<()>,
) -> Result<()> {
    use futures::StreamExt;

    const MAX_FRAME: usize = 4 * 1024 * 1024;
    const MAX_TOTAL: usize = 32 * 1024 * 1024;

    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let mut total = 0usize;
    let mut trailer_seen = false;
    loop {
        // 先消费缓冲里的完整帧。
        loop {
            if buffer.len() < 5 {
                break;
            }
            let flag = buffer[0];
            let len = u32::from_be_bytes([buffer[1], buffer[2], buffer[3], buffer[4]]) as usize;
            if len > MAX_FRAME {
                return Err(LlmError::BadResponse("Kimi 单帧超过 4 MiB".to_string()));
            }
            if buffer.len() < 5 + len {
                break;
            }
            let payload: Vec<u8> = buffer[5..5 + len].to_vec();
            buffer.drain(..5 + len);
            if flag & 0x01 != 0 {
                return Err(LlmError::BadResponse(
                    "Kimi 返回了压缩帧，当前不支持".to_string(),
                ));
            }
            if !matches!(flag, 0x00 | 0x02) {
                return Err(LlmError::BadResponse(
                    "Kimi 返回了未知的 Connect 帧标志".to_string(),
                ));
            }
            let value: Value = serde_json::from_slice(&payload)
                .map_err(|_| LlmError::BadResponse("Kimi 帧不是合法 JSON".to_string()))?;
            if flag == 0x02 {
                if !value.is_object() {
                    return Err(LlmError::BadResponse(
                        "Kimi 终止帧不是 JSON 对象".to_string(),
                    ));
                }
                // trailer 是帧序列终点：重复出现或之后还有正文都按协议失败。
                if trailer_seen {
                    return Err(LlmError::BadResponse("Kimi 返回了重复的终止帧".to_string()));
                }
                trailer_seen = true;
                let failed = value.get("error").is_some_and(|error| !error.is_null());
                on_event(ConnectFrame::Trailer(value))?;
                if failed {
                    // 与原错误路径一样立即结束，避免后续传输错误覆盖已收到的业务错误。
                    return Ok(());
                }
                continue;
            }
            if trailer_seen {
                return Err(LlmError::BadResponse(
                    "Kimi 在终止帧后仍有正文帧".to_string(),
                ));
            }
            on_event(ConnectFrame::Data(value))?;
        }
        match stream.next().await {
            Some(Ok(chunk)) => {
                total += chunk.len();
                if total > MAX_TOTAL {
                    return Err(LlmError::BadResponse("Kimi 响应超过 32 MiB".to_string()));
                }
                buffer.extend_from_slice(&chunk);
            }
            Some(Err(error)) => return Err(crate::error::transport_error(&error)),
            None => {
                // EOF 时缓冲区必须为空：残留字节意味着帧被截断，不能按
                // 「传输正常关闭」处理（§17.5）。
                if !buffer.is_empty() {
                    return Err(LlmError::BadResponse("Kimi 响应在帧中途结束".to_string()));
                }
                return Ok(());
            }
        }
    }
}

async fn upload_file(provider: &WebProvider, token: &str, media: &WebMedia) -> Result<String> {
    provider.check_active()?;
    let part = reqwest::multipart::Part::bytes(media.bytes.clone())
        .file_name(media.name.clone())
        .mime_str(&media.mime)
        .map_err(|error| LlmError::Config(format!("附件 MIME 非法：{error}")))?;
    let form = reqwest::multipart::Form::new().part("file", part);
    provider.check_active()?;
    let response = provider
        .client()
        .post(format!("{BASE}/apiv2-files/file/upload"))
        .headers(headers(provider.credential(), token)?)
        .multipart(form)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    if !response.status().is_success() {
        return Err(LlmError::Web {
            kind: WebErrorKind::UploadFailed,
            message: format!("Kimi 上传失败（HTTP {}）", response.status().as_u16()),
        });
    }
    let body = read_capped_body(response, 256 * 1024).await;
    let value: Value = serde_json::from_str(&body).map_err(|_| LlmError::Web {
        kind: WebErrorKind::UploadFailed,
        message: "Kimi 上传响应不是 JSON".to_string(),
    })?;
    util::str_at(&value, &["file", "id"])
        .map(str::to_string)
        .ok_or_else(|| LlmError::Web {
            kind: WebErrorKind::UploadFailed,
            message: "Kimi 上传未返回 file id".to_string(),
        })
}

async fn wait_parse(provider: &WebProvider, token: &str, file_id: &str) -> Result<()> {
    provider.check_active()?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut delay = Duration::from_millis(500);
    loop {
        provider.check_active()?;
        let response = provider
            .client()
            .post(format!(
                "{BASE}/apiv2-files/kimi.gateway.file.v1.FileService/GetFileParseProgress"
            ))
            .headers(headers(provider.credential(), token)?)
            .json(&json!({"fileIds": [file_id]}))
            .send_with_cancel(provider.cancel_ref())
            .await?;
        if response.status().is_success() {
            let body = read_capped_body(response, 128 * 1024).await;
            if let Ok(value) = serde_json::from_str::<Value>(&body) {
                let status = value
                    .get("progresses")
                    .and_then(Value::as_array)
                    .and_then(|list| list.first())
                    .and_then(|entry| entry.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match status {
                    "SUCCESS" => return Ok(()),
                    "FAILED" => {
                        return Err(LlmError::Web {
                            kind: WebErrorKind::UploadFailed,
                            message: "Kimi 附件解析失败".to_string(),
                        })
                    }
                    _ => {}
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(LlmError::Web {
                kind: WebErrorKind::UploadFailed,
                message: "Kimi 附件解析超时（60s）".to_string(),
            });
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

fn headers(credential: &WebCredential, token: &str) -> Result<reqwest::header::HeaderMap> {
    // 设备身份必须在连续请求间保持稳定：只接受登录时建档的固定值。
    // 缺失/为空说明这份凭据来历不明（旧版派生或损坏）——按需重新登录登记，
    // 不再临时派生（派生值会随 access token 轮换改变，B16）。
    let _ = token;
    let device = credential
        .get("device_id")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "Kimi 凭据缺少设备身份，请重新登录".to_string(),
        })?;
    let session = format!("17{}", &util::random_hex(9)[..17]);
    let authorization = format!("Bearer {token}");
    let referer = format!("{BASE}/");
    let mut pairs: Vec<(&str, &str)> = vec![
        ("authorization", &authorization),
        ("accept", "*/*"),
        ("accept-language", "zh-CN,zh;q=0.9,en;q=0.8"),
        ("origin", BASE),
        ("referer", &referer),
        ("r-timezone", "Asia/Shanghai"),
        ("user-agent", UA),
        ("x-msh-platform", "web"),
        ("x-msh-device-id", &device),
        ("x-msh-session-id", &session),
    ];
    if let Some(cookie) = credential.get("cookie") {
        pairs.push(("cookie", cookie));
    }
    Ok(util::header_map(&pairs))
}

/// 用 refresh token 换 access token。
pub async fn refresh(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<WebCredential> {
    let refresh_token = credential
        .get("refresh_token")
        .or_else(|| credential.get("token"))
        .ok_or_else(|| LlmError::Config("Kimi 缺少 refresh token".to_string()))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{BASE}/api/auth/token/refresh"))
        .headers(headers(credential, refresh_token)?)
        .send_with_cancel(cancel)
        .await?;
    if response.status().as_u16() == 401 {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "Kimi 登录态已过期，请重新登录".to_string(),
        });
    }
    let value = util::read_json(response, "Kimi", 64 * 1024).await?;
    let access = util::str_at(&value, &["access_token"])
        .or_else(|| util::str_at(&value, &["token"]))
        .ok_or_else(|| LlmError::Web {
            kind: WebErrorKind::Unavailable,
            message: "Kimi 刷新响应缺少 access_token".to_string(),
        })?;
    // 续期不得凭空造设备身份：缺建档值的旧凭据按需重新登录登记（B16）。
    if credential
        .get("device_id")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_none()
    {
        return Err(LlmError::Web {
            kind: WebErrorKind::AuthExpired,
            message: "Kimi 凭据缺少设备身份，请重新登录".to_string(),
        });
    }
    let mut next = credential.clone();
    next.fields.insert("token".to_string(), access.to_string());
    next.expires_at = util::jwt_exp(access);
    next.updated_at = now_secs();
    // 轮换保留（2026-12-09）：响应若下发新 refresh_token（glm::refresh 同型
    // 处理），必须换掉旧值——一次性轮换端点上丢新值，下一次续期就会 401，
    // 再被 runtime 按「明确失效」清凭据，表现成隔一阵就全局掉登录。响应未
    // 带有效新值时一律保留旧值（不得用空值覆盖）。
    if let Some(rotated) = util::str_at(&value, &["refresh_token"])
        .or_else(|| util::str_at(&value, &["refreshToken"]))
        .map(str::trim)
        .filter(|refresh| !refresh.is_empty())
    {
        next.fields
            .insert("refresh_token".to_string(), rotated.to_string());
    }
    Ok(next)
}

/// 公开目录使用 Connect 一元 JSON 请求。
pub async fn catalog(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Vec<WebModel>> {
    let token = credential.get("token").unwrap_or("");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .post(format!(
            "{BASE}/apiv2/kimi.gateway.config.v1.ConfigService/GetAvailableModels"
        ))
        .headers(headers(credential, token)?)
        .header("connect-protocol-version", "1")
        .json(&json!({}))
        .send_with_cancel(cancel)
        .await?;
    let response = sse::ensure_success(response, "Kimi").await?;
    let raw = sse::read_body_strict(response, "Kimi 模型列表", 1024 * 1024).await?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|_| LlmError::BadResponse("Kimi 模型列表不是 JSON".to_string()))?;
    let list = value
        .get("availableModels")
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::BadResponse("Kimi 模型列表缺少 availableModels".to_string()))?;
    let mut out = Vec::new();
    for entry in list {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        let display = entry
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or(id);
        let scenario = entry
            .get("scenario")
            .and_then(Value::as_str)
            .unwrap_or("SCENARIO_CHAT");
        // 思考档位一律不发布（2026-12-06 用户指令「kimi 也是默认思考，隐藏它
        // 的思考设置按钮」）：模型服务端默认开思考，与 MiMo 同病——目录下发
        // off/low/... 是关不掉的假承诺（本站未做过「发关闭参数是否被忽略」的
        // 实验室对照，但用户观察关闭后仍思考）。空档位 = 选择器隐藏思考控件、
        // 发送省略 thinking 参数（= 服务端默认）。
        let _ = entry.get("reasoningEffortOptions");
        let vision = entry
            .get("inputPlaceholder")
            .and_then(Value::as_str)
            .map(|text| text.to_ascii_lowercase().contains("image"))
            .unwrap_or(false);
        out.push(WebModel {
            vendor_model: id.to_string(),
            canonical: canonical_id(WebVendor::Kimi, id),
            label: format!("Kimi · {display}"),
            vision,
            files: scenario != "SCENARIO_CHAT",
            thinking_levels: Vec::new(),
            default_thinking: None,
            web_search: true,
            context_length: 131_072,
            max_tokens: 8_192,
        });
    }
    if out.is_empty() {
        return Err(LlmError::BadResponse("Kimi 模型列表为空".to_string()));
    }
    Ok(out)
}

pub async fn verify(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    Ok(verify_identity(credential, cancel).await?.is_some())
}

pub(super) async fn verify_identity(
    credential: &WebCredential,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<super::VerifiedIdentity>> {
    let token = credential.require("token", "access token")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| crate::error::transport_error(&error))?;
    let response = client
        .get(format!("{BASE}/api/user"))
        .headers(headers(credential, token)?)
        .send_with_cancel(cancel)
        .await?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(LlmError::BadStatus {
            status: status.as_u16(),
            body: "upstream_error".to_string(),
        });
    }
    // 200 必须能解析出账号结构；非 JSON/空错误页不能当成功。
    let body = sse::read_body_strict(response, "Kimi", 64 * 1024).await?;
    let value = serde_json::from_str::<Value>(&body)
        .map_err(|_| LlmError::BadResponse("Kimi 身份校验响应不可解析".to_string()))?;
    kimi_identity(&value)
}

fn kimi_identity(value: &Value) -> Result<Option<super::VerifiedIdentity>> {
    let identity = value.get("data").unwrap_or(value);
    if super::merge_guest_flags(&[("root", value), ("data", identity)])? == Some(true) {
        return Ok(None);
    }
    if !super::has_account_identity(identity) {
        return Err(LlmError::BadResponse(
            "Kimi 身份校验响应缺少账号信息".to_string(),
        ));
    }
    let user_id = super::verified_user_id(identity, &["uid", "id"]);
    Ok(Some(super::VerifiedIdentity { user_id }))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[allow(dead_code)]
fn unused(_: Bytes) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_errors_keep_only_exact_codes_and_override_done() {
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        for (code, expected) in [
            (json!("invalid_argument"), Some("invalid_argument")),
            (json!("unauthenticated"), Some("unauthenticated")),
            (json!(10061), Some("10061")),
            (json!(" invalid_argument"), None),
            (json!("4321"), None),
            (Value::Null, None),
        ] {
            let mut state = StreamState::default();
            state.apply(
                &ConnectFrame::Data(json!({"done":true})),
                &on_text,
                &on_reasoning,
            );
            state.apply(
                &ConnectFrame::Trailer(json!({"error":{"code":code, "message":"private"}})),
                &on_text,
                &on_reasoning,
            );
            let reply = state.into_reply();
            assert_eq!(reply.end, StreamEnd::BusinessError);
            assert_eq!(reply.vendor_code.as_deref(), expected);
            let message = reply.into_outcome(WebVendor::Kimi).unwrap_err().to_string();
            assert!(!message.contains("private"));
            assert_eq!(message.contains("厂商码"), expected.is_some());
            if let Some(code) = expected {
                assert!(message.contains(&format!("厂商码 {code}）")));
            }
        }
    }

    #[test]
    fn trailer_code_and_classification_come_from_the_same_frame() {
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        for code in ["invalid_argument", "unlisted"] {
            let mut state = StreamState::default();
            state.apply(
                &ConnectFrame::Data(json!({"error":{"message":"author"}})),
                &on_text,
                &on_reasoning,
            );
            assert_eq!(state.error, Some(WebErrorKind::Forbidden));
            state.apply(
                &ConnectFrame::Data(json!({"error":{"code":"unauthenticated"}})),
                &on_text,
                &on_reasoning,
            );
            assert_eq!(state.error, Some(WebErrorKind::AuthExpired));
            state.apply(
                &ConnectFrame::Trailer(json!({"error":{"code":code}})),
                &on_text,
                &on_reasoning,
            );
            assert_eq!(state.error, Some(WebErrorKind::Forbidden));
            assert_eq!(
                state.vendor_code.as_deref(),
                (code == "invalid_argument").then_some(code)
            );
        }
    }

    #[test]
    fn connect_trailer_terminates_without_a_business_done_marker() {
        let mut state = StreamState::default();
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        for message in [
            json!({"block":{"text":{"content":"answer"}}}),
            json!({"done": true, "__trailer": true}),
        ] {
            state.apply(&ConnectFrame::Data(message), &on_text, &on_reasoning);
        }
        assert_eq!(state.text, "answer");
        assert_eq!(state.end(), StreamEnd::TransportClosed);

        state.apply(&ConnectFrame::Trailer(json!({})), &on_text, &on_reasoning);
        assert_eq!(state.end(), StreamEnd::Completed);
        state.apply(
            &ConnectFrame::Data(json!({"error":{"code":"rate_limit"}})),
            &on_text,
            &on_reasoning,
        );
        assert_eq!(state.end(), StreamEnd::BusinessError);
        assert_eq!(state.error, Some(WebErrorKind::RateLimited));
    }

    #[test]
    fn answer_block_does_not_inherit_the_previous_thinking_stage() {
        let mut state = StreamState::default();
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        for message in [
            json!({"block":{"multiStage":{"stages":[{"name":"STAGE_NAME_THINKING","status":"running"}]}}}),
            json!({"mask":"block.think","block":{"think":{"content":"thinking"}}}),
            json!({"mask":"block.text","block":{"text":{"content":"answer"}}}),
        ] {
            state.apply(&ConnectFrame::Data(message), &on_text, &on_reasoning);
        }
        assert_eq!(state.reasoning.as_deref(), Some("thinking"));
        assert_eq!(state.text, "answer");
    }

    #[test]
    fn kimi_extracts_profile_uid_or_id_and_skips_guests() {
        let wrapped = json!({"data": {"uid": "account-a", "id": 42}});
        let root = json!({"id": 42});
        let missing = json!({"data": {"email": "person@example.com"}});
        let guest = json!({"data": {"uid": "guest-id", "is_guest": true}});

        for (profile, expected) in [
            (wrapped, Some("account-a")),
            (root, Some("42")),
            (missing, None),
        ] {
            assert_eq!(
                kimi_identity(&profile).unwrap().unwrap().user_id.as_deref(),
                expected
            );
        }
        assert!(kimi_identity(&guest).unwrap().is_none());
    }
}
