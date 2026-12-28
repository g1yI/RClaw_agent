//! 免费网页模型的前端命令面（§14.1 / §21.2 / §22.2 / §23.1）。
//!
//! 凭据只在宿主内部流转；命令只返回非秘密状态。登录/验证窗口由宿主窗口负责，
//! 明文凭据不经过前端。

use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::State;

use rclaw_llm::web::{WebModel, WebVendor};
use rclaw_runtime::web_models::{CaptchaResolution, LoginState, WebModels};

use crate::state::AppState;

#[derive(Debug, Clone, Serialize)]
pub struct WebModelDto {
    pub canonical: String,
    pub vendor_model: String,
    pub label: String,
    pub vision: bool,
    pub files: bool,
    pub thinking_levels: Vec<String>,
    pub default_thinking: Option<String>,
    pub web_search: bool,
}

impl From<&WebModel> for WebModelDto {
    fn from(model: &WebModel) -> Self {
        WebModelDto {
            canonical: model.canonical.clone(),
            vendor_model: model.vendor_model.clone(),
            // R11 P2-01：label 是模型选择器的展示面；含配对码时用固定占位，
            // canonical 仍是选择值身份、不改。
            label: rclaw_store::redact::safe_display_text(&model.label, "未知模型").into_owned(),
            vision: model.vision,
            // R16-06：上传目的地规则未验收的厂商（当前 MiMo）对外按「无文件能力」
            // 展示——UI 不再放行附件选择，服务端 upload() 也已在 prepare 前拒绝。
            files: model.files && model.vendor() != WebVendor::Mimo,
            thinking_levels: model.thinking_levels.clone(),
            default_thinking: model.default_thinking.clone(),
            web_search: model.web_search,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WebVendorDto {
    pub id: String,
    pub label: String,
    pub badge: String,
    pub color: String,
    pub login_url: String,
    pub login_state: String,
    pub persistence: String,
    pub catalog_live: bool,
    pub catalog_stale: bool,
    /// 当前运行环境是否允许凭据录入（CSP 强制禁子帧 + 本地顶层文档）。
    pub entry_supported: bool,
    pub credential_generation: u64,
    pub models: Vec<WebModelDto>,
}

/// 受信主文档：最近一次「加载完成」的本地应用页 URL。
///
/// 敏感 IPC 只有在「当前 URL == 已加载完成的受信文档 URL」时才放行：
/// 导航中、被替换成外站、或还没加载出受信文档时一律拒绝（B12 的可行部分——
/// Tauri v2 的命令处理器不暴露请求级 frame/origin/文档代次，子帧隔离由启动期
/// CSP `frame-src 'none'` 强制）。
struct TrustedDoc {
    url: String,
    /// 本代文档的宿主随机挑战：只有 `Finished` 后经 `eval`（仅主帧）注入过、
    /// 且未被下一次导航撤销的文档才持有它（C2 的文档代次证明）。
    token: String,
    /// 注入时的宿主代次：Activity 重建/换代后旧挑战立即失效（R17 P1-01）。
    generation: u64,
    /// 注入时的文档代次：同代内发生导航后旧挑战立即失效（R18 P1-01）。
    epoch: u64,
    /// 注入时 WebView 的入口标签（main / main-N）：重建后旧标签的挑战不得
    /// 冒充当前入口（R33 P1）。
    label: String,
}

static TRUSTED_DOC: Mutex<Option<TrustedDoc>> = Mutex::new(None);

/// 文档注入序号（R21 P1-02）：并发的页面完成回调按「最后开始者」生效，
/// 不再用跨 `eval` 持有的互斥量（投递可能阻塞，持锁会拖住其它回调）。
static TRUSTED_DOC_INJECT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 撤销被一次导航覆盖的受信记录（同标签 + 撤销前 epoch），返回是否清除。
pub fn clear_trusted_document_if(label: &str, epoch: u64) {
    if let Ok(mut guard) = TRUSTED_DOC.lock() {
        if guard
            .as_ref()
            .is_some_and(|doc| doc.label == label && doc.epoch == epoch)
        {
            *guard = None;
        }
    }
}

/// 文档开始导航：撤销当前受信身份（导航期间的敏感 IPC 一律拒绝）。
pub fn clear_trusted_document() {
    if let Ok(mut guard) = TRUSTED_DOC.lock() {
        *guard = None;
    }
}

/// 记录一次受信文档加载完成：生成本代挑战并注入顶层文档。
///
/// - 注入走 `Webview::eval`：WebView2 的 ExecuteScript / Android 的
///   evaluateJavascript 都只在**主帧**执行，跨源子帧读不到；
/// - 注入失败则不留可用挑战（fail closed），后续敏感 IPC 全部拒绝。
pub fn mark_trusted_document<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    url: Option<&str>,
    expected_epoch: Option<u64>,
    only_if_missing: bool,
) -> bool {
    let Some(url) = url else {
        return false;
    };
    let label = webview.label().to_string();
    if !crate::c2_entry::is_main_or_pending_label(&label) {
        return false;
    }
    let Ok(parsed) = tauri::Url::parse(url) else {
        return false;
    };
    if !is_local_app_url(&parsed) {
        return false;
    }
    let token: String = rand::random::<[u8; 32]>()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let (seq, generation, epoch) = {
        let host = crate::c2_entry::host_guard();
        let epoch = expected_epoch.unwrap_or(host.doc_epoch);
        if expected_epoch.is_some_and(|expected| host.doc_epoch != expected) {
            return false;
        }
        if !crate::c2_entry::label_valid_locked(&host, &label) {
            return false;
        }
        let generation = host.current;
        let Ok(mut guard) = TRUSTED_DOC.lock() else {
            return false;
        };
        if !crate::c2_entry::label_valid_locked(&host, &label) || host.doc_epoch != epoch {
            return false;
        }
        // 补注入只在该文档尚无挑战时进行：正常 Finished 已登记时保持其记录
        //（R39 P1）。
        if only_if_missing
            && guard
                .as_ref()
                .is_some_and(|doc| doc.label == label && doc.epoch == epoch)
        {
            return false;
        }
        let seq = TRUSTED_DOC_INJECT_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        *guard = None;
        (seq, generation, epoch)
    };
    {
        let host = crate::c2_entry::host_guard();
        if host.current != generation
            || host.doc_epoch != epoch
            || !crate::c2_entry::label_valid_locked(&host, &label)
        {
            return false;
        }
    }
    let script = format!(
        "if (!window.__RCLAW_DOC_SEQ__ || window.__RCLAW_DOC_SEQ__ <= {seq}) {{          window.__RCLAW_DOC_SEQ__ = {seq}; window.__RCLAW_DOC_TOKEN__ = \"{token}\"; }}"
    );
    if webview.eval(script).is_err() {
        return false;
    }
    {
        let host = crate::c2_entry::host_guard();
        if host.current != generation || host.doc_epoch != epoch {
            return false;
        }
        let Ok(mut guard) = TRUSTED_DOC.lock() else {
            return false;
        };
        if TRUSTED_DOC_INJECT_SEQ.load(std::sync::atomic::Ordering::SeqCst) != seq
            || host.doc_epoch != epoch
            || expected_epoch.is_some_and(|expected| host.doc_epoch != expected)
            || !crate::c2_entry::label_valid_locked(&host, &label)
        {
            return false;
        }
        *guard = Some(TrustedDoc {
            url: url.to_string(),
            token,
            generation,
            epoch,
            label,
        });
    }
    true
}
/// 常量时间比较：长度先行，内容逐字节累积差异（不提前返回）。
fn proof_matches(expected: &str, provided: &str) -> bool {
    let (a, b) = (expected.as_bytes(), provided.as_bytes());
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b) {
        diff |= left ^ right;
    }
    diff == 0
}

/// 免费网页模型入口是否整体可用（C2：发布构建 + 平台阶段位 + 宿主建窗 + CSP）。
fn entry_supported() -> bool {
    crate::c2_entry::global_entry_supported()
}

/// 本地顶层文档：tauri:/asset: 协议或本机开发服务器。
fn is_local_app_url(url: &tauri::Url) -> bool {
    let host = url.host_str().unwrap_or("");
    match url.scheme() {
        // 生产打包页：tauri://localhost 或 asset://localhost（无端口）。
        "tauri" | "asset" => host == "localhost" && url.port().is_none(),
        "http" | "https" => {
            // 生产：http(s)://tauri.localhost；开发：localhost:1420（精确端口，且
            // 只在 debug 构建里允许——release 包不该有可用的 dev origin，C2）。
            (host == "tauri.localhost" && url.port().is_none())
                || (cfg!(debug_assertions)
                    && matches!(host, "localhost" | "127.0.0.1")
                    && url.port() == Some(1420))
        }
        _ => false,
    }
}

/// 受信文档的一次性快照：URL/标签/token/代次来自同一把锁。
struct TrustedSnapshot {
    url: String,
    label: String,
    token: String,
    generation: u64,
    epoch: u64,
}

fn trusted_document_snapshot_locked(
    guard: &std::sync::MutexGuard<'_, Option<TrustedDoc>>,
) -> Option<TrustedSnapshot> {
    guard.as_ref().map(|doc| TrustedSnapshot {
        url: doc.url.clone(),
        label: doc.label.clone(),
        token: doc.token.clone(),
        generation: doc.generation,
        epoch: doc.epoch,
    })
}

/// 统一文档门禁：主窗口（实际已提交标签）+ 本地顶层文档 + 同一份受信记录
/// 的 URL/标签/代次/挑战。HOST 身份核验与记录读取在同一临界区（固定锁序
/// HOST → TRUSTED_DOC；R35 P1）。
fn verify_document(webview: &tauri::Webview, proof: Option<&str>) -> Result<u64, String> {
    let url = webview
        .url()
        .map_err(|_| "无法确认调用文档来源".to_string())?;
    if !is_local_app_url(&url) {
        return Err("该操作仅允许本地应用页面调用".to_string());
    }
    let current = url.to_string();
    let (main, generation, epoch, snapshot) = {
        let host = crate::c2_entry::host_guard();
        let Some(main) = crate::c2_entry::entry_window_label_locked(&host) else {
            return Err("该操作仅允许主窗口调用".to_string());
        };
        let generation = host.current;
        let epoch = host.doc_epoch;
        let snapshot = TRUSTED_DOC
            .lock()
            .ok()
            .and_then(|guard| trusted_document_snapshot_locked(&guard));
        (main, generation, epoch, snapshot)
    };
    if webview.label() != main || webview.window().label() != main {
        return Err("该操作仅允许主窗口调用".to_string());
    }
    let snapshot = snapshot.ok_or_else(|| "受信文档尚未就绪或已变化，请刷新后重试".to_string())?;
    if snapshot.label != main || snapshot.url != current {
        return Err("受信文档尚未就绪或已变化，请刷新后重试".to_string());
    }
    // 挑战同时绑定宿主代次与文档代次：Activity 换代或同代导航后旧 token 即使
    // 晚到也不放行（R17/R18 P1-01）。
    if snapshot.generation != generation || snapshot.epoch != epoch {
        return Err("文档凭证缺失或已过期，请刷新后重试".to_string());
    }
    if let Some(proof) = proof {
        if !proof_matches(&snapshot.token, proof) {
            return Err("文档凭证缺失或已过期，请刷新后重试".to_string());
        }
    }
    Ok(snapshot.epoch)
}

/// 本代挑战 + 宿主代次（不含入口可用性）：入口文档握手命令自己就是「入口变为
/// 可用」的触发点，不能再要求 `global_entry_supported()`（其含 `host_ready()`，
/// 会与 `doc_confirmed` 自锁）。其余敏感命令走 [`require_proof`]。
/// 返回**核验过的文档代次**：握手命令必须把同一个 epoch 交给最终提交。
pub(crate) fn require_document_proof(webview: &tauri::Webview, proof: &str) -> Result<u64, String> {
    verify_document(webview, Some(proof))
}

/// 敏感命令的统一门禁：主窗口受信文档 + 本代挑战。
pub(crate) fn require_proof(webview: &tauri::Webview, proof: &str) -> Result<(), String> {
    if !crate::c2_entry::global_entry_supported() {
        return Err("unsupported：当前运行环境不允许免费网页模型入口".to_string());
    }
    verify_document(webview, Some(proof)).map(|_| ())
}

/// 本代文档是否有可用挑战（没有 = 敏感入口按不可用处理）。
fn document_proof_ready() -> bool {
    let host = crate::c2_entry::host_guard();
    let Some(label) = crate::c2_entry::entry_window_label_locked(&host) else {
        return false;
    };
    let generation = host.current;
    let epoch = host.doc_epoch;
    let Ok(guard) = TRUSTED_DOC.lock() else {
        return false;
    };
    guard.as_ref().is_some_and(|doc| {
        !doc.token.is_empty()
            && doc.label == label
            && doc.generation == generation
            && doc.epoch == epoch
    })
}

/// 指定标签与 epoch 是否已有当前受信文档（补载判据；HOST → TRUSTED_DOC 同临界区）。
pub fn trusted_document_is_current(label: &str, epoch: u64) -> bool {
    let host = crate::c2_entry::host_guard();
    if host.doc_epoch != epoch {
        return false;
    }
    let generation = host.current;
    let Ok(guard) = TRUSTED_DOC.lock() else {
        return false;
    };
    guard.as_ref().is_some_and(|doc| {
        !doc.token.is_empty()
            && doc.label == label
            && doc.generation == generation
            && doc.epoch == epoch
    })
}

fn models(state: &State<'_, AppState>) -> Result<Arc<WebModels>, String> {
    state
        .slash()
        .and_then(|slash| slash.web_models())
        .ok_or_else(|| "免费网页模型未启用".to_string())
}

/// 打包入口文档握手（R15 P1-01）：内嵌前端加载后调用，证明当前主 WebView 成功
/// 执行了打包资产的脚本。必须持有本代文档挑战（R17 P1-01：旧文档晚到的 IPC
/// 拿不到新 token），且仅发布构建、主窗口、入口 URL 可用。
#[tauri::command]
pub async fn c2_entry_ready(webview: tauri::Webview, proof: String) -> Result<(), String> {
    // 永久关闭优先于凭证核验（R21 P1-02）：缺 token / 文档未就绪时也必须能
    // 返回终态，前端据此停止重试；初始化中（CSP 未登记等）仍走后续 pending。
    if let Some(closed) = crate::c2_entry::entry_closed() {
        if cfg!(target_os = "android") {
            tracing::info!("C2 握手终止: {closed}");
        }
        return Err(closed);
    }
    // 挑战核验返回**核验时的**文档代次，原样交给最终提交：核验与提交之间
    // 开始的新导航（epoch 已推进）会因代次不等被拒（R19 P1-02）。
    let epoch = match require_document_proof(&webview, &proof) {
        Ok(epoch) => epoch,
        Err(error) => {
            if cfg!(target_os = "android") {
                tracing::info!("C2 握手未通过（凭证）: {error}");
            }
            return Err(error);
        }
    };
    let result = crate::c2_entry::confirm_entry_document(&webview, epoch);
    if cfg!(target_os = "android") {
        match &result {
            Ok(()) => tracing::info!("C2 握手通过: epoch={epoch}"),
            Err(error) => tracing::info!("C2 握手未通过: {error}"),
        }
    }
    result
}

/// 每个厂商的登录态、目录与全部模型（模型选择器/对比页/群聊创建共用）。
#[tauri::command]
pub async fn web_vendors(state: State<'_, AppState>) -> Result<Vec<WebVendorDto>, String> {
    let web = models(&state)?;
    // 一次快照喂给所有厂商：准入是全局事实，逐厂商重读只会把同一次调用拆成
    // 多个时间点的答案（R17 P1-02）。
    let entry_available = entry_supported() && document_proof_ready();
    Ok(WebVendor::ALL
        .into_iter()
        .map(|vendor| {
            let persistence = match web.persistence(vendor) {
                rclaw_llm::CredentialPersistence::Persistent => "persistent",
                rclaw_llm::CredentialPersistence::EphemeralOnly => "ephemeral_only",
                rclaw_llm::CredentialPersistence::Unavailable => "unavailable",
            };
            WebVendorDto {
                id: vendor.id().to_string(),
                label: vendor.label().to_string(),
                badge: vendor.badge().to_string(),
                color: vendor.color().to_string(),
                login_url: vendor.login_url().to_string(),
                // §19.2：无安全录入能力的环境统一报 `unsupported`（不再与实际
                // 凭据状态分开表达）；已保存的凭据仍可供聊天使用。
                login_state: if entry_available {
                    web.login_state(vendor).as_str().to_string()
                } else {
                    "unsupported".to_string()
                },
                persistence: persistence.to_string(),
                catalog_live: web.catalog_is_live(vendor),
                catalog_stale: web.catalog_stale(vendor),
                entry_supported: entry_available,
                credential_generation: web.generation(vendor),
                models: web.models(vendor).iter().map(WebModelDto::from).collect(),
            }
        })
        .collect())
}

/// 刷新某个厂商（或全部已登录厂商）的模型目录。
#[tauri::command]
pub async fn web_refresh_catalog(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    vendor: Option<String>,
) -> Result<Vec<String>, String> {
    crate::c2_entry::require_entry(&webview)?;
    let web = models(&state)?;
    let targets: Vec<WebVendor> = match vendor.as_deref() {
        Some(id) => vec![WebVendor::from_id(id).ok_or_else(|| format!("未知厂商 {id}"))?],
        None => WebVendor::ALL
            .into_iter()
            .filter(|vendor| web.login_state(*vendor) == LoginState::Ready)
            .collect(),
    };
    let mut errors = Vec::new();
    for vendor in targets {
        if let Err(error) = web.refresh_catalog(vendor).await {
            errors.push(format!("{}: {error}", vendor.label()));
        }
    }
    Ok(errors)
}

/// 宿主级清言手机登录设备 id（进程内 OnceLock）。首版只在验证码/登录请求
/// 中使用；凭据发布后随加密 store 持久化（重启沿用原 id，§33.6 大小写绑定）。
fn glm_phone_device_id() -> &'static str {
    static DEVICE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DEVICE.get_or_init(|| {
        // 32hex 大写（官方 app `w3.o()` 形状：UUID 去横线大写）。
        format!("{:032x}", rand::random::<u128>()).to_ascii_uppercase()
    })
}

