//! DeepSeek 网页版适配器（chat.deepseek.com）。
//!
//! 协议依据：`work_tmp/webproto/deepseek.md`（2026-11-30）。
//! - Bearer `userToken` + 可选 cookies/`x-hif-*`；
//! - 每个 completion/upload 请求带 `x-ds-pow-response`（DeepSeekHashV1）；
//! - 文本用 `model_type=default|expert`；图片走 `vision` + `ref_file_ids`；
//! - SSE：`event: ready/update_session/finish/title/close` + 无名数据帧
//!   （快照 / 裸 token / `{p,o,v}` patch）。

use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};

use super::util::SendWithCancel as _;
use crate::error::{LlmError, Result};
use crate::provider::{OnReasoning, OnText};

use super::super::projection::{WebMedia, WebPrompt};
use super::super::sse::{self, Control, ReadOutcome, SseLimits};
use super::super::{StreamEnd, WebErrorKind, WebProvider, WebReply};

const BASE: &str = "https://chat.deepseek.com";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36";
const POW_TARGET_CHAT: &str = "/api/v0/chat/completion";
const POW_TARGET_UPLOAD: &str = "/api/v0/file/upload_file";

pub async fn chat(
    provider: &WebProvider,
    prompt: &WebPrompt,
    on_text: OnText,
    on_reasoning: OnReasoning,
) -> Result<WebReply> {
    provider.check_active()?;
    let credential = provider.credential();
    let token = credential.require("token", "userToken")?;
    let effort = provider.effort().unwrap_or("");
    let thinking_off = matches!(effort, "off" | "disabled");
    let mut model_type = match provider.model().vendor_model.as_str() {
        "expert" => "expert",
        "vision" => "vision",
        _ => "default",
    };
    // 目录把 high/max 声明为「深度思考」：默认模型提升到 expert。
    if model_type == "default" && matches!(effort, "high" | "max") {
        model_type = "expert";
    }

    // 视觉：先上传当前附件，拿到 file_id 并等解析完成。
    let mut ref_file_ids = Vec::new();
    if !prompt.media.is_empty() {
        if model_type != "vision" {
            return Err(LlmError::Config(
                "当前 DeepSeek 模型不支持图片；请切换到「DeepSeek · 视觉」".to_string(),
            ));
        }
        for media in &prompt.media {
            let file_id = upload_file(provider, token, media).await?;
            wait_file_ready(provider, token, &file_id).await?;
            ref_file_ids.push(file_id);
        }
    }

    let session_id = create_session(provider, token).await?;
    let pow = pow_header(provider, token, POW_TARGET_CHAT).await?;
    let body = json!({
        "chat_session_id": session_id,
        "parent_message_id": null,
        "model_type": model_type,
        "prompt": prompt.envelope_json(),
        "ref_file_ids": ref_file_ids,
        "thinking_enabled": model_type != "vision" && !thinking_off,
        "search_enabled": provider.search(),
    });

    provider.check_active()?;

    let response = provider
        .client()
        .post(format!("{BASE}{POW_TARGET_CHAT}"))
        .headers(headers(provider, token, Some(pow))?)
        .json(&body)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    let response = sse::ensure_success(response, "DeepSeek").await?;

    let mut state = StreamState::default();
    let outcome = sse::read_sse(response, SseLimits::default(), true, |event| {
        handle_event(&mut state, event, &on_text, &on_reasoning)
    })
    .await?;

    // 清理会话（best effort；失败不影响答复）。
    provider.check_active()?;
    let _ = provider
        .client()
        .post(format!("{BASE}/api/v0/chat_session/delete"))
        .headers(headers(provider, token, None)?)
        .json(&json!({"chat_session_id": session_id}))
        .send_with_cancel(provider.cancel_ref())
        .await;

    let end = if state.business_error {
        StreamEnd::BusinessError
    } else if state.finished {
        StreamEnd::Completed
    } else if state.close_seen {
        // close 只是传输关闭信号（协议文档口径）：没有 FINISHED 就不能把
        // 部分正文当成功提交（r2 P1-08）。
        StreamEnd::TransportClosed
    } else {
        match outcome {
            ReadOutcome::Completed => StreamEnd::Completed,
            ReadOutcome::Eof => StreamEnd::TransportClosed,
        }
    };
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

#[derive(Debug, Default)]
struct StreamState {
    text: String,
    reasoning: Option<String>,
    /// 已经通过回调外发给实时订阅者的正文/思考拼接。快照回调只外发相对它的
    /// 前缀扩展；服务端改写（非扩展）时不再整段重发——整段重发会把直播思考
    /// 块原样重复一遍（freeweb deepseek 思考块输出两次的根因之一）。权威值
    /// 仍记进 `text` / `reasoning` 供落库，直播视图由运行时的轮末整段快照覆盖。
    emitted_text: String,
    emitted_reasoning: String,
    /// 最近一个片段的类型：APPEND patch 的 `-1` 指向它。
    last_fragment: FragmentKind,
    /// 上一条内容路径决定后续裸 token 属于哪一类。
    token_channel: FragmentKind,
    finished: bool,
    business_error: bool,
    error: Option<crate::web::WebErrorKind>,
    vendor_stop: Option<String>,
    usage: Option<rclaw_core::TokenUsage>,
    /// 收到过 `event: close`（传输关闭信号；成功终态仍只认 FINISHED，r2 P1-08）。
    close_seen: bool,
}

/// 单事件归约（生产入口与字节级测试共用，r2 P0-01）：命名事件白名单 +
/// JSON 解码 + apply 分发。
fn handle_event(
    state: &mut StreamState,
    event: &sse::SseEvent,
    on_text: &OnText,
    on_reasoning: &OnReasoning,
) -> Result<Control> {
    // 官网轨迹（2026-12-04，107 帧）：数据帧全部挂在命名事件下——
    // update_session / update_chat_status，信封为 ready / close。只认
    // message/空事件会把整条流丢光；close 是传输关闭标记（不携带终态，
    // 不能单独当成功）。
    match event.event.as_str() {
        "" | "message" | "ready" | "update_session" | "update_chat_status" => {}
        "close" => {
            state.close_seen = true;
            return Ok(Control::Stop);
        }
        _ => return Ok(Control::Continue),
    }
    if event.data.trim().is_empty() {
        return Ok(Control::Continue);
    }
    let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
        // §15.6/§16.6：JSON 解码失败按协议失败处理（空帧在上面已跳过）。
        state.business_error = true;
        state.error.get_or_insert(WebErrorKind::ProtocolAborted);
        return Ok(Control::Continue);
    };
    state.apply(&value, on_text, on_reasoning)?;
    if state.finished || state.business_error {
        Ok(Control::Stop)
    } else {
        Ok(Control::Continue)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum FragmentKind {
    #[default]
    Response,
    Think,
    Ignored,
}

impl FragmentKind {
    fn from_fragment(fragment: &Value) -> Self {
        match fragment.get("type").and_then(Value::as_str).unwrap_or("") {
            // 设备实测还出现过小写变体（fragment-answer / fragment-think）。
            "THINK" | "THINKING" | "think" | "thinking" => Self::Think,
            "RESPONSE" | "TEMPLATE_RESPONSE" | "response" | "answer" | "ANSWER" => Self::Response,
            _ => Self::Ignored,
        }
    }
}

impl StreamState {
    fn apply(&mut self, value: &Value, on_text: &OnText, on_reasoning: &OnReasoning) -> Result<()> {
        // 0) data: 载荷兜底：官网以对象帧为主（2026-12-04 轨迹 107 帧全为
        //    {"v":…}/{"p":…}），但裸 JSON 值也按同语义接住——数字是采样噪声，
        //    字符串是当前通道 token 或状态词，数组按元素结构分型。
        match value {
            Value::Null | Value::Number(_) | Value::Bool(_) => return Ok(()),
            Value::String(text) => {
                self.apply_bare_str(text, on_text, on_reasoning);
                return Ok(());
            }
            Value::Array(items) => {
                return self.apply_bare_array(items, on_text, on_reasoning);
            }
            Value::Object(_) => {}
        }

        // 1) 快照：{"v":{"response":{...}}}。
        if let Some(response) = value.get("v").and_then(|v| v.get("response")) {
            let fragments = response
                .get("fragments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            self.apply_fragments_snapshot(&fragments, on_text, on_reasoning);
            self.observe_status(response.get("status").and_then(Value::as_str));
            self.observe_status(response.get("quasi_status").and_then(Value::as_str));
            return Ok(());
        }

        // 2) 仅无路径的包是裸 token；带路径的状态更新不能进正文。
        let path = value.get("p").and_then(Value::as_str).unwrap_or("");
        let v = &value["v"];
        if path.is_empty() {
            // {"v":[...]}：裸数组（BATCH 补丁 / fragments 快照，按结构分型）。
            if let Some(items) = v.as_array() {
                return self.apply_bare_array(items, on_text, on_reasoning);
            }
            // {"v":"..."}：状态词或当前通道 token（官网轨迹 data:{"v":"用户"}）。
            if let Some(token) = v.as_str() {
                self.apply_bare_str(token, on_text, on_reasoning);
                return Ok(());
            }
            if let Some(token) = v
                .get("content")
                .or_else(|| v.get("text"))
                .and_then(Value::as_str)
            {
                self.append(self.token_channel, token, on_text, on_reasoning);
                return Ok(());
            }
            return Ok(());
        }

        // 3) patch：{"p":"...","o":"APPEND|SET|BATCH","v":...}。
        if path == "response" && value.get("o").and_then(Value::as_str) == Some("BATCH") {
            if let Some(items) = v.as_array() {
                for item in items {
                    if let Some(path) = item.get("p").and_then(Value::as_str) {
                        self.apply_response_patch(path, item, on_text, on_reasoning);
                    }
                }
            }
        } else if let Some(path) = path.strip_prefix("response/") {
            self.apply_response_patch(path, value, on_text, on_reasoning);
        }
        Ok(())
    }

    /// 裸字符串帧：状态词走状态观察，其余是当前通道 token
    ///（官网轨迹：data:{"v":"用户"} 与 data:"FINISHED" 两种形态）。
    fn apply_bare_str(&mut self, text: &str, on_text: &OnText, on_reasoning: &OnReasoning) {
        if matches!(
            text,
            "FINISHED" | "WIP" | "INCOMPLETE" | "AUTO_CONTINUE" | "CONTENT_FILTER"
        ) {
            self.observe_status(Some(text));
            return;
        }
        self.append(self.token_channel, text, on_text, on_reasoning);
    }

    /// 裸数组帧按元素结构分型（2026-12-04 官网轨迹）：
    /// a) 元素全带非空字符串 "p" → BATCH 补丁；b) 元素全带 fragment "type" →
    /// fragments 快照（THINK 定稿 + 通道随最后片段切换）；空数组/混合/未知
    /// 形状整帧丢弃且**不动通道**——宁可少渲染，不能把思考当正文。
    fn apply_bare_array(
        &mut self,
        items: &[Value],
        on_text: &OnText,
        on_reasoning: &OnReasoning,
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let is_patch = |item: &Value| {
            item.get("p")
                .and_then(Value::as_str)
                .is_some_and(|path| !path.is_empty())
                && item.get("v").is_some()
        };
        let is_known_fragment =
            |item: &Value| FragmentKind::from_fragment(item) != FragmentKind::Ignored;
        if items.iter().all(is_patch) {
            for item in items {
                if let Some(path) = item.get("p").and_then(Value::as_str) {
                    self.apply_response_patch(path, item, on_text, on_reasoning);
                }
            }
            return Ok(());
        }
        // fragments 快照：没有补丁元素、且至少一个已知类型片段。混入未知
        // 类型（如 METADATA）跳过聚合；全未知的数组整帧丢弃、不动通道。
        if !items.iter().any(is_patch) && items.iter().any(is_known_fragment) {
            self.apply_fragments_snapshot(items, on_text, on_reasoning);
        }
        Ok(())
    }

    /// fragments 权威聚合（包裹快照 / SET / 裸数组快照共用）：思考与正文按
    /// 类型分别汇总后走 emit_snapshot（快照增量回调）；通道切到**最后一个**
    /// 片段的类型——官网 fragments SET 帧 [THINK 全文, RESPONSE 开头] 之后
    /// 的裸 token 全是正文（2026-12-04 轨迹帧 86–102）。
    fn apply_fragments_snapshot(
        &mut self,
        fragments: &[Value],
        on_text: &OnText,
        on_reasoning: &OnReasoning,
    ) {
        // 全未知片段（r3 可后续 P1）：快照不可信，保留已有正文/思考与通道，
        // 不能用空聚合清空已收内容。
        if !fragments
            .iter()
            .any(|fragment| FragmentKind::from_fragment(fragment) != FragmentKind::Ignored)
        {
            return;
        }
        let mut text = String::new();
        let mut reasoning = String::new();
        // 通道/last 只随**已知类型**片段前进（未知类型跳过不擦状态）。
        let mut last = self.last_fragment;
        for fragment in fragments {
            let kind = FragmentKind::from_fragment(fragment);
            if kind == FragmentKind::Ignored {
                continue;
            }
            last = kind;
            let content = fragment
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("");
            match last {
                FragmentKind::Think => reasoning.push_str(content),
                FragmentKind::Response => text.push_str(content),
                FragmentKind::Ignored => {}
            }
        }
        self.emit_snapshot(text, reasoning, on_text, on_reasoning);
        self.last_fragment = last;
        self.token_channel = last;
    }

    fn apply_response_patch(
        &mut self,
        path: &str,
        patch: &Value,
        on_text: &OnText,
        on_reasoning: &OnReasoning,
    ) {
        let op = patch.get("o").and_then(Value::as_str).unwrap_or("");
        let v = &patch["v"];
        match (path, op) {
            ("fragments", "APPEND") => {
                if let Some(fragments) = v.as_array() {
                    for fragment in fragments {
                        self.last_fragment = FragmentKind::from_fragment(fragment);
                        self.token_channel = self.last_fragment;
                        if let Some(content) = fragment.get("content").and_then(Value::as_str) {
                            self.append(self.last_fragment, content, on_text, on_reasoning);
                        }
                    }
                }
            }
            // SET / 无 o 字段（官网轨迹帧 86：{"p":"response/fragments",
            // "v":[THINK 全文, RESPONSE 开头]}）——THINK 定稿 + 通道切换的
            // 唯一信号，此前落进默认分支被丢弃，导致后续答案 token 全进思考流。
            ("fragments", "" | "SET") => {
                if let Some(fragments) = v.as_array() {
                    self.apply_fragments_snapshot(fragments, on_text, on_reasoning);
                }
            }
            ("content" | "thinking_content", "APPEND" | "SET" | "") => {
                if let Some(content) = v.as_str() {
                    let is_answer = path == "content";
                    self.token_channel = if is_answer {
                        FragmentKind::Response
                    } else {
                        FragmentKind::Think
                    };
                    if op == "SET" {
                        let (text, reasoning) = if is_answer {
                            (
                                content.to_owned(),
                                self.reasoning.clone().unwrap_or_default(),
                            )
                        } else {
                            (self.text.clone(), content.to_owned())
                        };
                        self.emit_snapshot(text, reasoning, on_text, on_reasoning);
                    } else {
                        self.append(self.token_channel, content, on_text, on_reasoning);
                    }
                }
            }
            ("fragments/-1/content", "APPEND" | "") => {
                if let Some(token) = v.as_str() {
                    self.token_channel = self.last_fragment;
                    self.append(self.last_fragment, token, on_text, on_reasoning);
                }
            }
            ("status" | "quasi_status", _) => self.observe_status(v.as_str()),
            ("accumulated_token_usage", _) => {
                if let Some(total) = v.as_u64() {
                    self.usage = Some(rclaw_core::TokenUsage {
                        prompt_tokens: 0,
                        completion_tokens: total,
                        total_tokens: total,
                        ..Default::default()
                    });
                }
            }
            _ => {}
        }
    }

    fn append(
        &mut self,
        kind: FragmentKind,
        token: &str,
        on_text: &OnText,
        on_reasoning: &OnReasoning,
    ) {
        if token.is_empty() {
            return;
        }
        match kind {
            FragmentKind::Think => {
                self.reasoning
                    .get_or_insert_with(String::new)
                    .push_str(token);
                self.emitted_reasoning.push_str(token);
                on_reasoning(token);
            }
            FragmentKind::Response => {
                self.text.push_str(token);
                self.emitted_text.push_str(token);
                on_text(token);
            }
            FragmentKind::Ignored => {}
        }
    }

    fn emit_snapshot(
        &mut self,
        text: String,
        reasoning: String,
        on_text: &OnText,
        on_reasoning: &OnReasoning,
    ) {
        // 快照是权威值：只把相对**已外发内容**的新增后缀推给回调（前缀扩展）。
        // 服务端改写/重放（非扩展，含只含 RESPONSE 的清空帧）时不重发——旧实现
        // 会把整段内容当增量再发一次，直播思考块随之原样重复；这里只更新权威
        // 值（落库用），直播视图由运行时轮末的整段快照覆盖收敛。
        if let Some(suffix) = text.strip_prefix(self.emitted_text.as_str()) {
            if !suffix.is_empty() {
                on_text(suffix);
            }
            self.emitted_text = text.clone();
        }
        self.text = text;
        if let Some(suffix) = reasoning.strip_prefix(self.emitted_reasoning.as_str()) {
            if !suffix.is_empty() {
                on_reasoning(suffix);
            }
            self.emitted_reasoning = reasoning.clone();
        }
        self.reasoning = (!reasoning.is_empty()).then_some(reasoning);
    }

    fn observe_status(&mut self, status: Option<&str>) {
        match status.unwrap_or("") {
            "FINISHED" => self.finished = true,
            "CONTENT_FILTER" => {
                self.business_error = true;
                self.error = Some(crate::web::WebErrorKind::Forbidden);
                self.vendor_stop = Some("content_filter".to_string());
            }
            "INCOMPLETE" | "AUTO_CONTINUE" => {
                self.vendor_stop = Some("length".to_string());
            }
            _ => {}
        }
    }
}

async fn create_session(provider: &WebProvider, token: &str) -> Result<String> {
    provider.check_active()?;
    provider.check_active()?;
    let response = provider
        .client()
        .post(format!("{BASE}/api/v0/chat_session/create"))
        .headers(headers(provider, token, None)?)
        .json(&json!({"character_id": null}))
        .send_with_cancel(provider.cancel_ref())
        .await?;
    let response = sse::ensure_success(response, "DeepSeek").await?;
    let body = sse::read_capped_body(response, 64 * 1024).await;
    let data = parse_envelope(&body)?;
    data.get("chat_session")
        .and_then(|session| session.get("id"))
        .or_else(|| data.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| LlmError::BadResponse("DeepSeek 未返回 chat_session_id".to_string()))
}

async fn upload_file(provider: &WebProvider, token: &str, media: &WebMedia) -> Result<String> {
    provider.check_active()?;
    let pow = pow_header(provider, token, POW_TARGET_UPLOAD).await?;
    let part = reqwest::multipart::Part::bytes(media.bytes.clone())
        .file_name(media.name.clone())
        .mime_str(&media.mime)
        .map_err(|error| LlmError::Config(format!("附件 MIME 非法：{error}")))?;
    let form = reqwest::multipart::Form::new().part("file", part);
    let mut map = upload_headers(provider, token, Some(pow))?;
    map.insert(
        "x-model-type",
        reqwest::header::HeaderValue::from_static("vision"),
    );
    map.insert(
        "x-file-size",
        reqwest::header::HeaderValue::from_str(&media.bytes.len().to_string())
            .map_err(|error| LlmError::Config(format!("附件大小头非法：{error}")))?,
    );
    map.insert(
        "x-thinking-enabled",
        reqwest::header::HeaderValue::from_static("1"),
    );
    provider.check_active()?;
    let response = provider
        .client()
        .post(format!("{BASE}{POW_TARGET_UPLOAD}"))
        .headers(map)
        .multipart(form)
        .send_with_cancel(provider.cancel_ref())
        .await?;
    let response = sse::ensure_success(response, "DeepSeek").await?;
    let body = sse::read_capped_body(response, 256 * 1024).await;
    let data = parse_envelope(&body)?;
    data.get("id")
        .or_else(|| data.get("file_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| LlmError::BadResponse("DeepSeek 上传未返回 file_id".to_string()))
}

async fn wait_file_ready(provider: &WebProvider, token: &str, file_id: &str) -> Result<()> {
    provider.check_active()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut delay = Duration::from_millis(500);
    loop {
        provider.check_active()?;
        let response = provider
            .client()
            .get(format!("{BASE}/api/v0/file/fetch_files"))
            .query(&[("file_ids", file_id)])
            .headers(upload_headers(provider, token, None)?)
            .send_with_cancel(provider.cancel_ref())
            .await?;
        let response = sse::ensure_success(response, "DeepSeek").await?;
        let body = sse::read_capped_body(response, 256 * 1024).await;
        let data = parse_envelope(&body)?;
        let status = data
            .get("files")
            .and_then(Value::as_array)
            .and_then(|files| files.first())
            .and_then(|file| file.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match status {
            "SUCCESS" => return Ok(()),
            "PARSING" => {}
            other => {
                return Err(LlmError::BadResponse(format!(
                    "DeepSeek 附件解析失败（status={other}）"
                )))
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(LlmError::BadResponse(
                "DeepSeek 附件解析超时（60s）".to_string(),
            ));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

/// 上传/文件状态端点只允许 token（§17.2/§19.2）：剥离聊天 cookie 与 hif 头。
fn upload_headers(
    provider: &WebProvider,
    token: &str,
    pow: Option<String>,
) -> Result<reqwest::header::HeaderMap> {
    let mut map = headers(provider, token, pow)?;
    map.remove(reqwest::header::COOKIE);
    map.remove("x-hif-dliq");
    map.remove("x-hif-leim");
    Ok(map)
}

fn headers(
    provider: &WebProvider,
    token: &str,
    pow: Option<String>,
) -> Result<reqwest::header::HeaderMap> {
    let mut map = reqwest::header::HeaderMap::new();
    let mut insert = |name: &'static str, value: &str| {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            map.insert(name, value);
        }
    };
    insert("authorization", &format!("Bearer {token}"));
    insert("accept", "*/*");
    insert("origin", BASE);
    insert("referer", &format!("{BASE}/"));
    insert("user-agent", UA);
    insert("x-app-version", "2.0.0");
    insert("x-client-version", "2.0.3");
    insert("x-client-platform", "web");
    insert("x-client-locale", "en_US");
    insert("x-client-bundle-id", "com.deepseek.chat");
    insert("x-client-timezone-offset", "28800");
    if let Some(cookie) = provider.credential().get("cookie") {
        insert("cookie", cookie);
    }
    if let Some(value) = provider.credential().get("hif_dliq") {
        insert("x-hif-dliq", value);
    }
    if let Some(value) = provider.credential().get("hif_leim") {
        insert("x-hif-leim", value);
    }
    if let Some(pow) = pow {
        insert("x-ds-pow-response", &pow);
    }
    Ok(map)
}

fn parse_envelope(body: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(body)
        .map_err(|_| LlmError::BadResponse("DeepSeek 返回非 JSON 信封".to_string()))?;
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        return Err(match code {
            40002 | 40003 => LlmError::Config(format!("DeepSeek 登录已失效（{code}），请重新登录")),
            _ => LlmError::BadStatus {
                status: 200,
                body: format!("deepseek_code_{code}"),
            },
        });
    }
    let data = value.get("data").cloned().unwrap_or(Value::Null);
    let biz_code = data.get("biz_code").and_then(Value::as_i64).unwrap_or(0);
    if biz_code != 0 {
        return Err(LlmError::Config(format!("DeepSeek 业务错误（{biz_code}）")));
    }
    Ok(data.get("biz_data").cloned().unwrap_or(Value::Null))
}

// ---------------------------------------------------------------------------
// Proof of Work: DeepSeekHashV1 = SHA3-256 with Keccak-p[1600] rounds 1..23
// ---------------------------------------------------------------------------

async fn pow_header(provider: &WebProvider, token: &str, target_path: &str) -> Result<String> {
    provider.check_active()?;
    provider.check_active()?;
    let response = provider
        .client()
        .post(format!("{BASE}/api/v0/chat/create_pow_challenge"))
        .headers(headers(provider, token, None)?)
        .json(&json!({"target_path": target_path}))
        .send_with_cancel(provider.cancel_ref())
        .await?;
    let response = sse::ensure_success(response, "DeepSeek").await?;
    let body = sse::read_capped_body(response, 64 * 1024).await;
    let data = parse_envelope(&body)?;
    let challenge = data
        .get("challenge")
        .ok_or_else(|| LlmError::BadResponse("DeepSeek PoW 缺少 challenge".to_string()))?;
    let algorithm = challenge
        .get("algorithm")
        .and_then(Value::as_str)
        .unwrap_or("");
    if algorithm != "DeepSeekHashV1" {
        return Err(LlmError::BadResponse(format!(
            "DeepSeek PoW 算法不受支持：{algorithm}"
        )));
    }
    let salt = challenge
        .get("salt")
        .and_then(Value::as_str)
        .ok_or_else(|| LlmError::BadResponse("DeepSeek PoW 缺少 salt".to_string()))?;
    let challenge_hex = challenge
        .get("challenge")
        .and_then(Value::as_str)
        .ok_or_else(|| LlmError::BadResponse("DeepSeek PoW 缺少 challenge 值".to_string()))?;
    let target = hex_decode(challenge_hex)
        .ok_or_else(|| LlmError::BadResponse("DeepSeek PoW challenge 非 hex".to_string()))?;
    let signature = challenge
        .get("signature")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expire_at = challenge
        .get("expire_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let difficulty = challenge
        .get("difficulty")
        .and_then(Value::as_u64)
        .unwrap_or(144_000);
    let target_path = challenge
        .get("target_path")
        .and_then(Value::as_str)
        .unwrap_or(target_path);

    let answer = solve(salt, expire_at, difficulty, &target)
        .ok_or_else(|| LlmError::BadResponse("DeepSeek PoW 在难度上限内未找到解".to_string()))?;
    let payload = json!({
        "algorithm": algorithm,
        "challenge": challenge_hex,
        "salt": salt,
        "answer": answer,
        "signature": signature,
        "target_path": target_path,
    });
    Ok(base64::engine::general_purpose::STANDARD.encode(payload.to_string()))
}

/// 在 `[0, difficulty)` 内寻找 `hash(salt_expireAt_n) == target`。
pub(crate) fn solve(salt: &str, expire_at: i64, difficulty: u64, target: &[u8]) -> Option<u64> {
    let prefix = format!("{salt}_{expire_at}_");
    // 前缀先吸收一次，每个候选只重新吸收十进制尾串与 padding。
    let mut base = Sponge::new();
    base.absorb(&prefix.into_bytes());
    for answer in 0..difficulty {
        let mut sponge = base.clone();
        sponge.absorb(&answer.to_string().into_bytes());
        let digest = sponge.finish();
        if digest == target {
            return Some(answer);
        }
    }
    None
}

#[derive(Clone)]
struct Sponge {
    state: [u64; 25],
    buffer: Vec<u8>,
}

impl Sponge {
    fn new() -> Self {
        Sponge {
            state: [0u64; 25],
            buffer: Vec::new(),
        }
    }

    fn absorb(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
        while self.buffer.len() >= RATE {
            let block: Vec<u8> = self.buffer.drain(..RATE).collect();
            absorb_block(&mut self.state, &block);
            keccak_f1600(&mut self.state, 1..24);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        let mut block = self.buffer;
        let rem = block.len();
        block.resize(RATE, 0);
        block[rem] ^= 0x06;
        block[RATE - 1] ^= 0x80;
        absorb_block(&mut self.state, &block);
        keccak_f1600(&mut self.state, 1..24);
        let mut out = Vec::with_capacity(32);
        for lane in self.state.iter().take(4) {
            out.extend_from_slice(&lane.to_le_bytes());
        }
        out
    }
}

const RATE: usize = 136;

fn absorb_block(state: &mut [u64; 25], block: &[u8]) {
    for (index, chunk) in block.chunks_exact(8).enumerate() {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(chunk);
        state[index] ^= u64::from_le_bytes(bytes);
    }
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks_exact(2) {
        let high = hex_nibble(pair[0])?;
        let low = hex_nibble(pair[1])?;
        out.push((high << 4) | low);
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const RC: [u64; 24] = [
    0x0000000000000001,
    0x0000000000008082,
    0x800000000000808a,
    0x8000000080008000,
    0x000000000000808b,
    0x0000000080000001,
    0x8000000080008081,
    0x8000000000008009,
    0x000000000000008a,
    0x0000000000000088,
    0x0000000080008009,
    0x000000008000000a,
    0x000000008000808b,
    0x800000000000008b,
    0x8000000000008089,
    0x8000000000008003,
    0x8000000000008002,
    0x8000000000000080,
    0x000000000000800a,
    0x800000008000000a,
    0x8000000080008081,
    0x8000000000008080,
    0x0000000080000001,
    0x8000000080008008,
];

const RHO: [u32; 25] = [
    0, 1, 62, 28, 27, 36, 44, 6, 55, 20, 3, 10, 43, 25, 39, 41, 45, 15, 21, 8, 18, 2, 61, 56, 14,
];

fn keccak_f1600(state: &mut [u64; 25], rounds: std::ops::Range<usize>) {
    for round in rounds {
        // theta
        let mut c = [0u64; 5];
        for x in 0..5 {
            c[x] = state[x] ^ state[x + 5] ^ state[x + 10] ^ state[x + 15] ^ state[x + 20];
        }
        let mut d = [0u64; 5];
        for x in 0..5 {
            d[x] = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
        }
        for y in 0..5 {
            for x in 0..5 {
                state[x + 5 * y] ^= d[x];
            }
        }
        // rho + pi
        let mut b = [0u64; 25];
        for y in 0..5 {
            for x in 0..5 {
                let index = x + 5 * y;
                b[y + 5 * ((2 * x + 3 * y) % 5)] = state[index].rotate_left(RHO[index]);
            }
        }
        // chi
        for y in 0..5 {
            for x in 0..5 {
                state[x + 5 * y] =
                    b[x + 5 * y] ^ ((!b[(x + 1) % 5 + 5 * y]) & b[(x + 2) % 5 + 5 * y]);
            }
        }
        // iota
        state[0] ^= RC[round];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_response_appends_to_answer_after_thinking() {
        let mut state = StreamState::default();
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        for frame in [
            json!({"v":{"response":{"fragments":[{"type":"THINK","content":"thinking"}]}}}),
            json!({"p":"response","o":"BATCH","v":[
                {"p":"fragments","o":"APPEND","v":[{"type":"RESPONSE","content":"O"}]}
            ]}),
            json!({"p":"response/fragments/-1/content","v":"K"}),
            json!({"v":"!"}),
            json!({"p":"response","o":"BATCH","v":[{"p":"status","o":"SET","v":"FINISHED"}]}),
        ] {
            state.apply(&frame, &on_text, &on_reasoning).unwrap();
        }
        assert!(state.finished);
        assert_eq!(state.text, "OK!");
        assert_eq!(state.reasoning.as_deref(), Some("thinking"));

        state
            .apply(
                &json!({"v":{"response":{"fragments":[{"type":"RESPONSE","content":"OK!"}]}}}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert!(state.reasoning.is_none());
    }

    #[test]
    fn direct_content_patch_switches_from_thinking_to_answer() {
        let mut state = StreamState::default();
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        for frame in [
            json!({"p":"response/fragments","o":"APPEND","v":[{"type":"THINK","content":"obsolete"}]}),
            json!({"p":"response/thinking_content","o":"SET","v":"thinking"}),
            json!({"p":"response/content","o":"SET","v":"O"}),
            json!({"v":"K"}),
            json!({"p":"response/fragments/-1/content","v":" continued"}),
        ] {
            state.apply(&frame, &on_text, &on_reasoning).unwrap();
        }
        assert_eq!(state.text, "OK");
        assert_eq!(state.reasoning.as_deref(), Some("thinking continued"));
    }

    /// 官网思考流（2026-12-04 真实轨迹）：token 全是裸帧，思考/正文切换只靠
    /// fragments 定稿快照；结尾是裸数组 BATCH + 裸字符串 FINISHED。
    #[test]
    fn official_thinking_wire_sequence_splits_reasoning_and_text() {
        // 2026-12-04 官网轨迹（107 帧压缩为语义帧）：思考 token 是
        // {"v":…} 裸值包，THINK 定稿+通道切换信号是 response/fragments
        // SET（无 o 字段），答案前缀已在 SET 帧里，之后 -1/content APPEND
        // 与裸 token 继续正文，FINISHED 由 response/status SET 收尾。
        let text_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reasoning_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let tl = text_log.clone();
        let rl = reasoning_log.clone();
        let on_text: OnText = std::sync::Arc::new(move |token| {
            tl.lock().unwrap().push(token.to_string());
        });
        let on_reasoning: OnReasoning = std::sync::Arc::new(move |token| {
            rl.lock().unwrap().push(token.to_string());
        });
        let mut state = StreamState::default();
        for frame in [
            json!({"v":{"response":{"message_id":6,"parent_id":5,"role":"ASSISTANT",
                "thinking_enabled":true,"status":"WIP","fragments":[
                {"id":2,"type":"THINK","content":"我们需要"}]}}}),
            json!({"p":"response/fragments/-1/content","o":"APPEND","v":"回答"}),
            json!({"v":"用户"}),      // 思考裸 token
            json!({"v":0.858936137}), // elapsed_secs 采样
            json!({"p":"response/fragments/-1/elapsed_secs","o":"SET","v":0.858936137}),
            json!({"p":"response/fragments","v":[                   // THINK 定稿 + 通道切换
                {"id":2,"type":"THINK","content":"我们需要回答用户。",
                 "elapsed_secs":0.858936137,"references":[],"stage_id":1},
                {"id":3,"type":"RESPONSE","content":"你好",
                 "references":[],"stage_id":1}]}),
            json!({"p":"response/fragments/-1/content","o":"APPEND","v":"！"}),
            json!({"v":"很高兴见到你"}), // 正文裸 token
            json!({"p":"response","o":"BATCH","v":[
                {"p":"accumulated_token_usage","v":144},
                {"p":"quasi_status","v":"FINISHED"}]}),
            json!({"p":"response/status","o":"SET","v":"FINISHED"}),
        ] {
            state.apply(&frame, &on_text, &on_reasoning).unwrap();
        }
        assert!(state.finished);
        assert_eq!(state.text, "你好！很高兴见到你");
        assert_eq!(state.reasoning.as_deref(), Some("我们需要回答用户。"));
        assert_eq!(state.usage.map(|u| u.total_tokens), Some(144));
        // P1-05：快照增量必须进回调，且回调拼接 == 最终值（增量按 token
        // 分片，只有拼接才能证明实时订阅者收到完整流）。
        assert_eq!(text_log.lock().unwrap().concat(), "你好！很高兴见到你");
        assert_eq!(reasoning_log.lock().unwrap().concat(), "我们需要回答用户。");
    }

    #[test]
    fn raw_sse_named_events_survive_the_entry_filter() {
        // P0-01：官网所有数据帧挂在命名事件下（update_session 等）；入口
        // 过滤只认 message/空事件时整条流会被丢光。走真实 SSE 字节流验证。
        use crate::web::sse::{SseDecoder, SseLimits};
        let raw = "event: ready\r\ndata: {\"request_message_id\":5}\r\n\
                   \r\nevent: update_session\r\ndata: {\"v\":{\"response\":{\"status\":\"WIP\",\"fragments\":[{\"id\":2,\"type\":\"THINK\",\"content\":\"\"}]}}}\r\n\
                   \r\nevent: update_session\r\ndata: {\"v\":\"我们\"}\r\n\
                   \r\nevent: update_chat_status\r\ndata: {\"p\":\"response/status\",\"o\":\"SET\",\"v\":\"FINISHED\"}\r\n\
                   \r\nevent: close\r\ndata: {\"click_behavior\":\"none\"}\r\n\r\n";
        let mut decoder = SseDecoder::new(SseLimits::default());
        let events = decoder.push(raw.as_bytes()).unwrap();
        assert_eq!(events.len(), 5);
        let mut state = StreamState::default();
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        // 与生产共用同一事件入口（r2 P0-01）：白名单/关闭语义改动会让本
        // 测试同步失效，不会出现测试自备过滤器掩盖生产回归；按生产读流的
        // Control::Stop 退出（r3 P2）。
        for event in &events {
            match handle_event(&mut state, event, &on_text, &on_reasoning).unwrap() {
                Control::Stop => break,
                Control::Continue => {}
            }
        }
        assert!(state.finished);
        // 快照先到（fragments=[THINK]）→ 通道是思考，后续裸 token 进思考流。
        assert_eq!(state.text, "");
        assert_eq!(state.reasoning.as_deref(), Some("我们"));
    }

    #[test]
    fn close_without_finished_is_not_success() {
        // r2 P1-08：close 只是传输关闭信号；只有部分正文、没有 FINISHED 时
        // 不得当成功提交（chat() 归约里 close_seen && !finished →
        // TransportClosed）。
        let mut state = StreamState::default();
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        let event = |name: &str, data: &str| sse::SseEvent {
            event: name.to_string(),
            data: data.to_string(),
        };
        handle_event(
            &mut state,
            &event("update_session", r#"{"v":"部分正文"}"#),
            &on_text,
            &on_reasoning,
        )
        .unwrap();
        assert_eq!(state.text, "部分正文");
        let control =
            handle_event(&mut state, &event("close", "{}"), &on_text, &on_reasoning).unwrap();
        // close 终止读流（生产读流在 Stop 处结束，归约见 chat() 尾部：
        // close_seen && !finished → TransportClosed，部分正文不当成功）。
        assert_eq!(control, Control::Stop);
        assert!(state.close_seen);
        assert!(!state.finished);
    }

    #[test]
    fn all_unknown_fragment_snapshots_keep_state() {
        // r3 可后续 P1 残留：包裹快照 / fragments SET 全未知片段时不得清空
        // 已收正文/思考。
        let mut state = StreamState::default();
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        state
            .apply(&json!({"v":"已收正文"}), &on_text, &on_reasoning)
            .unwrap();
        state
            .apply(
                &json!({"p":"response/fragments","v":[{"type":"UNKNOWN","content":"x"}]}),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        state
            .apply(&json!({"v":"更多"}), &on_text, &on_reasoning)
            .unwrap();
        assert_eq!(state.text, "已收正文更多");
    }

    #[test]
    fn bare_top_level_values_fall_back_to_channel_semantics() {
        let mut state = StreamState {
            token_channel: FragmentKind::Think,
            ..Default::default()
        };
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        state
            .apply(&json!("暗中思考"), &on_text, &on_reasoning)
            .unwrap();
        assert_eq!(state.reasoning.as_deref(), Some("暗中思考"));
        state.apply(&json!(0.5), &on_text, &on_reasoning).unwrap(); // 采样噪声
        state
            .apply(&json!("FINISHED"), &on_text, &on_reasoning)
            .unwrap();
        assert!(state.finished);
        assert_eq!(state.text, "");
    }

    #[test]
    fn unknown_or_mixed_bare_arrays_never_flip_the_channel() {
        let mut state = StreamState {
            token_channel: FragmentKind::Think,
            ..Default::default()
        };
        let on_text: OnText = std::sync::Arc::new(|_| {});
        let on_reasoning: OnReasoning = std::sync::Arc::new(|_| {});
        // 空/混合/未知数组：丢弃但不切通道。
        state.apply(&json!([]), &on_text, &on_reasoning).unwrap();
        state
            .apply(
                &json!([{"p":"x","v":1},{"type":"THINK","content":"y"}]),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        state
            .apply(&json!([{"foo":1}]), &on_text, &on_reasoning)
            .unwrap();
        // 只有 THINK 的定稿数组：通道保持思考（最后片段的类型），不是正文。
        state
            .apply(
                &json!([{"id":2,"type":"THINK","content":"思考定稿"}]),
                &on_text,
                &on_reasoning,
            )
            .unwrap();
        assert_eq!(state.text, "");
        assert_eq!(state.reasoning.as_deref(), Some("思考定稿"));
        state
            .apply(&json!({"v":"继续思考"}), &on_text, &on_reasoning)
            .unwrap();
        assert_eq!(state.reasoning.as_deref(), Some("思考定稿继续思考"));
        assert_eq!(state.text, "");
        assert!(!state.finished);
    }

    #[test]
    fn lowercase_fragment_types_are_recognized() {
        assert_eq!(
            FragmentKind::from_fragment(&json!({"type":"answer"})),
            FragmentKind::Response
        );
        assert_eq!(
            FragmentKind::from_fragment(&json!({"type":"think"})),
            FragmentKind::Think
        );
    }

    fn hash_hex(data: &[u8]) -> String {
        let mut sponge = Sponge::new();
        sponge.absorb(data);
        sponge
            .finish()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn deepseek_hash_v1_vectors() {
        assert_eq!(
            hash_hex(b""),
            "e594808bc5b7151ac160c6d39a02e0a8e261ed588578403099e3561dc40c26b3"
        );
        assert_eq!(
            hash_hex(b"abc"),
            "f841106c601ce9be9bc38525e90d4178d47f21dd8eb9f238fc55ffaa4ca94506"
        );
        assert_eq!(
            hash_hex(b"testsalt_1700000000_42"),
            "d4a2ea58c89e40887c933484868380c6f803eaa8dc53a3b9df8e431b921a4f09"
        );
    }

    #[test]
    fn solve_finds_known_answer() {
        let target =
            hex_decode("d4a2ea58c89e40887c933484868380c6f803eaa8dc53a3b9df8e431b921a4f09").unwrap();
        assert_eq!(solve("testsalt", 1_700_000_000, 1000, &target), Some(42));
    }

    #[test]
    fn envelope_errors_are_classified() {
        assert!(matches!(
            parse_envelope(r#"{"code":40003,"msg":"INVALID_TOKEN","data":null}"#),
            Err(LlmError::Config(_))
        ));
        assert!(
            parse_envelope(r#"{"code":0,"data":{"biz_code":0,"biz_data":{"id":"x"}}}"#).is_ok()
        );
    }
}