/// 同号短信冷却表（进程内存；键为手机号 SHA-256 前缀，号码不落日志/盘）。
fn glm_sms_cooldown(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>> {
    static MAP: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

const GLM_SMS_COOLDOWN_SECS: u64 = 60;

/// 手机号内存键（SHA-256 前 16 hex；号码值不进入任何记录）。
fn glm_phone_key(phone: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(phone.as_bytes());
    let out = hasher.finalize();
    out.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// 清言手机号登录提交单许可（防同一验证码并发提交/重放）。
fn glm_login_gate() -> &'static tokio::sync::Semaphore {
    static GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Semaphore::new(1))
}

/// 发送清言登录短信验证码（方案 B；只在用户主动点击时发起）。
/// 返回下次可点间隔（秒）。错误码见 `glm_phone_error_code`（脱敏，无上游原文）。
#[tauri::command]
pub async fn web_glm_send_captcha(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    phone: String,
) -> Result<u64, String> {
    // 守卫错误统一固定码（r1-P1-3：本地文案不透传给 IPC；映射在 React 层）。
    crate::c2_entry::require_entry(&webview).map_err(|_| "entry_unavailable".to_string())?;
    require_proof(&webview, &proof).map_err(|_| "entry_unavailable".to_string())?;
    if !entry_supported() {
        return Err("entry_unavailable".to_string());
    }
    let web = models(&state).map_err(|_| "entry_unavailable".to_string())?;
    if matches!(
        web.persistence(WebVendor::Glm),
        rclaw_llm::web::credential::CredentialPersistence::Unavailable
    ) {
        return Err("entry_unavailable".to_string());
    }
    let phone = phone.trim().to_string();
    if phone.len() != 11 || !phone.chars().all(|c| c.is_ascii_digit()) || !phone.starts_with('1') {
        return Err("invalid_phone".to_string());
    }
    let device = glm_phone_device_id().to_string();
    let key = glm_phone_key(&phone);
    // 冷却检查与占位同一把短锁：一次点击只发一条请求；请求开始即设 60s，
    // 超时/429/响应丢失也保留倒计时（防重发已送达的短信）。条目值是
    // **截止时刻**：上游 429 的 Retry-After 比 60s 长时延长（r2-P1-3）。
    {
        let Ok(mut map) = glm_sms_cooldown().lock() else {
            return Err("entry_unavailable".to_string());
        };
        let now = std::time::Instant::now();
        // 冷却检查与占位同一把锁；顺手清掉已到期的条目。
        map.retain(|_, deadline| *deadline > now);
        if let Some(deadline) = map.get(&key) {
            return Err(format!(
                "rate_limited:{}",
                deadline.saturating_duration_since(now).as_secs().max(1)
            ));
        }
        // 占位（请求开始即设 60s；超时/429/响应丢失也保留倒计时）。
        map.insert(
            key.clone(),
            now + std::time::Duration::from_secs(GLM_SMS_COOLDOWN_SECS),
        );
    }
    match rclaw_llm::web::vendors::glm::send_login_captcha(&phone, &device).await {
        Ok(()) => Ok(GLM_SMS_COOLDOWN_SECS),
        Err(error) => {
            // r2-P1-3：上游 429 明确给出更长 Retry-After 时延长宿主同号锁
            // 并把剩余秒数回给前端（前端恢复倒计时）；否则占位 60s 先到期
            // 会立刻重发再吃 429。
            if let rclaw_llm::web::vendors::glm::GlmPhoneLoginError::RateLimited {
                retry_after_sec: Some(sec),
            } = &error
            {
                let extend = (*sec as u64).max(GLM_SMS_COOLDOWN_SECS);
                if extend > GLM_SMS_COOLDOWN_SECS {
                    if let Ok(mut map) = glm_sms_cooldown().lock() {
                        map.insert(
                            key,
                            std::time::Instant::now() + std::time::Duration::from_secs(extend),
                        );
                    }
                }
                return Err(format!("rate_limited:{extend}"));
            }
            Err(glm_phone_error_code(&error))
        }
    }
}

/// 提交短信验证码完成清言手机号登录（方案 B）。成功后凭据走现有加密
/// store/轮换屏障 CAS 保存，并异步刷新目录。
#[tauri::command]
pub async fn web_glm_phone_login(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    phone: String,
    code: String,
) -> Result<(), String> {
    crate::c2_entry::require_entry(&webview).map_err(|_| "entry_unavailable".to_string())?;
    require_proof(&webview, &proof).map_err(|_| "entry_unavailable".to_string())?;
    if !entry_supported() {
        return Err("entry_unavailable".to_string());
    }
    let phone = phone.trim().to_string();
    let code = code.trim().to_string();
    if phone.len() != 11 || !phone.chars().all(|c| c.is_ascii_digit()) || !phone.starts_with('1') {
        return Err("invalid_phone".to_string());
    }
    if code.is_empty() || !code.chars().all(|c| c.is_ascii_digit()) {
        return Err("invalid_code".to_string());
    }
    // 单许可：同一验证码不允许并发提交（后到直接拒绝，前端提示稍后再试）。
    let Ok(_permit) = glm_login_gate().try_acquire() else {
        return Err("busy".to_string());
    };
    // 守卫错误统一固定码（r2-P1-3：登录命令的裸 `?` 会把内部错误串透传 IPC）。
    let web = models(&state).map_err(|_| "entry_unavailable".to_string())?;
    let expected_generation = web.generation(WebVendor::Glm);
    let device = glm_phone_device_id().to_string();
    let credential = rclaw_llm::web::vendors::glm::phone_login(&phone, &code, &device)
        .await
        .map_err(|error| glm_phone_error_code(&error))?;
    // 网络返回后复查：入口/文档证明在 await 期间可能失效，不复查不发布。
    crate::c2_entry::require_entry(&webview).map_err(|_| "entry_unavailable".to_string())?;
    require_proof(&webview, &proof).map_err(|_| "entry_unavailable".to_string())?;
    web.save_login_credential_if(&credential, expected_generation)
        .await
        .map_err(|_| "save_failed".to_string())?;
    tauri::async_runtime::spawn(async move {
        let _ = web.refresh_catalog(WebVendor::Glm).await;
    });
    Ok(())
}

/// GlmPhoneLoginError → 固定错误码（脱敏；文案映射在 React 层）。
fn glm_phone_error_code(error: &rclaw_llm::web::vendors::glm::GlmPhoneLoginError) -> String {
    use rclaw_llm::web::vendors::glm::GlmPhoneLoginError as E;
    match error {
        E::CodeIncorrect => "code_incorrect".to_string(),
        E::CodeExpired => "code_expired".to_string(),
        E::RateLimited { .. } => "rate_limited:0".to_string(),
        E::ChallengeRequired => "challenge_required".to_string(),
        E::Network => "network".to_string(),
        E::Protocol => "protocol".to_string(),
        E::UnverifiedAccount(reason) => format!("unverified_account:{reason}"),
    }
}

/// 清除某厂商的本地凭据（验证失败/换账号）。
#[tauri::command]
pub async fn web_clear_credential(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    vendor: String,
) -> Result<(), String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    // C2 fail-closed：入口条件（发布构建/阶段/宿主/CSP）不满足时一并禁用。
    if !entry_supported() {
        return Err(
            "unsupported：当前构建/平台/宿主/CSP 不满足免费网页模型入口条件，凭据管理入口已禁用"
                .to_string(),
        );
    }
    let web = models(&state)?;
    let vendor = WebVendor::from_id(&vendor).ok_or_else(|| "未知厂商".to_string())?;
    web.clear_credential(vendor)
        .await
        .map_err(|error| error.to_string())
}

/// 会话的联网搜索开关（网页模型原生搜索或付费模型的搜索工具）。
#[tauri::command]
pub async fn chat_set_web_search(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    chat_id: String,
    enabled: bool,
    expected_provider: Option<String>,
    expected_model: Option<String>,
    expected_revision: Option<u64>,
) -> Result<rclaw_runtime::LlmState, String> {
    let slash = state
        .slash()
        .ok_or_else(|| "agent 尚未启动，无法修改搜索开关".to_string())?;
    let fallback = slash.current_config().ok();
    let next = slash.set_session_web_search_at(
        "desktop",
        &chat_id,
        enabled,
        expected_provider.as_deref(),
        expected_model.as_deref(),
        expected_revision,
        fallback.as_ref(),
    )?;
    use tauri::Emitter;
    let _ = app.emit(
        "llm_state_changed",
        serde_json::json!({ "chat_id": chat_id, "state": next }),
    );
    Ok(next)
}

/// 启动入口的统一回收（R20-04/R21-03/R22-04）：已退净的关闭记录、仍活动但
/// 进程已退出的登录会话、已关闭/已死亡的验证码窗口；验证码原发送按取消终结。
async fn reclaim_stale_auth(state: &State<'_, AppState>) -> Result<(), String> {
    // nativeInit 已完成初扫、既无外来会话也无本地占用时，无需排队执行
    // 三次阻塞任务。冷启动时任务池繁忙不应变成「上一轮登录窗口仍在退出」。
    // 两种开窗命令仍在启动前用 try_claim_web_auth 原子占槽。
    #[cfg(target_os = "android")]
    if rclaw_android::web_login_sweep_clear()
        && state
            .web_auth_owner
            .try_lock()
            .is_ok_and(|owner| owner.is_none())
    {
        return Ok(());
    }
    // 上一轮宿主的 :weblogin 进程仍在退出（R29-02/R30-03）：旧 singleTask 实例
    // 会把新 Intent 投递给旧实例（领取只在 onCreate），新握手永远等不到 PID。
    // 占槽前先补跑冷启动清扫（nativeInit 失败时在这里重试；仍失败 fail-closed
    // 返回可重试错误），再等待外来旧会话退净。
    // 入口建立**绝对截止**（R31-07/R33-07/R34-08）：补扫、外来重判与收尾的
    // 旧槽回收共用同一截止——截止提升到块外，放行前复查可见。
    #[cfg(target_os = "android")]
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    #[cfg(target_os = "android")]
    {
        // 补扫在工作线程做并收**同一截止**（R34-08：排队/迟启动的任务不再
        // 重新计时），重判按绝对截止传下。
        let sweep = tauri::async_runtime::spawn_blocking(move || {
            rclaw_android::sweep_web_login_artifacts_with_deadline(deadline)
        });
        match tokio::time::timeout(
            deadline.saturating_duration_since(std::time::Instant::now()),
            sweep,
        )
        .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(_))) => return Err("登录窗口状态扫描失败，请稍后重试".to_string()),
            Ok(Err(_)) => return Err("登录窗口状态重判失败，请稍后重试".to_string()),
            Err(_) => return Err("上一轮登录窗口仍在退出，请稍后重试".to_string()),
        }
        loop {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return Err("上一轮登录窗口仍在退出，请稍后重试".to_string());
            }
            let foreign: Vec<String> = tokio::time::timeout(
                // 不再加固定 200ms（R37-08）：等待本身收同一截止。
                deadline.saturating_duration_since(std::time::Instant::now()),
                {
                    tauri::async_runtime::spawn_blocking(move || {
                        rclaw_android::foreign_web_login_blockers_with_deadline(deadline)
                    })
                },
            )
            .await
            .map_err(|_| "上一轮登录窗口仍在退出，请稍后重试".to_string())?
            .map_err(|error| format!("登录窗口状态重判失败，请稍后重试: {error}"))?
            .map_err(|_| "登录窗口状态重判失败，请稍后重试".to_string())?
            .into_iter()
            .filter(|session| !state.web_login.session_registered(session))
            .collect();
            if foreign.is_empty() {
                // 放行前复查截止（R33-07）：预算耗尽不得宣告「已清净」。
                if deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
                {
                    return Err("上一轮登录窗口仍在退出，请稍后重试".to_string());
                }
                break;
            }
            // 轮询间隔按剩余时长截断（R37-08）。
            tokio::time::sleep(
                std::time::Duration::from_millis(100)
                    .min(deadline.saturating_duration_since(std::time::Instant::now())),
            )
            .await;
        }
    }
    // 外来清单清空后的本地回收（关闭重试 / 判死领取 / 验证码回收）整体按
    // **剩余预算**限时（R35-09）：这些步骤含独立等待、会话闸门与同步 I/O，
    // 超时即返回可重试错误且未占槽（在途 future 随丢弃安全收尾，闸门/锁经
    // Drop 释放）。
    #[cfg(target_os = "android")]
    let entry_deadline = deadline.saturating_duration_since(std::time::Instant::now());
    #[cfg(not(target_os = "android"))]
    let entry_deadline = std::time::Duration::from_secs(3);
    let reclaim_local = async {
        // 截止检查（R36-09）：每段开始前复查，过期不再开始新一段（未消费
        // 的登记留待重试；收尾的统一复查拒绝放行）。
        #[cfg(target_os = "android")]
        let expired = || {
            deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
        };
        #[cfg(not(target_os = "android"))]
        let expired = || false;
        // 桌面关闭重试在同一等待预算内完成（R24-06）：成功后就地消费 owner，
        // 不再把「这次启动仍被占用」推给用户重试。Android 按**入口剩余预算**
        // 等待（R36-09）。
        // 入口绝对截止原样传下（R38-10）：Android 判活/清证不再丢弃预算
        // 重新计时；桌面按剩余预算等待（统一收 deadline 形态）。
        #[cfg(not(target_os = "android"))]
        let retry_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        #[cfg(target_os = "android")]
        let retry_deadline = deadline;
        // R39-09：Android 判活/清证整段进持自有输入的阻塞任务（外层 Tokio
        // 超时不再被同步段卡住）；超时不消费（条目保留，下一轮重试）。
        #[cfg(target_os = "android")]
        let drained = {
            let closing = state.web_login.closing_handle();
            match tokio::time::timeout(
                retry_deadline.saturating_duration_since(std::time::Instant::now()),
                tauri::async_runtime::spawn_blocking(move || {
                    crate::web_login::WebLoginSessions::drain_closing_blocking(
                        closing,
                        retry_deadline,
                    )
                }),
            )
            .await
            {
                Ok(Ok(owners)) => owners,
                _ => Vec::new(),
            }
        };
        #[cfg(not(target_os = "android"))]
        let drained = state.web_login.retry_and_drain(retry_deadline).await;
        for stale in &drained {
            state.release_web_auth(stale);
        }
        // R40-06：owner 已按序放槽——撤下已消费（released）的关闭条目
        //（drain 只标记不删，等待方超时后条目仍可重读放槽）。
        state
            .web_login
            .remove_released_closing_with_deadline(&drained, retry_deadline);
        // 判死前先尝试领取已有终态（R26-04）：有结果就交给收口任务保存。
        // Android 把入口截止传下去（R36-09：候选筛选与逐条判活共用同一截止）。
        if !expired() {
            #[cfg(target_os = "android")]
            let dead_owners = state
                .web_login
                .reclaim_dead_with_deadline(models(state).ok(), deadline)
                .await;
            #[cfg(not(target_os = "android"))]
            let dead_owners = state.web_login.reclaim_dead(models(state).ok()).await;
            for stale in dead_owners {
                state.release_web_auth(&stale);
            }
        }
        // 终态提交在 reclaim_closed 的会话闸门内完成（R29-06）；这里只放槽。
        // Android 把入口截止传下去（R36-09：候选筛选/闸门/退净轮询共用）。
        if !expired() {
            if let Ok(web) = models(state) {
                #[cfg(target_os = "android")]
                let closed_prompts = state
                    .web_captcha
                    .reclaim_closed_with_deadline(&web, deadline)
                    .await;
                #[cfg(not(target_os = "android"))]
                let closed_prompts = state.web_captcha.reclaim_closed(&web).await;
                for prompt in closed_prompts {
                    state.release_web_auth(&format!("captcha:{prompt}"));
                }
            }
        }
    };
    tokio::time::timeout(entry_deadline, reclaim_local)
        .await
        .map_err(|_| "上一轮登录窗口仍在退出，请稍后重试".to_string())?;
    // 放行前最后复查四秒截止（R34-08）：外来清单清空后的旧槽回收仍含独立
    // 等待与同步 I/O，不得在预算耗尽后宣告「已清净」。
    #[cfg(target_os = "android")]
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return Err("上一轮登录窗口仍在退出，请稍后重试".to_string());
    }
    Ok(())
}

/// 打开某厂商的全自动登录窗口（独立可见 CDP + 临时 profile）。
#[tauri::command]
pub async fn web_login_start(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    vendor: String,
) -> Result<String, String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    // C2 fail-closed：入口条件（发布构建/阶段/宿主/CSP）不满足时登录入口一律 unsupported。
    if !entry_supported() {
        return Err(
            "unsupported：当前构建/平台/宿主/CSP 不满足免费网页模型入口条件，登录入口已禁用"
                .to_string(),
        );
    }
    // 启动入口先统一回收：已退净的旧登录槽 + 已关闭但上次退净失败的验证码窗口
    // （R20-04/R21-03）。必须在活动检查之前执行，否则会被旧残留永久挡住。
    reclaim_stale_auth(&state).await?;
    if state.web_captcha.android_active() {
        return Err("已有进行中的验证码窗口，请先完成或取消".to_string());
    }
    // 先确保模型运行时存在（未启动 agent 时无法保存凭据），并拒绝无法持久保存的设备。
    let web = models(&state)?;
    let vendor = WebVendor::from_id(&vendor).ok_or_else(|| "未知厂商".to_string())?;
    if matches!(
        web.persistence(vendor),
        rclaw_llm::web::credential::CredentialPersistence::Unavailable
    ) {
        return Err(
            "当前设备无法安全保存登录凭据（Keystore/私有目录不可用），登录入口已禁用".to_string(),
        );
    }
    // 宿主级启动槽：登录与验证码同一时刻只允许一个。先分配 UUID 再占槽，
    // 槽主人精确到本次登录（旧会话的迟到回调无法释放新槽，§23.3）。
    let uuid = format!(
        "lg-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        rand::random::<u32>()
    );
    let owner = format!("login:{uuid}");
    if !state.try_claim_web_auth(&owner) {
        return Err("已有进行中的登录/验证窗口，请先完成或取消".to_string());
    }
    let expected_generation = web.generation(vendor);
    // 起始 URL 在**占槽之后**解析（并发登录已被宿主槽拒绝，不存在旧请求晚到
    // 后继续开窗；解析总超时 5s，失败回落静态登录页——评审 r4 P1-03）。
    // Android 与桌面同源走 API 401 loginUrl 动态入口（桌面回站兜底已随本轮
    // 补齐——评审 r6 后用户指示桌面同样修复）。
    let start_url = crate::web_login::resolve_login_start_url(vendor).await;
    match state.web_login.start(
        &app,
        &state.home,
        vendor,
        expected_generation,
        uuid,
        owner.clone(),
        &start_url,
    ) {
        Ok(session) => Ok(session),
        Err(error) => {
            state.release_web_auth(&owner);
            Err(error)
        }
    }
}

/// 轮询登录窗口：完成即自动提取凭据、保存并刷新目录；只提交一次。
#[tauri::command]
pub async fn web_login_poll(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<crate::web_login::LoginPoll, String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    let web = models(&state)?;
    // 顺带收口「已退净」的关闭中会话（可能来自取消或更早的终态）；R41-04：
    // drain 重放 released 条目的 owner——统一放槽后撤下条目。
    let drained: Vec<String> = state.web_login.drain_finished();
    for owner in &drained {
        state.release_web_auth(owner);
    }
    state.web_login.remove_released_closing(&drained);
    let poll = state.web_login.poll(&web, &session_id).await;
    // 终态（含保存失败等 `Err`）与取消一样移交退净（R19-05/R25-08）：所有终态
    // 路径在撤销活动登记前已把 owner 交给宿主关闭表，这里只做统一消费。
    let terminal = match &poll {
        Ok(poll) => poll.state != "running",
        Err(_) => true,
    };
    if terminal {
        // 只有仍持有关闭条目的会话才等退净（R27-08）：缓存命中的终态其条目与
        // 见证可能早已消费，再等只会白等满预算。
        let pending_close = state.web_login.closing_owner(&session_id);
        #[cfg(target_os = "android")]
        {
            // Android：等 `:weblogin` 进程真实退出并由宿主清理完目录（最多 3s）。
            // 每轮复核条目是否已被消费（R28-09）：并发命令可能先一步消费见证，
            // 再等只会耗满预算。
            if pending_close.is_some() {
                for _ in 0..30 {
                    if state.web_login.closing_owner(&session_id).is_none() {
                        break;
                    }
                    if state.web_login.process_exited(&session_id) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = pending_close;
        }
        if let Some(owner) = state.web_login.consume_released(&session_id) {
            state.release_web_auth(&owner);
            // R43-02：放槽与撤表用**同一个 owner**——不再另查 closing_owner
            // （并发回收可能刚把条目标记 released，先撤表会让它丢失可重放
            // 的 owner）。
            state
                .web_login
                .remove_released_closing(std::slice::from_ref(&owner));
        }
    }
    poll
}

/// 取消登录窗口（关闭浏览器并删除临时 profile）。
#[tauri::command]
pub async fn web_login_cancel(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<bool, String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    let cancelled = state.web_login.cancel(&session_id).await;
    // 取消在移除活动登记前已交接 owner（R25-08）：有界等待退净后统一消费；
    // 超时未退净则条目留在关闭表里，由后续轮询/启动回收放槽。
    if cancelled {
        #[cfg(target_os = "android")]
        {
            for _ in 0..30 {
                if state.web_login.process_exited(&session_id) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        if let Some(owner) = state.web_login.consume_released(&session_id) {
            state.release_web_auth(&owner);
            // R43-02：放槽与撤表用**同一个 owner**——不再另查 closing_owner
            // （并发回收可能刚把条目标记 released，先撤表会让它丢失可重放
            // 的 owner）。
            state
                .web_login
                .remove_released_closing(std::slice::from_ref(&owner));
        }
    }
    Ok(cancelled)
}

/// 首次向某厂商外发本会话历史前的确认信息。
fn payload_digest(history_digest: &str, text: &str, media_sha256: &[String]) -> String {
    rclaw_llm::web::web_payload_digest(history_digest, text, media_sha256)
}

/// 附件摘要列表只接受完整 64 位十六进制 SHA-256：截断/非法项会让预览与确认按
/// 不同字节复用同一条授权（R14-08）。任一项非法即拒绝。
fn validate_media_digests(digests: Option<&Vec<String>>) -> Result<(), String> {
    let Some(list) = digests else {
        return Ok(());
    };
    for digest in list {
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("附件摘要格式非法，请重新附加后再发送".to_string());
        }
    }
    Ok(())
}

/// 按票核对「预检/确认」的点击时身份：record / 路由 / revision / 代际（§17.1/§18.1）。
///
/// 有票时一律以票为准：预览与确认必须与用户点击发送时看到的会话、模型、登录态
/// 完全相同，否则拒绝（不能显示/确认与点击不同的目的地）。
fn peek_ticket(
    state: &State<'_, AppState>,
    slash: &rclaw_runtime::SlashRegistry,
    chat_id: &str,
    ticket_id: Option<&str>,
) -> Result<Option<crate::state::SendTicket>, String> {
    let Some(ticket_id) = ticket_id.filter(|id| !id.trim().is_empty()) else {
        return Err("缺少发送凭证，请重新发送".to_string());
    };
    let now = chrono::Utc::now().timestamp();
    let ticket = state
        .send_tickets
        .lock()
        .map_err(|_| "发送凭证状态损坏".to_string())?
        .get(ticket_id)
        .cloned()
        .ok_or_else(|| "发送凭证已失效，请重新发送".to_string())?;
    if now - ticket.created_at > 600 || ticket.chat_id != chat_id {
        return Err("发送凭证已失效，请重新发送".to_string());
    }
    let identity = slash.session_selection_identity("desktop", chat_id)?;
    let canonical_now = match &identity {
        rclaw_runtime::SelectionIdentity::Web { canonical, .. } => canonical.clone(),
        _ => return Err("当前会话不是免费网页模型".to_string()),
    };
    if canonical_now != ticket.model {
        return Err("模型已切换，请重新发送".to_string());
    }
    if slash.session_revision_of("desktop", chat_id) != ticket.revision {
        return Err("模型状态已更新，请重新发送".to_string());
    }
    // 首发行（`None`）也要核对：签票时无记录、现在已有记录 → 票已过期。
    let session = state.session();
    let actual = match session {
        Some(session) => session
            .session_row_id("desktop", chat_id)
            .map_err(|error| format!("校验会话记录失败：{error}"))?,
        None => return Err("agent 尚未启动".to_string()),
    };
    if actual != ticket.record_id {
        return Err("会话记录已变化，请重新发送".to_string());
    }
    Ok(Some(ticket))
}

#[derive(Debug, Clone, Serialize)]
pub struct WebEgressStatusDto {
    /// `already_authorized` | `needs_new_authorization`（`retry` 由调用方按错误处理）。
    pub state: String,
    pub vendor: String,
    pub vendor_label: String,
    pub messages: usize,
    pub chars: usize,
    pub fingerprint: String,
    /// 服务端预览票据：确认时必须回传同一张（仅 needs_new_authorization 非空）。
    pub preview_id: String,
}

struct EgressSummary {
    vendor: String,
    vendor_label: String,
    messages: usize,
    chars: usize,
    fingerprint: String,
}

enum EgressEvaluation {
    /// 付费/默认：无需确认。
    NotWeb,
    /// 有效授权已建立：无需确认。
    Authorized(EgressSummary),
    /// 需要首次/新授权；第二个字段是已写入的预览票据（只读判定时为空）。
    Needs(EgressSummary, String),
    /// 具备可接管资格但 CAS 失配：本次不写预览、不授权，UI 应停止投递并保留草稿。
    Retry(EgressSummary),
}

/// 首次外发历史的统一判定（只读 status 与受保护 preview 共用）。
///
/// `allow_takeover` = 允许在厂商闸门内做代际接管并写预览；只读 status 传 `false`，
/// 保证「零写入」（不 `session_route`、不接管、不写预览）。web 路由的规范化只在
/// preview 里发生。
#[allow(clippy::too_many_arguments)]
fn evaluate_egress(
    state: &State<'_, AppState>,
    slash: &rclaw_runtime::SlashRegistry,
    chat_id: &str,
    text: Option<&str>,
    media_sha256: Option<&[String]>,
    ticket_id: Option<&str>,
    send_id: Option<&str>,
    allow_takeover: bool,
) -> Result<EgressEvaluation, String> {
    validate_media_digests(media_sha256.map(<[String]>::to_vec).as_ref())?;
    // 配对码先于任何预览/授权持久化（R12 P0-1）：status/preview 共用这一入口。
    if text
        .map(rclaw_store::redact::contains_pairing_code_in_chat_text)
        .unwrap_or(false)
    {
        return Err(
            "消息包含多端同步配对码，已拦截；配对码请只在「设置 → 多端同步」中使用".to_string(),
        );
    }
    // 只读身份分类：付费/默认直接返回，外观上不产生任何写入。
    match slash.session_selection_identity("desktop", chat_id)? {
        rclaw_runtime::SelectionIdentity::Web { canonical, .. } => {
            let web = models(state)?;
            let route = web.resolve(&canonical).ok_or_else(|| {
                format!(
                    "免费模型「{}」已不可用，请重新选择",
                    rclaw_store::redact::safe_display_text(&canonical, "未知模型")
                )
            })?;
            // 有票时预览必须绑定点击时的身份（记录/模型/版本/登录态），否则拒绝。
            // 只读 status 允许无票查询（R4 P1-02）；受保护 preview 必须具备有效票。
            let has_ticket = ticket_id.is_some_and(|id| !id.trim().is_empty());
            let ticket_peek = if has_ticket {
                peek_ticket(state, slash, chat_id, ticket_id)?
            } else if allow_takeover {
                return Err("缺少发送凭证，请重新发送".to_string());
            } else {
                None
            };
            if let Some(ticket) = ticket_peek.as_ref() {
                // R3 P1-07：请求 send_id 必须与服务端票面一致——预检/确认/提交
                // 必须围绕同一张票，不能拿另一张同文票的 id 借用授权。
                if ticket.send_id.as_deref() != send_id {
                    return Err("发送票据与本次请求不一致，请重新发送".to_string());
                }
                // 附件也必须在同一张票上（R17 P1-03）：status/preview/confirm 的
                // 请求 SHA 列表要与签票冻结的有序媒体描述一致，不能只拿客户端
                // 列表算一个投影摘要。旧格式票（没有 v2 信封）直接拒绝。
                let requested_hashes = media_sha256.unwrap_or(&[]);
                let ticket_media_ok = match ticket.media.as_deref() {
                    Some(media) => {
                        rclaw_runtime::web_models::media_signature_hashes(media).is_some_and(
                            |hashes| {
                                // SHA 大小写不敏感（暂存核对同口径，R18 P1-03）。
                                hashes.len() == requested_hashes.len()
                                    && hashes
                                        .iter()
                                        .zip(requested_hashes.iter())
                                        .all(|(left, right)| left.eq_ignore_ascii_case(right))
                            },
                        )
                    }
                    None => requested_hashes.is_empty(),
                };
                if !ticket_media_ok {
                    return Err("附件与发送凭证不一致，请重新发送并确认".to_string());
                }
            }
            // 普通会话游客/账号分流（r1-P0-2/7）：Glm 外发预览按聊天身份。
            let Some((credential_snapshot, generation)) =
                (if route.vendor() == rclaw_llm::web::WebVendor::Glm {
                    web.chat_credential_snapshot(route.vendor())
                } else {
                    web.credential_snapshot(route.vendor())
                })
            else {
                return Err("登录态不可用，请重新登录后再发送".to_string());
            };
            // 票面代际用**同一份凭据快照**的代际校验（R4 P1-02：避免两次读取夹代）。
            if let Some(ticket) = ticket_peek.as_ref() {
                if let Some(ticket_generation) = ticket.generation {
                    if ticket_generation != generation {
                        return Err("登录态已变化，请重新发送".to_string());
                    }
                }
            }
            // 票面指纹与发布身份来自**同一份快照**（r1-P0-3）：游客快照的
            // 指纹必须与租约/票据一致（glm-guest:<publish_id 前16>）；非 Glm
            // 厂商仍是账号指纹（与租约同源）。
            let fingerprint = rclaw_runtime::web_models::WebModels::send_identity_fingerprint(
                route.vendor(),
                &credential_snapshot,
            );
            let publish_id = rclaw_runtime::web_models::credential_publish_id(
                route.vendor(),
                &credential_snapshot,
            );
            let session = state.session().ok_or("agent 尚未启动")?;
            let history = session
                .web_history("desktop", chat_id)
                .map_err(|error| error.to_string())?;
            // 按实际投影（预算裁剪后）统计范围：用户看到的就是真正会外发的部分。
            // `/goal Set` 在 Web 轮使用确定性展开作为问题（R3 P1-05）：预览/确认
            // 与运行时必须投影同一份字节。
            let current_text_raw = text.unwrap_or("");
            let current_text_expanded =
                rclaw_runtime::turn::goal_expansion_of_text(current_text_raw);
            let current_text = current_text_expanded.as_deref().unwrap_or(current_text_raw);
            let current = rclaw_core::Message::plain(rclaw_core::Role::User, current_text);
            // 附件只影响 token 预算（按条数计），这里用等量占位描述符让预览与运行时
            // 得到**同一份**投影（A04）；媒体内容不参与投影摘要。
            let media_stub: Vec<rclaw_llm::web::projection::WebMedia> =
                (0..media_sha256.map(|list| list.len()).unwrap_or(0))
                    .map(|index| rclaw_llm::web::projection::WebMedia {
                        send_id: String::new(),
                        upload_id: format!("preview-{index}"),
                        attachment_id: String::new(),
                        name: String::new(),
                        mime: String::new(),
                        bytes: Vec::new(),
                    })
                    .collect();
            let max_input = route
                .context_length
                .saturating_sub(route.max_tokens as usize)
                .saturating_sub(512);
            let (messages, chars, projection_digest) = match rclaw_llm::web::projection::project(
                rclaw_llm::web::projection::WebChatInput {
                    reference: &[],
                    history: &history,
                    current: &current,
                    media: &media_stub,
                    max_input_tokens: max_input,
                    max_prompt_chars: rclaw_llm::web::projection::vendor_prompt_char_cap(
                        route.vendor(),
                    ),
                },
            ) {
                Ok(prompt) => {
                    let chars = prompt
                        .history
                        .iter()
                        .map(|turn| turn.content.chars().count())
                        .sum::<usize>()
                        + prompt.question.chars().count();
                    (
                        prompt.history.len(),
                        chars,
                        rclaw_llm::web::web_projection_digest(&prompt),
                    )
                }
                // 投影失败（超长/结构异常）不能当成「无需确认」放行普通投递。
                // 具体原因透传（本地固定文案，如「当前问题超过纯文本输入上限
                // 8000 字符」，r7-P2），不再统一覆盖成泛化提示。
                Err(error) => return Err(format!("无法计算外发范围：{error}；请精简消息后重试")),
            };
            let summary = EgressSummary {
                vendor: route.vendor().id().to_string(),
                vendor_label: route.vendor().label().to_string(),
                messages,
                chars,
                fingerprint: fingerprint.clone(),
            };
            // 「有没有历史要发」按**投影后**的历史判定（A04）：裁剪后为空时不需要确认。
            if messages == 0 {
                return Ok(EgressEvaluation::Authorized(summary));
            }
            let history_len = history.len();
            let history_digest = rclaw_llm::web::web_history_digest(&history);
            let payload_digest_content =
                payload_digest(&history_digest, current_text, media_sha256.unwrap_or(&[]));
            // 已确认且「首个确认轮已成功外发」+ 前缀/账号/代际仍一致 → 不再弹确认。
            // 未建立前不跳过：确认后新增的历史不能被借道首次外发。
            // 已建立授权且仍是**同一份持久凭据**才跳过确认（R20-02）：数字代际在重启后
            // 会重用，不能单独作证；跨重启时按与运行时相同的规则在凭据闸门内条件接管。
            let mut binding = slash.web_egress_binding("desktop", chat_id, route.vendor());
            let mut takeover_failed = false;
            if let Some(current_binding) = binding.clone() {
                // 接管资格与 runtime 共用同一纯函数（R4 P1-02）：同一持久账号、
                // 完整授权 ID、已建立；再按绑定原代际核对历史前缀。
                if let Some((authorization_id, bound_generation)) =
                    rclaw_llm::web::web_egress_takeover_candidate(
                        &current_binding,
                        &fingerprint,
                        &publish_id,
                    )
                {
                    if bound_generation != generation
                        && rclaw_llm::web::web_egress_prefix_ok(
                            &current_binding,
                            &fingerprint,
                            bound_generation,
                            &history,
                        )
                    {
                        if allow_takeover {
                            let taken = web
                                .commit_with(route.vendor(), generation, || {
                                    slash.takeover_egress_generation(
                                        "desktop",
                                        chat_id,
                                        route.vendor(),
                                        &authorization_id,
                                        bound_generation,
                                        generation,
                                        &fingerprint,
                                        &publish_id,
                                    )
                                })
                                .unwrap_or(false);
                            if taken {
                                binding =
                                    slash.web_egress_binding("desktop", chat_id, route.vendor());
                                // 复读必须仍是同一份授权与原授权 ID（R3 P1-07）：
                                // 并发确认替换了绑定就回 retry，不落新预览。
                                let reread_ok = binding
                                    .as_ref()
                                    .map(|binding| {
                                        binding
                                            .get("authorization_id")
                                            .and_then(|value| value.as_str())
                                            == Some(authorization_id.as_str())
                                            && binding
                                                .get("generation")
                                                .and_then(|value| value.as_u64())
                                                == Some(generation)
                                    })
                                    .unwrap_or(false);
                                if !reread_ok {
                                    binding = None;
                                    takeover_failed = true;
                                }
                            } else {
                                // 具备接管资格但 CAS 失配（并发换号/另一确认先到）：
                                // 回 retry，不写预览（R2 P1-02）。
                                takeover_failed = true;
                            }
                        } else {
                            // 只读三态：在绑定原代际上做可接管判定（不 CAS）。
                            // 「含可接管」= already_authorized（设计 §4.5）。
                            return Ok(EgressEvaluation::Authorized(summary));
                        }
                    }
                    // 不可接管（换号/未建立/前缀不覆盖）：继续走新授权预览。
                }
            }
            if let Some(binding) = binding {
                let established = binding
                    .get("established")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                let publish_ok = binding
                    .get("credential_publish_id")
                    .and_then(|value| value.as_str())
                    == Some(publish_id.as_str())
                    && !publish_id.is_empty();
                let same_generation =
                    binding.get("generation").and_then(|value| value.as_u64()) == Some(generation);
                if established
                    && publish_ok
                    && same_generation
                    && rclaw_llm::web::web_egress_prefix_ok(
                        &binding,
                        &fingerprint,
                        generation,
                        &history,
                    )
                {
                    return Ok(EgressEvaluation::Authorized(summary));
                }
                // 未建立授权的**同票首发**：用户已确认过这张票（确认写入 binding），
                // 只读 status 必须与 runtime 的首发准入同口径放行（R15 P0-03）；
                // 任一冻结见证（同票 send_id、账号、代际、投影、载荷）漂移仍要求
                // 重新确认。历史前缀已包含在 payload_digest 里。
                if !established && publish_ok && same_generation && !publish_id.is_empty() {
                    let binding_send = binding
                        .get("send_id")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let binding_authorization = binding
                        .get("authorization_id")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    let binding_fingerprint =
                        binding.get("fingerprint").and_then(|value| value.as_str());
                    let projection_ok = binding
                        .get("projection_digest")
                        .and_then(|value| value.as_str())
                        == Some(projection_digest.as_str());
                    let payload_ok = binding
                        .get("payload_digest")
                        .and_then(|value| value.as_str())
                        == Some(payload_digest_content.as_str());
                    if projection_ok
                        && payload_ok
                        && binding_fingerprint == Some(fingerprint.as_str())
                        && !binding_authorization.is_empty()
                        && send_id.is_some_and(|send_id| send_id == binding_send)
                    {
                        return Ok(EgressEvaluation::Authorized(summary));
                    }
                }
            }
            if takeover_failed {
                // 需要接管但 CAS 失败（并发换号/另一确认先到）：三态里的 retry，
                // 不写预览、不授权（设计 §4.5；R3 P2-03）。
                return Ok(EgressEvaluation::Retry(summary));
            }
            if !allow_takeover {
                // 只读判定：需要授权，但不在 status 里写预览。
                return Ok(EgressEvaluation::Needs(summary, String::new()));
            }
            let preview_id = format!(
                "ep-{}-{}",
                chrono::Utc::now().timestamp_millis(),
                rand::random::<u32>()
            );
            // 票面完整媒体描述（v2 全字段）的摘要随预览冻结：确认时逐字复核，
            // 不只是有序 SHA（R19 P1-04）。
            let media_digest = ticket_peek
                .as_ref()
                .and_then(|ticket| ticket.media.as_deref())
                .map(rclaw_runtime::web_models::media_description_digest)
                .unwrap_or_default();
            let ticket_record = ticket_peek.as_ref().and_then(|ticket| ticket.record_id);
            let published = slash
                .set_egress_preview_checked(
                    "desktop",
                    chat_id,
                    &serde_json::json!({
                        "preview_id": preview_id,
                        // 预览冻结的会话行身份：直接沿用**票面已核对**的
                        // record_id（peek 时已验证等于当前会话行），不再另读一次
                        //（R24 P1：身份来源分离会产生 null/新行竞态）。
                        "session_row_id": ticket_record,
                        "vendor": route.vendor().id(),
                        "fingerprint": fingerprint,
                        "generation": generation,
                        "history_digest": history_digest,
                        "history_len": history_len,
                        "payload_digest": payload_digest_content,
                        "projection_digest": projection_digest,
                        "messages": messages,
                        "chars": chars,
                        "ticket_id": ticket_id.unwrap_or(""),
                        "send_id": send_id.unwrap_or(""),
                        "media_digest": media_digest,
                        "created_at": chrono::Utc::now().timestamp(),
                    }),
                    ticket_record,
                    // 首发票面要求此刻仍无会话行（消息尚未追加）。
                    ticket_record.is_none(),
                )
                .map_err(|error| error.to_string())?;
            if !published {
                // 核过旧行后会话被删除/重建/新建：本次预览不发布，重新预检。
                return Ok(EgressEvaluation::Retry(summary));
            }
            Ok(EgressEvaluation::Needs(summary, preview_id))
        }
        // 付费/默认：无需确认。
        _ => Ok(EgressEvaluation::NotWeb),
    }
}

fn egress_dto(state: &str, summary: EgressSummary, preview_id: String) -> WebEgressStatusDto {
    WebEgressStatusDto {
        state: state.to_string(),
        vendor: summary.vendor,
        vendor_label: summary.vendor_label,
        messages: summary.messages,
        chars: summary.chars,
        fingerprint: summary.fingerprint,
        preview_id,
    }
}

#[allow(clippy::too_many_arguments)]
/// 只读预检：返回三态，**零写入**（不规范化、不接管、不写预览）。
///
/// 设计 v20 §4.1 把 `web_egress_status` 明列为只读豁免：不加入口门禁、不带文档
/// 凭证；付费/默认在读取身份后直接返回空（UI 等价于 already_authorized）。真正的
/// 外发拒绝在签票、preview、confirm 与提交点。
#[tauri::command]
pub async fn web_egress_status(
    state: State<'_, AppState>,
    chat_id: String,
    text: Option<String>,
    media_sha256: Option<Vec<String>>,
    ticket_id: Option<String>,
    // 首轮发送的客户端 send_id（B06）：确认与绑定按它关联签票。
    send_id: Option<String>,
) -> Result<Option<WebEgressStatusDto>, String> {
    let slash = state.slash().ok_or("agent 尚未启动")?;
    match slash.session_selection_identity("desktop", &chat_id) {
        Ok(rclaw_runtime::SelectionIdentity::Web { .. }) => {}
        // 付费/默认：无需确认，且不依赖文档证明（R17-01）。
        Ok(_) => return Ok(None),
        // 损坏的 Web 记录/作用域错误/存储错误（R23-09）：预检必须报错，
        // 不能当成「无需确认」静默放行普通投递。
        Err(error) => return Err(error),
    }
    match evaluate_egress(
        &state,
        &slash,
        &chat_id,
        text.as_deref(),
        media_sha256.as_deref(),
        ticket_id.as_deref(),
        send_id.as_deref(),
        false,
    )? {
        EgressEvaluation::NotWeb => Ok(None),
        EgressEvaluation::Authorized(summary) => Ok(Some(egress_dto(
            "already_authorized",
            summary,
            String::new(),
        ))),
        EgressEvaluation::Needs(summary, _) => Ok(Some(egress_dto(
            "needs_new_authorization",
            summary,
            String::new(),
        ))),
        EgressEvaluation::Retry(summary) => Ok(Some(egress_dto("retry", summary, String::new()))),
    }
}

#[allow(clippy::too_many_arguments)]
/// 受保护预检：重验并（必要时）在厂商闸门内接管代际、写预览票据。
#[tauri::command]
pub async fn web_egress_preview(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    chat_id: String,
    text: Option<String>,
    media_sha256: Option<Vec<String>>,
    ticket_id: Option<String>,
    send_id: Option<String>,
) -> Result<Option<WebEgressStatusDto>, String> {
    crate::c2_entry::require_entry(&webview)?;
    let slash = state.slash().ok_or("agent 尚未启动")?;
    match slash.session_selection_identity("desktop", &chat_id) {
        Ok(rclaw_runtime::SelectionIdentity::Web { .. }) => {}
        Ok(_) => return Ok(None),
        Err(error) => return Err(error),
    }
    require_proof(&webview, &proof)?;
    match evaluate_egress(
        &state,
        &slash,
        &chat_id,
        text.as_deref(),
        media_sha256.as_deref(),
        ticket_id.as_deref(),
        send_id.as_deref(),
        true,
    )? {
        EgressEvaluation::NotWeb => Ok(None),
        EgressEvaluation::Authorized(summary) => Ok(Some(egress_dto(
            "already_authorized",
            summary,
            String::new(),
        ))),
        EgressEvaluation::Needs(summary, preview_id) => Ok(Some(egress_dto(
            "needs_new_authorization",
            summary,
            preview_id,
        ))),
        EgressEvaluation::Retry(summary) => Ok(Some(egress_dto("retry", summary, String::new()))),
    }
}

#[allow(clippy::too_many_arguments)]
/// 领取预览并记录确认：必须与预览时的路由、账号、代际和实际历史投影一致。
#[tauri::command]
pub async fn web_confirm_egress(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    chat_id: String,
    preview_id: String,
    text: Option<String>,
    media_sha256: Option<Vec<String>>,
    ticket_id: Option<String>,
    // 必须与预览时同一 send_id（B06）：另一张同文票不能借用未建立授权。
    send_id: Option<String>,
) -> Result<(), String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    validate_media_digests(media_sha256.as_ref())?;
    // 配对码在消费预览/写绑定之前拦截（R12 P0-1）。
    if text
        .as_deref()
        .map(rclaw_store::redact::contains_pairing_code_in_chat_text)
        .unwrap_or(false)
    {
        return Err(
            "消息包含多端同步配对码，已拦截；配对码请只在「设置 → 多端同步」中使用".to_string(),
        );
    }
    let slash = state.slash().ok_or("agent 尚未启动")?;
    let web = models(&state)?;
    // 先**只读**复核预览身份与媒体，最后才一次性领取：失败的确认不能先吃掉
    // 预览（R18 P1-03）。并发确认里只有一个能成功领取，另一个按失效处理。
    let Some(preview) = slash.egress_preview("desktop", &chat_id) else {
        return Err("外发预览已失效，请重新发送".to_string());
    };
    if preview.get("preview_id").and_then(|value| value.as_str()) != Some(preview_id.as_str()) {
        return Err("外发预览不匹配，请重新发送".to_string());
    }
    let created_at = preview
        .get("created_at")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    if chrono::Utc::now().timestamp() - created_at > 600 {
        return Err("外发预览已过期，请重新发送".to_string());
    }
    // 预览绑定过票据时，确认必须回传同一张并且该票仍然成立（点击时身份未变）。
    let route = match slash.session_route("desktop", &chat_id) {
        Ok(rclaw_runtime::SessionRoute::Web { model, .. }) => model,
        _ => return Err("当前会话不是免费网页模型".to_string()),
    };
    // send_id 关联（B06）：预览带过 send_id 时，确认必须回传同一份；
    // 未带（旧前端）一律重新预览，防止「A 预览、B 确认」。
    let preview_send = preview
        .get("send_id")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let send_id_now = send_id.as_deref().unwrap_or("");
    if preview_send.is_empty() || preview_send != send_id_now {
        return Err("发送凭证与预览不一致，请重新发送".to_string());
    }
    let preview_ticket = preview
        .get("ticket_id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    if !preview_ticket.is_empty() {
        if ticket_id.as_deref() != Some(preview_ticket.as_str()) {
            return Err("发送凭证与预览不一致，请重新发送".to_string());
        }
        if let Some(ticket) = peek_ticket(&state, &slash, &chat_id, ticket_id.as_deref())? {
            // 票面 send_id 就是本次发送身份（R19-11）：确认必须与票一致，
            // 否则同一预览可以被另一张票（另一个发送身份）消费。
            if ticket.send_id.as_deref() != Some(send_id_now) || send_id_now.is_empty() {
                return Err("发送凭证与确认身份不一致，请重新发送".to_string());
            }
            if let Some(generation) = ticket.generation {
                if web.generation(route.vendor()) != generation {
                    return Err("登录态已变化，请重新发送".to_string());
                }
            }
            // 媒体必须还是签票时那一批：直接核 v2 票面清单，不依赖预览摘要
            // 间接承接（R18 P1-03）。旧格式/不一致一律重新确认。
            let requested_hashes = media_sha256.as_deref().unwrap_or(&[]);
            let ticket_media_ok = match ticket.media.as_deref() {
                Some(media) => rclaw_runtime::web_models::media_signature_hashes(media)
                    .is_some_and(|hashes| {
                        hashes.len() == requested_hashes.len()
                            && hashes
                                .iter()
                                .zip(requested_hashes.iter())
                                .all(|(left, right)| left.eq_ignore_ascii_case(right))
                    }),
                None => requested_hashes.is_empty(),
            };
            if !ticket_media_ok {
                return Err("附件与发送凭证不一致，请重新发送并确认".to_string());
            }
            // 预览冻结的完整媒体描述摘要必须与当前票面一致（同票不可变，
            // 这里防的是被替换过的预览/票据对象组合）。
            let preview_media = preview
                .get("media_digest")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let ticket_media_digest = ticket
                .media
                .as_deref()
                .map(rclaw_runtime::web_models::media_description_digest)
                .unwrap_or_default();
            if preview_media != ticket_media_digest {
                return Err("附件与预览不一致，请重新发送并确认".to_string());
            }
        }
    }
    let vendor = route.vendor();
    let session = state.session().ok_or("agent 尚未启动")?;
    let history = session
        .web_history("desktop", &chat_id)
        .map_err(|error| error.to_string())?;
    // 账号与代际取同一份快照（R19-03）：确认要写入「确认时凭据的发布身份」，
    // 跨重启接管历史授权时用它证明仍是同一份持久凭据。
    let Some((credential_snapshot, generation)) = (if vendor == rclaw_llm::web::WebVendor::Glm {
        web.chat_credential_snapshot(vendor)
    } else {
        web.credential_snapshot(vendor)
    }) else {
        return Err("登录态已变化，请重新发送并确认".to_string());
    };
    let fingerprint = rclaw_runtime::web_models::WebModels::send_identity_fingerprint(
        vendor,
        &credential_snapshot,
    );
    let publish_id = rclaw_runtime::web_models::credential_publish_id(vendor, &credential_snapshot);
    let preview_len = preview
        .get("history_len")
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as usize;
    let expected = |field: &str| {
        preview
            .get(field)
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string()
    };
    // R4 P1-01：确认用与 status/preview 相同的纯函数准备「当前问题」——
    // `/goal Set` 用确定性展开复算载荷摘要（原命令只负责分类/票据绑定）。
    let text_raw = text.as_deref().unwrap_or("");
    let text_expanded = rclaw_runtime::turn::goal_expansion_of_text(text_raw);
    let current_text = text_expanded.as_deref().unwrap_or(text_raw);
    if preview_len > history.len()
        || expected("vendor") != vendor.id()
        || expected("fingerprint") != fingerprint
        || preview.get("generation").and_then(|value| value.as_u64()) != Some(generation)
        || expected("history_digest") != rclaw_llm::web::web_history_digest(&history[..preview_len])
        || expected("payload_digest")
            != payload_digest(
                &expected("history_digest"),
                current_text,
                media_sha256.as_deref().unwrap_or(&[]),
            )
    {
        return Err("预览后会话内容或账号已变化，请重新发送".to_string());
    }
    // 全部复核通过：现在才原子领取预览（确认的唯一消费点）。
    let Some(taken_preview) = slash.take_egress_preview("desktop", &chat_id, &preview_id) else {
        return Err("外发预览已失效，请重新发送".to_string());
    };
    // 授权写入在厂商闸门内完成：期间不允许换号/清除，写入的账号与代际就是
    // 预览时核对的那一代（B6）。锁序 vendor → egress → SQLite。
    let write = web.commit_with(vendor, generation, || {
        slash.confirm_web_egress_full(
            "desktop",
            &chat_id,
            vendor,
            &preview_id,
            &fingerprint,
            generation,
            &expected("history_digest"),
            preview_len,
            &expected("payload_digest"),
            &expected("projection_digest"),
            None,
            None,
            "",
            None,
            send_id_now,
            &publish_id,
            // 单聊没有群总结席位。
            "",
            // 预览冻结的会话行身份：授权写入与会话行同事务复核（R24 P1）。
            preview.get("session_row_id").and_then(|id| id.as_i64()),
        )
    });
    match write {
        Some(Ok(())) => Ok(()),
        Some(Err(error)) => {
            // 授权没写成：把预览放回去（同一 preview_id），用户可原样重试确认；
            // 写失败不能顺手消费掉唯一一次确认机会（R19 P1-04）。恢复是条件写：
            // 期间已生成更新的预览时不覆盖（R20 P1-04）。
            let restored = match slash.restore_egress_preview(
                "desktop",
                &chat_id,
                &preview_id,
                &taken_preview,
            ) {
                Ok(restored) => restored,
                Err(restore) => {
                    tracing::warn!(%restore, "恢复外发预览失败");
                    false
                }
            };
            // 只有同一预览仍在位（恢复成功）且未过期才允许原样重试；厂商闸门
            // 拒绝（下面 None 分支）通常意味着登录态变化，不再标可重试（R25 P2）。
            let unexpired = preview
                .get("created_at")
                .and_then(|value| value.as_i64())
                .is_some_and(|created| chrono::Utc::now().timestamp() - created <= 600);
            // 发送票也必须仍有效：票与预览都有 600s 上限，票可先到期（R26 P2）。
            let ticket_alive = preview
                .get("ticket_id")
                .and_then(|value| value.as_str())
                .filter(|id| !id.is_empty())
                .is_some_and(|id| {
                    state
                        .send_tickets
                        .lock()
                        .ok()
                        .and_then(|map| {
                            map.get(id).map(|ticket| {
                                chrono::Utc::now().timestamp() - ticket.created_at <= 600
                                    && ticket.chat_id == chat_id
                            })
                        })
                        .unwrap_or(false)
                });
            if restored && unexpired && ticket_alive {
                Err(format!("可重试：{error}"))
            } else {
                Err(error)
            }
        }
        None => {
            let restored = match slash.restore_egress_preview(
                "desktop",
                &chat_id,
                &preview_id,
                &taken_preview,
            ) {
                Ok(restored) => restored,
                Err(restore) => {
                    tracing::warn!(%restore, "恢复外发预览失败");
                    false
                }
            };
            let _ = restored;
            Err("登录态已变化，请重新发送并确认".to_string())
        }
    }
}

/// 当前挂起的 Z.ai 验证码（无则 None）。
#[derive(Debug, Clone, Serialize)]
pub struct CaptchaPendingDto {
    pub prompt_id: String,
    pub vendor: String,
    pub send_id: String,
}

#[tauri::command]
pub async fn web_captcha_pending(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
) -> Result<Option<CaptchaPendingDto>, String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    let web = models(&state)?;
    let pending = web.pending_captcha();
    // 运行时已终结的 prompt：同步关闭宿主窗口，避免残留可提交的验证页。
    let closed = state
        .web_captcha
        .retain_prompt(pending.as_ref().map(|(prompt_id, _, _)| prompt_id.as_str()))
        .await;
    // 窗口因 prompt 终结而关闭：同步归还它占用的宿主槽，后续登录/验证可重新开始。
    for prompt_id in closed {
        state.release_web_auth(&format!("captcha:{prompt_id}"));
    }
    Ok(
        pending.map(|(prompt_id, vendor, send_id)| CaptchaPendingDto {
            prompt_id,
            vendor,
            send_id,
        }),
    )
}

/// 轮询「某厂商明确登录失效」提示（每次消费一个）。
#[tauri::command]
pub async fn web_login_needed(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    chat_id: Option<String>,
) -> Result<Option<rclaw_runtime::web_models::LoginNeeded>, String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    let web = models(&state)?;
    Ok(match chat_id {
        Some(chat_id) => web.take_login_needed_for(&chat_id),
        None => web.take_login_needed(),
    })
}

/// 打开 Z.ai 验证窗口（挂起中的原发送在验证完成后只恢复一次）。
#[tauri::command]
pub async fn web_captcha_start(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    prompt_id: String,
) -> Result<String, String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    // C2 fail-closed：验证码窗口与登录窗口同属凭据录入面。
    if !entry_supported() {
        return Err(
            "unsupported：当前构建/平台/宿主/CSP 不满足免费网页入口条件，验证码入口已禁用"
                .to_string(),
        );
    }
    let web = models(&state)?;
    // 同一回收（R21-03）：在活动检查前执行，旧登录槽/关闭中的验证码不挡新窗口。
    reclaim_stale_auth(&state).await?;
    if state.web_login.android_active() {
        return Err("已有进行中的登录窗口，请先完成或取消".to_string());
    }
    // 只允许为仍然挂起的 prompt 开窗：已终结的 prompt 不能再拉起验证页。
    // 条件占用窗口资格：检查与登记在同一临界区，重复开窗/已终结 prompt 都拒绝。
    let owner = format!("captcha:{prompt_id}");
    if !state.try_claim_web_auth(&owner) {
        return Err("已有进行中的登录/验证窗口，请先完成或取消".to_string());
    }
    if !web.claim_captcha_window(&prompt_id) {
        state.release_web_auth(&owner);
        return Err("该验证请求已结束或窗口已打开".to_string());
    }
    // 领取窗口资格与真正开窗之间 prompt 可能已终结：再复核一次。
    if web
        .pending_captcha()
        .map(|(current, _, _)| current != prompt_id)
        .unwrap_or(true)
    {
        web.release_captcha_window(&prompt_id);
        state.release_web_auth(&owner);
        return Err("该验证请求已结束，请重新发送".to_string());
    }
    match state.web_captcha.start(&state.home, &prompt_id) {
        Ok(session) => {
            // 开窗与终态共用同一资格：启动期间已终结的 prompt 立即关窗并拒绝。
            // 只有**真实退净**才归还宿主占位（R19-06）；退净失败时登记保留，
            // 占位继续占用，下一次 pending 轮询会重试收口。
            if web.captcha_terminated(&prompt_id) {
                let quiesced = state.web_captcha.cancel_quiesce(&session).await;
                web.release_captcha_window(&prompt_id);
                if quiesced {
                    state.release_web_auth(&owner);
                } else {
                    tracing::warn!(prompt_id, "验证窗口退净失败，启动槽保持占用");
                }
                return Err("该验证请求已结束，请重新发送".to_string());
            }
            Ok(session)
        }
        Err(error) => {
            web.release_captcha_window(&prompt_id);
            state.release_web_auth(&owner);
            Err(error)
        }
    }
}

/// 轮询验证窗口：完成返回 true（token 只留在宿主，不回传前端）。
#[tauri::command]
pub async fn web_captcha_poll(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<bool, String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    // 只认窗口登记的原 prompt_id，调用方无法把 token 错配到别的发送。
    let Some(prompt_id) = state.web_captcha.prompt_id(&session_id) else {
        return Err("验证窗口已关闭".to_string());
    };
    let web = models(&state)?;
    // 终态提交（Completed/Cancelled）在 poll 的会话闸门内完成（R29-06）；
    // 命令层只负责退净与放槽。
    let token = match state.web_captcha.poll(&web, &session_id).await {
        Ok(token) => token,
        Err(error) => {
            if error == crate::web_login::CAPTCHA_TERMINAL_TAKEN {
                // 终态已被另一请求收口（R28-04）：成功或取消都由赢家提交，
                // 本调用不得再按取消终结原发送。
                return Err(error);
            }
            // 验证窗口终止（取消/超时/失败）：原发送按取消终结，不再无限期
            // parked。Android 路径已在闸门内提交过（这里重复提交对已移除的
            // prompt 是无副作用 no-op）；桌面路径由这里提交。
            let _ = web.resolve_captcha(&prompt_id, CaptchaResolution::Cancelled);
            // A11：退净成功才放槽；失败保持占用（fail-closed，可重试）。
            if state.web_captcha.cancel_quiesce(&session_id).await {
                state.release_web_auth(&format!("captcha:{prompt_id}"));
            } else {
                tracing::warn!(prompt_id, "验证窗口退净失败，启动槽保持占用");
            }
            return Err(error);
        }
    };
    if token.is_some() {
        // 终态提交已由 poll 完成（Android 在会话闸门内、桌面在 poll 的桌面
        // 分支里，R29-06/R30-01/R31-06）：命令层只负责退净与放槽（A11）。
        if state.web_captcha.cancel_quiesce(&session_id).await {
            state.release_web_auth(&format!("captcha:{prompt_id}"));
        } else {
            tracing::warn!(prompt_id, "验证窗口退净失败，启动槽保持占用");
        }
        return Ok(true);
    }
    Ok(false)
}

/// 关闭验证窗口并终结原发送（取消）。
#[tauri::command]
pub async fn web_captcha_cancel(
    webview: tauri::Webview,
    proof: String,
    state: State<'_, AppState>,
    session_id: String,
) -> Result<bool, String> {
    crate::c2_entry::require_entry(&webview)?;
    require_proof(&webview, &proof)?;
    let prompt_id = state.web_captcha.prompt_id(&session_id);
    if let Ok(web) = models(&state) {
        // Android：取消与终态赢家共用同一把会话闸门（R29-06/R30-02）——赢家
        // 可能正要提交有效结果；取消在闸门内取得提交权才撤销与提交（重试
        // 取消只负责把退净做完，不再提交）。
        #[cfg(target_os = "android")]
        {
            state.web_captcha.cancel_terminal(&web, &session_id).await;
        }
        // 桌面：终态提交仍在这里（并发由 resolve 的原子移除保护）。
        #[cfg(not(target_os = "android"))]
        {
            if let Some(prompt_id) = prompt_id.as_ref() {
                let _ = web.resolve_captcha(prompt_id, CaptchaResolution::Cancelled);
            }
        }
    }
    // A11/R30-02：取消先退净再放槽（可重试；失败保持占用）。放槽只取决于
    // 退净是否成功——重试取消（提交权已在首次取消处）退净成功后必须放槽，
    // 否则登记已消费而 `captcha:<prompt>` 永久占位。
    let closed = state.web_captcha.cancel_quiesce(&session_id).await;
    if closed {
        if let Some(prompt_id) = prompt_id.as_ref() {
            state.release_web_auth(&format!("captcha:{prompt_id}"));
        }
    }
    Ok(closed)
}
