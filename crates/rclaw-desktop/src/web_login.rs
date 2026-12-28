//! 全自动登录窗口（设计稿 §20.5 / §21.5 / §23.3）。
//!
//! 桌面：每次登录新建一个**独立可见**的 CDP 浏览器（独立临时 profile），
//! 导航到厂商登录页；用户在窗口里完成扫码/短信/验证码，宿主每秒轮询：
//! 完成标记 JS + 页面提取 JS + 全部 cookie（含 httpOnly）→ 合成凭据 →
//! 原子保存 → 刷新目录 → 关闭窗口并删除临时 profile。
//!
//! Android 需要 `:weblogin` 独立进程（CookieManager 是进程级），由原生侧实现后
//! 走同一组提取规格；本模块只负责桌面 CDP 路径。

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rclaw_llm::web::login::{self, LoginCapture};
use rclaw_llm::web::WebVendor;
use rclaw_runtime::web_models::CaptchaResolution;
#[cfg(not(target_os = "android"))]
use rclaw_tools::cdp_browser::HeadlessChromiumTransport;
use rclaw_tools::cdp_browser::{CdpBrowser, CookieRecord};

/// 登录起始 URL 解析（2026-12-09 mimo）：mimo 登录链改走 **API 401 的
/// loginUrl**——服务端预算好的 `callback=https://mimo.mi.com/sts?sign=…`
/// （签名与 scheme/参数绑定），passport 完成后直接落 https 回调；不再依赖
/// 站点登录按钮链的明文 callback（该链经 http→307/客户端 scheme 升级后，
/// 真机实测未能建立应用会话：cookieComplete/complete_js 全程为假）。
///
/// 每次登录**新鲜获取**（不缓存、不跨会话复用，sign 有时效）；总超时 5s；
/// 任何失败回落 `vendor.login_url()`（旧行为，仅记原因；等待上限由窗口自身
/// 的 10 分钟超时兜底，不新增无限重试）。仅 Mimo 动态解析，其余厂商维持静态。
/// Android 与桌面同源启用（桌面回站兜底随本轮补齐——评审 r6 后用户指示）。
pub async fn resolve_login_start_url(vendor: WebVendor) -> String {
    if vendor != WebVendor::Mimo {
        return vendor.login_url().to_string();
    }
    let url = login::MIMO_IDENTITY_URLS[0];
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(vendor = vendor.id(), %error, "登录起始 URL 解析客户端构建失败，回落静态登录页");
            return vendor.login_url().to_string();
        }
    };
    let response = match client.get(url).send().await {
        Ok(response) => response,
        Err(error) => {
            tracing::warn!(vendor = vendor.id(), %error, "登录起始 URL 的 API 401 请求失败，回落静态登录页");
            return vendor.login_url().to_string();
        }
    };
    let body = match response.json::<serde_json::Value>().await {
        Ok(body) => body,
        Err(error) => {
            tracing::warn!(vendor = vendor.id(), %error, "登录起始 URL 的 API 响应解析失败，回落静态登录页");
            return vendor.login_url().to_string();
        }
    };
    let login_url = body
        .get("loginUrl")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if login_url.starts_with("https://account.xiaomi.com/") {
        login_url
    } else {
        tracing::warn!(
            vendor = vendor.id(),
            "API 401 未返回有效 loginUrl，回落静态登录页"
        );
        vendor.login_url().to_string()
    }
}

/// 登录窗口的浏览器实现：桌面首选原生 WebView2（与 Android WebLoginActivity
/// 同构），WebView2 不可用时回落独立 Chromium+CDP。Android 侧 `LoginSession`
/// 也带该字段（原生 `:weblogin` 不走它），故枚举跨平台定义、WebView 变体仅在
/// 桌面存在。
pub enum LoginBrowser {
    Cdp(Arc<CdpBrowser>),
    #[cfg(not(target_os = "android"))]
    Webview(Arc<crate::web_login_window::WebviewLogin>),
}

#[allow(dead_code)]
impl LoginBrowser {
    pub fn cdp(browser: Arc<CdpBrowser>) -> Self {
        Self::Cdp(browser)
    }

    async fn navigate_login_page(&self, url: &str, source: &str) -> Result<(), String> {
        match self {
            Self::Cdp(browser) => browser.navigate_login_page(url, source).await,
            // WebView2 窗口在创建时已用 initialization_script 装了观察脚本并导航。
            #[cfg(not(target_os = "android"))]
            Self::Webview(webview) => webview.navigate_login_page(url).await,
        }
    }

    /// 会话中途的真实主帧导航（回站 reload 用）：与 `navigate_login_page` 的
    /// 「仅校验」语义区分——WebView2 走 `WebviewWindow::navigate`（tauri 2.11+），
    /// CDP 走既有导航命令。
    async fn navigate_reload(&self, url: &str) -> Result<(), String> {
        match self {
            Self::Cdp(browser) => {
                browser
                    .navigate_login_page(url, "weblogin_reload_once")
                    .await
            }
            #[cfg(not(target_os = "android"))]
            Self::Webview(webview) => webview.navigate_reload(url),
        }
    }

    /// 显示窗口（WebView2 建窗时 hidden，销毁监听就绪后调用；CDP 无此概念）。
    fn show(&self) -> Result<(), String> {
        match self {
            #[cfg(not(target_os = "android"))]
            Self::Webview(webview) => webview.show(),
            Self::Cdp(_) => Ok(()),
        }
    }

    async fn current_url(&self) -> Result<String, String> {
        match self {
            Self::Cdp(browser) => browser.current_url().await,
            #[cfg(not(target_os = "android"))]
            Self::Webview(webview) => webview.current_url(),
        }
    }

    async fn evaluate_json(&self, expression: &str) -> Result<String, String> {
        match self {
            Self::Cdp(browser) => browser.evaluate_json(expression).await,
            #[cfg(not(target_os = "android"))]
            Self::Webview(webview) => webview.evaluate_json(expression).await,
        }
    }

    async fn cookies_for_urls(&self, urls: &[&str]) -> Result<Vec<CookieRecord>, String> {
        match self {
            Self::Cdp(browser) => browser.cookies_for_urls(urls).await,
            #[cfg(not(target_os = "android"))]
            Self::Webview(webview) => webview.cookies_for_urls(urls),
        }
    }

    async fn close(&self) -> Result<(), String> {
        match self {
            Self::Cdp(browser) => browser.close().await.map(|_| ()),
            #[cfg(not(target_os = "android"))]
            Self::Webview(webview) => webview.close(),
        }
    }
}

/// 一个进行中的登录窗口。
pub struct LoginSession {
    pub vendor: WebVendor,
    pub browser: Arc<LoginBrowser>,
    pub profile_dir: PathBuf,
    /// running | ready | error
    pub state: String,
    pub error: Option<String>,
    pub created: Instant,
    /// 脚本已安装并开始导航后才允许轮询页面。
    startup: tokio::sync::watch::Receiver<bool>,
    /// 凭据已提交（只提交一次）。
    pub persisted: bool,
    /// 开始登录时的凭据代际：提交只允许接管这一代（换号/刷新即失败）。
    pub expected_generation: u64,
    /// 提交互斥：身份校验后的发布与取消的终态判定串行。
    pub submit: Arc<tokio::sync::Mutex<()>>,
    /// 0=Running 1=Committed 2=Cancelled 3=Failed（取消/提交的线性化点）。
    pub outcome: Arc<std::sync::atomic::AtomicU8>,
    /// 宿主启动槽的精确主人（`login:{uuid}`）：旧会话永远不能释放新槽。
    pub slot_owner: String,
    /// 会话取消令牌：传给身份校验/续期等传输，取消后不得再发起或继续。
    pub cancel: tokio_util::sync::CancellationToken,
    /// 回站 reload 兜底状态（2026-12-09 mimo；与 Android WebLoginActivity 同构）：
    /// 会话内是否见过 passport 域（x xiaomi.com 主帧标记，轮询级采样）。
    saw_off_origin: Arc<std::sync::atomic::AtomicBool>,
    /// 回到厂商域后 complete 持续为假的连续轮数（文档代次变化即清零）。
    silent_vendor_ticks: Arc<std::sync::atomic::AtomicU32>,
    /// 会话内回站 reload 已用过（一次性去重，防循环）。
    reloaded_after_login: Arc<std::sync::atomic::AtomicBool>,
    /// 最近一次提取的每文档稳定 ID（`__rclawDoc`）：换文档即清零连续计数。
    last_doc_id: Arc<Mutex<String>>,
}

/// 登录窗口登记表（同厂商同时最多一个）。
/// 已终结、但后端进程/浏览器尚未退出的登录会话：退净后才允许放槽（A08）。
pub(crate) struct ClosingLogin {
    session: String,
    owner: String,
    /// 已消费退净见证、待调用方放槽后撤下（R40-06）：worker 不再直接删
    /// 条目——等待方超时/丢弃后，下一轮 drain 仍能重读该条目并放槽。
    released: bool,
}

/// 桌面登录窗口的可重试关闭任务（R23-08）：失败后由启动入口的回收流程重试，
/// 直到 close 成功且目录删除成功才置退净标志。
#[derive(Clone)]
struct DesktopCloseJob {
    browser: Arc<LoginBrowser>,
    profile_dir: std::path::PathBuf,
    closed_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 当前在途尝试的独立完成信号（R26-09/R27-07）：None = 无在途尝试；信号
    /// 置 true = 该尝试已结束（下一次派发据此开新尝试）。检查/加入/创建都在
    /// 同一把锁内串行，等待方不会读到 None 或旧信号。
    attempt: Arc<Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>>,
    /// 已确认关停 + 目录清理（成功后才置位，任务从表里移除）。
    done: Arc<std::sync::atomic::AtomicBool>,
}

type DesktopCloseJobs = std::sync::Arc<Mutex<HashMap<String, DesktopCloseJob>>>;

/// 已发布终态的短期缓存（R26-08）：活动登记撤销后，排队中或迟到的 poll 仍能
/// 读到同一份结果（有界 FIFO）。
type FinishedSessions = std::sync::Arc<Mutex<Vec<(String, Result<LoginPoll, String>)>>>;

#[derive(Default)]
pub struct WebLoginSessions {
    inner: Mutex<HashMap<String, LoginSession>>,
    /// 等待退净再放槽的会话（session → 槽主人）。
    closing: std::sync::Arc<Mutex<Vec<ClosingLogin>>>,
    /// 桌面会话的关闭完成标志：close()+profile 清理结束后置 true（A08）。
    closed_flags: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    /// 桌面登录窗口的待重试关闭任务（R23-08）。
    desktop_close_jobs: DesktopCloseJobs,
    /// 已发布的终态（R26-08）：撤销活动登记后短期仍可重读。
    finished_sessions: FinishedSessions,
    /// Android `:weblogin` 进程里的会话（厂商、开始代际、提交门禁、提交状态）。
    #[cfg(target_os = "android")]
    android: std::sync::Arc<Mutex<HashMap<String, AndroidLogin>>>,
}

/// Android 登录会话的进程内登记（提交门禁与取消共用）。
#[cfg(target_os = "android")]
#[derive(Clone)]
struct AndroidLogin {
    vendor: WebVendor,
    expected_generation: u64,
    outcome: Arc<std::sync::atomic::AtomicU8>,
    /// 已从原生侧领走的结果：登记在宿主侧，poll future 被丢弃也不会丢失。
    pending_result: Arc<Mutex<Option<String>>>,
    /// 提交互斥：发布与取消的终态判定串行（与桌面共用同一语义）。
    submit: Arc<tokio::sync::Mutex<()>>,
    /// 宿主启动槽的精确主人（`login:{uuid}`）。
    slot_owner: String,
    /// 会话取消令牌：传给身份校验/续期等传输；取消后不得再发起或继续。
    cancel: tokio_util::sync::CancellationToken,
    /// 宿主收口任务只启动一次（R24-05）：poll future 被丢弃后它继续保存/收尾。
    finisher: Arc<std::sync::atomic::AtomicBool>,
    /// 收口的终态结果（只发布一次）：重复 poll 读到同一份，不再重复保存。
    finished_result: Arc<Mutex<Option<Result<LoginPoll, String>>>>,
    /// 终态发布通知（result 先写、再通知）。
    finished: Arc<tokio::sync::Notify>,
}

impl WebLoginSessions {
    /// 该会话是否登记在本宿主的 Android 登录表（R29-02）：外来阻塞清单只
    /// 阻塞「本宿主不知道」的旧会话；本宿主自己的活动会话由 android_active
    /// 与启动互斥检查负责。
    #[cfg(target_os = "android")]
    pub fn session_registered(&self, session: &str) -> bool {
        self.android
            .lock()
            .map(|guard| guard.contains_key(session))
            .unwrap_or(false)
    }

    #[cfg_attr(target_os = "android", allow(clippy::needless_return))]
    /// Android 是否有进行中的登录会话（与验证码窗口互斥）。
    pub fn android_active(&self) -> bool {
        #[cfg(target_os = "android")]
        {
            return self
                .android
                .lock()
                .map(|guard| !guard.is_empty())
                .unwrap_or(false);
        }
        #[cfg(not(target_os = "android"))]
        false
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, LoginSession>> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// 该登录会话占用的宿主槽主人（`login:{uuid}`）：释放只认这一个字符串。
    pub fn slot_owner(&self, id: &str) -> Option<String> {
        #[cfg(target_os = "android")]
        if let Some(info) = self
            .android
            .lock()
            .ok()
            .and_then(|guard| guard.get(id).cloned())
        {
            return Some(info.slot_owner);
        }
        self.lock()
            .get(id)
            .map(|session| session.slot_owner.clone())
    }

    /// 登记「终态已到、但进程/浏览器尚未退出」的会话；退净后才允许放槽。
    pub fn defer_release(&self, session: &str, owner: &str) {
        if let Ok(mut guard) = self.closing.lock() {
            if !guard.iter().any(|item| item.session == session) {
                guard.push(ClosingLogin {
                    session: session.to_string(),
                    owner: owner.to_string(),
                    released: false,
                });
            }
        }
    }

    /// 消费 Android 退净记录（槽位已释放）；非 Android 无操作。
    pub fn clear_exit_witness(&self, session: &str) {
        self.clear_exit_witness_with_deadline(
            session,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        )
    }

    /// 同上，但锁获取与产物清理收**绝对截止**（R37-10）。
    #[cfg_attr(not(target_os = "android"), allow(unused_variables))]
    pub fn clear_exit_witness_with_deadline(&self, session: &str, deadline: std::time::Instant) {
        #[cfg(target_os = "android")]
        {
            rclaw_android::clear_web_login_exited_with_deadline(session, deadline);
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = session;
        }
    }

    /// 消费退净见证并撤下登记（R38-11）：清理**成功**才返回 true——失败/
    /// 超时保留见证与可重试条目（下一轮续清），调用方不得放槽。
    #[cfg_attr(not(target_os = "android"), allow(unused_variables))]
    pub fn consume_exit_witness_with_deadline(
        &self,
        session: &str,
        deadline: std::time::Instant,
    ) -> bool {
        #[cfg(target_os = "android")]
        {
            rclaw_android::consume_web_login_exit_witness_with_deadline(session, deadline)
        }
        #[cfg(not(target_os = "android"))]
        {
            true
        }
    }

    /// 回收「仍在活动表、但进程已退出」的登录会话（R22-04）。返回需要释放的槽主人。
    ///
    /// 判死之前先尝试领取终态（R26-04）：结果可能已在原生表或结果文件里，只是
    /// 没人再轮询。有终态就交给宿主收口任务保存，不删登记、不丢结果。
    #[cfg_attr(not(target_os = "android"), allow(unused_variables))]
    pub async fn reclaim_dead(
        &self,
        web: Option<Arc<rclaw_runtime::web_models::WebModels>>,
    ) -> Vec<String> {
        self.reclaim_dead_with_deadline(
            web,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        )
        .await
    }

    /// 同上，但候选筛选与逐条判活共用**绝对截止**（R36-09）：过期不开始
    /// 新一条的判活/领取（未消费的登记留待重试）。
    #[cfg_attr(not(target_os = "android"), allow(unused_variables))]
    pub async fn reclaim_dead_with_deadline(
        &self,
        web: Option<Arc<rclaw_runtime::web_models::WebModels>>,
        deadline: std::time::Instant,
    ) -> Vec<String> {
        #[allow(unused_mut)]
        let mut owners = Vec::new();
        #[cfg(target_os = "android")]
        {
            let candidates: Vec<(String, AndroidLogin)> = self
                .android
                .lock()
                .map(|guard| {
                    guard
                        .iter()
                        .filter(|(session, _)| {
                            rclaw_android::web_login_process_exited_with_deadline(session, deadline)
                        })
                        .map(|(session, info)| (session.clone(), info.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let expired = || {
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
            };
            for (session, info) in candidates {
                // 截止检查（R36-09）：过期不再领取新一条。
                if expired() {
                    break;
                }
                // 与 poll/cancel 相同的提交锁与终态判断（R23-07）：正在领取/保存
                // 结果的会话不能在这里被删除。
                let Ok(_submit) = info.submit.try_lock() else {
                    continue;
                };
                if info.outcome.load(std::sync::atomic::Ordering::SeqCst) != 0 {
                    continue;
                }
                // 复核登记仍在且终态未发布（R28-09）：候选快照可能已过期——
                // poll 可能在快照之后发布无结果终态并移交关闭表；已移交的会话
                // 由关闭表消费，这里不得再清见证或重复放槽。
                let still_registered = self
                    .android
                    .lock()
                    .map(|guard| guard.contains_key(&session))
                    .unwrap_or(false);
                if !still_registered {
                    continue;
                }
                if info
                    .finished_result
                    .lock()
                    .map(|slot| slot.is_some())
                    .unwrap_or(true)
                {
                    continue;
                }
                // 先领取原生表/落盘结果（R26-04）。
                match self.take_web_login_result_bounded(&session, deadline).await {
                    rclaw_android::WebLoginTake::Result(raw) => {
                        let mut stored = false;
                        if let Ok(mut slot) = info.pending_result.lock() {
                            *slot = Some(raw);
                            stored = true;
                        }
                        // R40-04/R41-08：仅在终态已存入 pending_result 后确认
                        // 消费暂存（写入失败时暂存保留，下一轮重放）；确认收
                        // 截止（R41-06：超时由已保存终态的收口路径续清）。
                        if stored {
                            rclaw_android::confirm_web_login_staged_consumed_with_deadline(
                                &session, deadline,
                            );
                        }
                        // R42-07：finisher 启动与确认消费同在**写入成功**条件
                        // 下——pending_result 锁损坏时保留活动登记、原生暂存
                        // 与未启动的 finisher（下一轮回放重读暂存重写结果槽；
                        // 否则收口任务会清暂存并发布「已关闭」）。
                        if stored && web.is_some() {
                            let web = web.clone().unwrap();
                            if !info
                                .finisher
                                .swap(true, std::sync::atomic::Ordering::SeqCst)
                            {
                                let android = self.android.clone();
                                let closing = self.closing.clone();
                                let finished = self.finished_sessions.clone();
                                let id = session.clone();
                                let info = info.clone();
                                tauri::async_runtime::spawn(async move {
                                    let _ = finish_android_login(
                                        android, closing, finished, web, id, info,
                                    )
                                    .await;
                                });
                            }
                        }
                        // 有终态：保留登记交给收口任务，绝不按「无结果」回收。
                        continue;
                    }
                    // 暂时读失败（R27-05）：保留登记与结果文件，下次回收再试。
                    rclaw_android::WebLoginTake::Unavailable => continue,
                    rclaw_android::WebLoginTake::Empty => {}
                }
                if info
                    .pending_result
                    .lock()
                    .map(|slot| slot.is_some())
                    .unwrap_or(true)
                {
                    continue;
                }
                // 无结果终态与 poll 共用发布逻辑（R27-08）：登记与缓存都在撤销
                // 活动登记之前写好，后续 poll 读到同一份具体错误而非泛化文案。
                // 提交/撤销/见证消费前复查截止（R37-10）：过期不再开始。
                if expired() {
                    break;
                }
                let failed = Err("登录窗口进程已退出（没有返回结果），请重新登录".to_string());
                if let Ok(mut slot) = info.finished_result.lock() {
                    *slot = Some(failed.clone());
                }
                self.remember_finished(&session, &failed);
                info.finished.notify_waiters();
                // R39-06：删活动登记前先把 owner 移交关闭表——见证消费失败时
                // 仍有关闭条目可续清（宿主登录槽不再被永久占用）。
                self.defer_release(&session, &info.slot_owner);
                if let Ok(mut guard) = self.android.lock() {
                    guard.remove(&session);
                }
                rclaw_android::finish_web_login_session_with_deadline(&session, deadline);
                // R38-11：见证消费**成功**才放槽；失败保留见证（下一轮续清）。
                if self.consume_exit_witness_with_deadline(&session, deadline) {
                    // 消费成功：撤下刚移交的关闭条目并放槽（R39-06）。
                    if let Ok(mut guard) = self.closing.lock() {
                        guard.retain(|item| item.session != session);
                    }
                    owners.push(info.slot_owner);
                }
            }
        }
        owners
    }

    /// 发布一份可重读的终态（R26-08）。
    fn remember_finished(&self, session: &str, result: &Result<LoginPoll, String>) {
        let Ok(mut guard) = self.finished_sessions.lock() else {
            return;
        };
        guard.retain(|(id, _)| id != session);
        guard.push((session.to_string(), result.clone()));
        while guard.len() > 16 {
            let _ = guard.remove(0);
        }
    }

    /// 读取已发布的终态（R26-08）。
    fn cached_finished(&self, session: &str) -> Option<Result<LoginPoll, String>> {
        self.finished_sessions.lock().ok().and_then(|guard| {
            guard
                .iter()
                .find(|(id, _)| id == session)
                .map(|(_, result)| result.clone())
        })
    }

    /// 启动前回收（R24-06/R25-13）：触发单飞关闭重试，并等待**本次触发/加入**
    /// 的在途尝试结束（失败很快就返回，不空等表清空）；成功后 drain 本次即可
    /// 就地消费 owner。收**绝对截止**（R38-10）：Android 判活/清证不再丢弃
    /// 预算重新计时（桌面按剩余预算等待）。
    pub async fn retry_and_drain(&self, deadline: std::time::Instant) -> Vec<String> {
        #[cfg(not(target_os = "android"))]
        {
            let sessions: Vec<String> = self
                .closing
                .lock()
                .map(|guard| guard.iter().map(|item| item.session.clone()).collect())
                .unwrap_or_default();
            let mut watched: Vec<std::sync::Arc<std::sync::atomic::AtomicBool>> = Vec::new();
            for session in sessions {
                if self.process_exited(&session) {
                    continue;
                }
                let job = self
                    .desktop_close_jobs
                    .lock()
                    .ok()
                    .and_then(|guard| guard.get(&session).cloned());
                if let Some(job) = job {
                    // 每次尝试独立的完成信号（R26-09）：只等自己加入的那一次，
                    // 不会被后续一次重试拖住。
                    if let Some(signal) =
                        spawn_desktop_close(self.desktop_close_jobs.clone(), session, job)
                    {
                        watched.push(signal);
                    }
                }
            }
            loop {
                // 等待条件是「本批信号全部完成」（R27-07）：完成位是 true，
                // 未完成是 false——反向判断会让一次在途关闭立即放行，而首轮
                // 已完成的批次反而白等满预算。
                if watched
                    .iter()
                    .all(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
                {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        // R38-10：判活/清证收入口绝对截止（不再丢弃预算重新计时）。
        self.drain_finished_with_deadline(deadline)
    }

    /// 取走已退净的会话所对应的槽主人（调用方据此精确放槽）。只做消费，
    /// 不派生重试（R25-13：重试统一由 `retry_and_drain` 派发）。
    pub fn drain_finished(&self) -> Vec<String> {
        self.drain_finished_with_deadline(
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        )
    }

    /// 同上，但逐条判活共用**绝对截止**（R36-09）：过期不消费（条目保留，
    /// 下一次有预算的调用继续）。
    pub fn drain_finished_with_deadline(&self, deadline: std::time::Instant) -> Vec<String> {
        // 阶段 1：快照（短临界区，R41-07）——判活/清证在关闭表锁**外**执行
        //（命令 future 的外层截止不再被持锁慢 I/O 卡住）。
        let candidates: Vec<(String, String)> = {
            let Ok(guard) = self.closing.lock() else {
                return Vec::new();
            };
            guard
                .iter()
                .filter(|item| !item.released)
                .map(|item| (item.session.clone(), item.owner.clone()))
                .collect()
        };
        let mut owners = Vec::new();
        let mut consumed: Vec<String> = Vec::new();
        for (session, owner) in candidates {
            // 截止检查（R36-09）：过期不再消费新一条。
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                break;
            }
            if !self.process_exited_with_deadline(&session, deadline) {
                continue;
            }
            // R38-11：见证清理**成功**才标记消费；失败/超时保留条目与见证
            //（下一次有预算的调用继续）。
            if self.consume_exit_witness_with_deadline(&session, deadline) {
                owners.push(owner);
                consumed.push(session);
            }
        }
        // 阶段 2：回表标记 released（短临界区；条目可能已被并发撤下——按
        // session 匹配）。
        if !consumed.is_empty() {
            if let Ok(mut guard) = self.closing.lock() {
                for item in guard.iter_mut() {
                    if consumed.contains(&item.session) {
                        item.released = true;
                    }
                }
            }
        }
        // R41-04：已 released 的条目每轮**重放 owner**（等待方超时后仍可放
        // 槽；重复 release_web_auth 按 owner 匹配幂等）。R43-02：本轮回表
        // 刚标记的条目已在上面输出，不再重复。
        if let Ok(guard) = self.closing.lock() {
            for item in guard
                .iter()
                .filter(|item| item.released && !consumed.contains(&item.session))
            {
                owners.push(item.owner.clone());
            }
        }
        owners
    }

    /// 撤下已消费（released）的关闭条目（R40-06）：调用方按 owner 放槽后
    /// 调用——worker 不再直接删条目，避免等待方超时丢 owner 后条目与见证
    /// 一起消失（旧槽永久占用）。
    pub fn remove_released_closing(&self, owners: &[String]) {
        self.remove_released_closing_with_deadline(
            owners,
            std::time::Instant::now() + std::time::Duration::from_millis(500),
        );
    }

    /// 同上，但 Android 撤表的 try 轮询收**调用方截止**（R43-02）：启动
    /// 回收不再另开 500ms 预算；未撤下的条目继续可重放。
    pub fn remove_released_closing_with_deadline(
        &self,
        owners: &[String],
        deadline: std::time::Instant,
    ) {
        if owners.is_empty() {
            // R41-07：无 owner 可撤——不碰关闭表锁（worker 可能仍持有它做
            // 慢 I/O，命令 future 不在其上同步等待）。
            return;
        }
        #[cfg(target_os = "android")]
        {
            // Android（R41-07/R44-03）：撤表取锁按调用方截止（try 轮询）。
            // 每次取锁前与 retain 前都复查——到期保留 released 条目（下一
            // 轮重放），睡眠按剩余时长截断。
            loop {
                if std::time::Instant::now() >= deadline {
                    return;
                }
                match self.closing.try_lock() {
                    Ok(mut guard) => {
                        if std::time::Instant::now() >= deadline {
                            return;
                        }
                        guard.retain(|item| !(item.released && owners.contains(&item.owner)));
                        return;
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5).min(remaining));
                    }
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                        if std::time::Instant::now() >= deadline {
                            return;
                        }
                        let mut guard = poisoned.into_inner();
                        guard.retain(|item| !(item.released && owners.contains(&item.owner)));
                        return;
                    }
                }
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = deadline;
            if let Ok(mut guard) = self.closing.lock() {
                guard.retain(|item| !(item.released && owners.contains(&item.owner)));
            }
        }
    }

    /// 关闭表的 Arc 句柄（R39-09）：供阻塞任务持自有输入（Android 判活/
    /// 清证走原生全局函数，不引用宿主结构其余字段）。
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn closing_handle(&self) -> std::sync::Arc<Mutex<Vec<ClosingLogin>>> {
        self.closing.clone()
    }

    /// Android 专用（R39-09）：判活/清证整段同步执行（输入只有关闭表
    /// Arc，可进入持自有输入的阻塞任务；判活与见证消费走原生全局函数）。
    /// 调用方按剩余截止限时；超时不消费（条目保留，下一轮重试）。
    #[cfg(target_os = "android")]
    pub(crate) fn drain_closing_blocking(
        closing: std::sync::Arc<Mutex<Vec<ClosingLogin>>>,
        deadline: std::time::Instant,
    ) -> Vec<String> {
        // 阶段 1：快照（短临界区，R41-07）——判活/清证在关闭表锁**外**执行。
        let candidates: Vec<(String, String)> = {
            let Ok(guard) = closing.lock() else {
                return Vec::new();
            };
            guard
                .iter()
                .filter(|item| !item.released)
                .map(|item| (item.session.clone(), item.owner.clone()))
                .collect()
        };
        let mut owners = Vec::new();
        let mut consumed: Vec<String> = Vec::new();
        for (session, owner) in candidates {
            // 截止检查（R36-09）：过期不再消费新一条。
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                break;
            }
            if !rclaw_android::web_login_process_exited_with_deadline(&session, deadline) {
                continue;
            }
            // R38-11/R39-06：见证清理**成功**才标记消费。
            if rclaw_android::consume_web_login_exit_witness_with_deadline(&session, deadline) {
                owners.push(owner);
                consumed.push(session);
            }
        }
        // 阶段 2：回表标记 released（短临界区）。
        if !consumed.is_empty() {
            if let Ok(mut guard) = closing.lock() {
                for item in guard.iter_mut() {
                    if consumed.contains(&item.session) {
                        item.released = true;
                    }
                }
            }
        }
        // R41-04：已 released 的条目每轮**重放 owner**（等待方超时后仍可放槽）。
        // R43-02：本轮回表刚标记的条目已在上面输出，不再重复。
        if let Ok(guard) = closing.lock() {
            for item in guard
                .iter()
                .filter(|item| item.released && !consumed.contains(&item.session))
            {
                owners.push(item.owner.clone());
            }
        }
        owners
    }

    /// 有界领取（R38-10）：take_web_login_result 含进程锁、文件 I/O 与 JNI
    /// 解密——放进持有自有输入的工作任务，按**入口剩余截止**限时；超时/
    /// 截止按 Unavailable 处理（登记与密文保留，下一轮重试）。Android 侧
    /// 的领取变体自身也有截止门（破坏性提交前复查），迟到的任务不会破坏
    /// 可重读性。
    #[cfg(target_os = "android")]
    async fn take_web_login_result_bounded(
        &self,
        session: &str,
        deadline: std::time::Instant,
    ) -> rclaw_android::WebLoginTake {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return rclaw_android::WebLoginTake::Unavailable;
        }
        let session = session.to_string();
        let job = tauri::async_runtime::spawn_blocking(move || {
            rclaw_android::take_web_login_result_with_deadline(&session, deadline)
        });
        match tokio::time::timeout(remaining, job).await {
            Ok(Ok(outcome)) => outcome,
            _ => rclaw_android::WebLoginTake::Unavailable,
        }
    }

    /// 该会话是否仍持有关闭条目（R27-08）：缓存命中的终态其关闭条目与见证
    /// 可能早已消费，命令层据它跳过退净等待（否则白等满预算）。
    pub fn closing_owner(&self, session: &str) -> Option<String> {
        self.closing
            .lock()
            .ok()?
            .iter()
            .find(|item| item.session == session)
            .map(|item| item.owner.clone())
    }

    /// 消费**单个**会话的退净记录（R25-08）：快照本会话的关闭条目后，在关
    /// 闭表锁**外**判活与清证；返回 owner 的调用方精确放槽。
    ///
    /// R43-01：快照必须取到关闭条目——没有条目说明该会话的终态早已移交完
    /// 毕（或从未登记），立即返回 None；绝不因为「没有条目」就进入判活/清
    /// 证（那会删掉 finisher 尚未移交的退出见证与结果文件）。
    pub fn consume_released(&self, session: &str) -> Option<String> {
        // R42-06：快照（短临界区）——判活与清证在关闭表锁**外**执行（不再
        // 让并发关闭表快照/撤表在命令 future 上同步等待）。
        let snapshot = {
            let guard = self.closing.lock().ok()?;
            guard
                .iter()
                .find(|item| item.session == session)
                .map(|item| (item.owner.clone(), item.released))?
        };
        if snapshot.1 {
            // R41-04：已消费（released）条目直接重放 owner（无需重建磁盘见
            // 证）；调用方放槽后由 remove_released_closing 撤下。
            return Some(snapshot.0);
        }
        if !self.process_exited(session) {
            return None;
        }
        // R39-06：见证清理**成功**才标记消费；失败保留条目与见证（下一轮
        // 重试续清）。
        if !self.consume_exit_witness_with_deadline(
            session,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        ) {
            return None;
        }
        // 回表按**同一对 session/owner** 标记 released（短临界区；**不删条
        // 目**——调用方放槽后由 remove_released_closing 撤下，等待方超时后
        // 仍可重放）。
        let mut guard = self.closing.lock().ok()?;
        let index = guard.iter().position(|item| item.session == session)?;
        guard[index].released = true;
        Some(guard[index].owner.clone())
    }

    #[cfg_attr(target_os = "android", allow(clippy::needless_return))]
    /// Android 登录进程是否已退出（桌面恒为 true：浏览器关闭即可清理）。
    pub fn process_exited(&self, id: &str) -> bool {
        #[cfg(target_os = "android")]
        {
            return rclaw_android::web_login_process_exited(id);
        }
        #[cfg(not(target_os = "android"))]
        {
            // 桌面没有独立进程：以「浏览器已关闭 + profile 已删」作为退净判据。
            // 缺少退出见证 = 未退净（R25-04）：仍有 owner 的会话不能因为
            // 标志缺失被当成已关闭而放槽。
            self.closed_flags
                .lock()
                .ok()
                .and_then(|guard| guard.get(id).cloned())
                .map(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
                .unwrap_or(false)
        }
    }

    /// 判活/目录清理收**绝对截止**（R37-10）：桌面无独立进程，截止无意义。
    #[cfg_attr(not(target_os = "android"), allow(unused_variables))]
    pub fn process_exited_with_deadline(&self, id: &str, deadline: std::time::Instant) -> bool {
        #[cfg(target_os = "android")]
        {
            rclaw_android::web_login_process_exited_with_deadline(id, deadline)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = deadline;
            // 桌面没有独立进程：以「浏览器已关闭」作为退净判据。
            self.closed_flags
                .lock()
                .ok()
                .and_then(|guard| guard.get(id).cloned())
                .map(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
                .unwrap_or(false)
        }
    }

    /// 登记一个桌面会话的关闭标志（启动时调用），供 `process_exited` 查询。
    #[cfg_attr(target_os = "android", allow(dead_code))]
    fn track_closed_flag(&self, id: &str) -> Arc<std::sync::atomic::AtomicBool> {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if let Ok(mut guard) = self.closed_flags.lock() {
            guard.insert(id.to_string(), flag.clone());
            // 有界：只淘汰**已完成**的退出见证（R25-04）。未关闭会话的标志
            // 一旦被淘汰，`process_exited` 会失去见证并在取消/保存终态误放槽。
            if guard.len() > 32 {
                let done: Vec<String> = guard
                    .iter()
                    .filter(|(_, flag)| flag.load(std::sync::atomic::Ordering::SeqCst))
                    .map(|(key, _)| key.clone())
                    .collect();
                let excess = guard.len() - 32;
                for key in done.into_iter().take(excess) {
                    guard.remove(&key);
                }
            }
        }
        flag
    }

    #[cfg_attr(target_os = "android", allow(clippy::needless_return))]
    #[allow(clippy::too_many_arguments)]
    /// 新建登录会话（不阻塞导航；失败状态由 poll 返回）。
    ///
    /// `login_id` 由宿主预先分配（并已用它占住启动槽）：桌面直接用这个 id 作登记键，
    /// Android 沿用原生会话 id 作键，但两者都记下 `slot_owner = login:{login_id}`。
    pub fn start(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        home: &std::path::Path,
        vendor: WebVendor,
        expected_generation: u64,
        login_id: String,
        slot_owner: String,
        // 登录窗起始 URL（`resolve_login_start_url` 解析；mimo 为 API 401 的
        // loginUrl，其余厂商为静态 login_url）。与 vendor.login_url() 分开：
        // 起始页可以是 passport 域，提取/轮询门的目标 origin 另行传给宿主。
        start_url: &str,
    ) -> Result<String, String> {
        #[cfg(target_os = "android")]
        {
            let _ = (app, home, login_id);
            // 同一时刻只允许一个登录/验证会话（登录与验证码共用宿主占位）。
            if let Ok(guard) = self.android.lock() {
                if !guard.is_empty() {
                    return Err("已有进行中的登录窗口，请先完成或取消".to_string());
                }
            }
            let spec = login::spec(vendor);
            let session = rclaw_android::start_web_login(
                vendor.id(),
                start_url,
                // 提取/轮询门的目标 origin 与「回站」目标（vendor.login_url()）：
                // 起始 URL 可能是 passport 域，Activity 的 originHost 不能再从
                // 起始 URL 推导（2026-12-09 mimo）。
                vendor.api_origin(),
                vendor.login_url(),
                &spec,
            )
            .map_err(|error| error.to_string())?;
            if let Ok(mut guard) = self.android.lock() {
                guard.insert(
                    session.clone(),
                    AndroidLogin {
                        vendor,
                        expected_generation,
                        outcome: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                        pending_result: Arc::new(Mutex::new(None)),
                        submit: Arc::new(tokio::sync::Mutex::new(())),
                        slot_owner,
                        cancel: tokio_util::sync::CancellationToken::new(),
                        finisher: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        finished_result: Arc::new(Mutex::new(None)),
                        finished: Arc::new(tokio::sync::Notify::new()),
                    },
                );
            }
            return Ok(session);
        }
        #[cfg(not(target_os = "android"))]
        {
            self.start_desktop(
                app,
                home,
                vendor,
                expected_generation,
                login_id,
                slot_owner,
                start_url,
            )
        }
    }

    /// 桌面（Windows）登录窗口：原生 WebView2（首选，与 Android WebLoginActivity
    /// 同构）；WebView2 运行时缺失/窗口创建失败时回落独立 Chromium+CDP（方案 C）。
    #[cfg(not(target_os = "android"))]
    #[allow(clippy::too_many_arguments)]
    fn start_desktop(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        home: &std::path::Path,
        vendor: WebVendor,
        expected_generation: u64,
        login_id: String,
        slot_owner: String,
        start_url: &str,
    ) -> Result<String, String> {
        if !cfg!(target_os = "windows") {
            let _ = (app, login_id, slot_owner);
            return Err("当前平台尚未接入独立登录窗口（仅支持 Windows / Android）".to_string());
        }
        let mut guard = self.lock();
        // 不复用旧窗口：每个宿主 UUID 一个独立 profile，旧窗口若仍在跑会让
        // 「同一时刻只允许一个登录」这条约束失去意义（A08）。
        // 清理超过 10 分钟的僵死会话。
        guard.retain(|_, session| session.created.elapsed().as_secs() < 600);
        let id = login_id;
        let profile_dir = home
            .join("web-login")
            .join(format!("profile-{}", NowStamp::stamp()));

        // 起始 URL 用解析结果（mimo 为 API 401 loginUrl）；提取/观察脚本仍钉在
        // 厂商 origin（vendor.login_url() 推导）——起始页可能是 passport 域。
        let url = start_url.to_string();
        // 只在登录页 origin 上安装观察脚本：子帧/中间跳转页不会执行它（R14-05）。
        let login_origin = tauri::Url::parse(vendor.login_url())
            .ok()
            .map(|url| {
                format!(
                    "{}://{}{}",
                    url.scheme(),
                    url.host_str().unwrap_or_default(),
                    url.port()
                        .map(|port| format!(":{port}"))
                        .unwrap_or_default()
                )
            })
            .unwrap_or_default();
        let init_script = format!(
            "if (window === window.top && location.origin === {}) {{ try {{ void ({}); }} catch (e) {{}} }}",
            serde_json::to_string(&login_origin).unwrap_or_else(|_| "\"\"".to_string()),
            login::spec(vendor).extract_js
        );
        // 方案 W：原生 WebView2 窗口（不依赖本机 Chrome/Edge）。失败回落 CDP。
        let browser = match crate::web_login_window::WebviewLogin::open(
            app,
            &format!("web-login-{id}"),
            &format!("{} 登录", vendor.label()),
            &url,
            &init_script,
            profile_dir.clone(),
        ) {
            Ok(webview) => {
                // 用户手动关窗（×/Alt+F4）= 窗口销毁：异步收尾会话（取消语义
                // → closing 表 + 关闭任务清理 profile → 下次 start 可放槽）；
                // 已提交/已取消的会话由 retire 的终态判定幂等拒绝。
                let sessions_on_destroy = self.clone();
                let retire_id = id.clone();
                webview.on_destroyed(move || {
                    // Fn 闭包：每次触发克隆一份再 move 进 spawn 的 future。
                    let sessions_on_destroy = sessions_on_destroy.clone();
                    let retire_id = retire_id.clone();
                    tauri::async_runtime::spawn(async move {
                        sessions_on_destroy.retire_desktop(&retire_id, None).await;
                    });
                });
                Arc::new(LoginBrowser::Webview(Arc::new(webview)))
            }
            Err(error) => {
                tracing::warn!(
                    vendor = vendor.id(),
                    %error,
                    "WebView2 登录窗口不可用，回落独立 Chromium（需本机 Chrome/Edge）"
                );
                let transport = Arc::new(HeadlessChromiumTransport::for_login(profile_dir.clone()));
                Arc::new(LoginBrowser::cdp(Arc::new(CdpBrowser::new(transport))))
            }
        };
        let (startup_tx, startup) = tokio::sync::watch::channel(false);
        let submit = Arc::new(tokio::sync::Mutex::new(()));
        let cancel = tokio_util::sync::CancellationToken::new();
        // 只登记标志；置位由关闭任务完成。
        self.track_closed_flag(&id);
        let session = LoginSession {
            vendor,
            browser: browser.clone(),
            profile_dir: profile_dir.clone(),
            state: "running".to_string(),
            error: None,
            created: Instant::now(),
            startup,
            persisted: false,
            expected_generation,
            submit: submit.clone(),
            outcome: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            slot_owner,
            cancel: cancel.clone(),
            saw_off_origin: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            silent_vendor_ticks: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            reloaded_after_login: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_doc_id: Arc::new(Mutex::new(String::new())),
        };
        guard.insert(id.clone(), session);
        drop(guard);
        let sessions = self.clone();
        let startup_id = id.clone();
        tauri::async_runtime::spawn(async move {
            // 首次导航前装上「每次新文档都执行」的提取/观察脚本：Kimi 这类
            // 「首个授权请求即携带契约头」的厂商才不会漏采（B16）。
            let result = {
                let _gate = submit.lock().await;
                let mut result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    result = browser.navigate_login_page(&url, &init_script) => result,
                };
                // 显示必须晚于销毁监听注册（建窗 hidden，slot-r2 P1）；事件
                // 循环按序处理消息：监听注册先入队，show 后入队。
                if result.is_ok() {
                    result = browser.show();
                }
                if result.is_ok() {
                    let _ = startup_tx.send(true);
                }
                result
            };
            if let Err(error) = result {
                tracing::warn!(vendor = vendor.id(), "登录窗口启动失败");
                sessions
                    .retire_desktop(&startup_id, Some(format!("登录窗口启动失败：{error}")))
                    .await;
            }
        });
        Ok(id)
    }

    /// 取消登录：与提交共用每会话门禁，只允许 `Running → Cancelled`。
    ///
    /// 已提交（凭据已发布）返回 `false`（取消不生效）；提交进行中则等它结束再判定。
    pub async fn cancel(self: &Arc<Self>, id: &str) -> bool {
        #[cfg(target_os = "android")]
        {
            let info = self
                .android
                .lock()
                .ok()
                .and_then(|guard| guard.get(id).cloned());
            if let Some(info) = info {
                let _gate = info.submit.lock().await;
                if info.outcome.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                    return false;
                }
                let removed = self
                    .android
                    .lock()
                    .map(|mut guard| {
                        if guard.contains_key(id) {
                            // 先交接 owner，再移除活动登记（R25-08）：即使取消
                            // 命令的等待被丢弃，回收也能放槽。
                            defer_release_in(&self.closing, id, &info.slot_owner);
                            guard.remove(id).is_some()
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !removed {
                    return false;
                }
                info.outcome.store(2, std::sync::atomic::Ordering::SeqCst);
                info.cancel.cancel();
                rclaw_android::revoke_web_login_session(id);
                return true;
            }
        }
        let sessions = self.clone();
        let id = id.to_string();
        // 关闭事务接管取消信号后自行收尾，调用方断开也不会留下登记。
        tauri::async_runtime::spawn(async move { sessions.retire_desktop(&id, None).await })
            .await
            .unwrap_or(false)
    }

    async fn retire_desktop(&self, id: &str, failure: Option<String>) -> bool {
        let (gate, outcome) = {
            let guard = self.lock();
            match guard.get(id) {
                Some(session) => {
                    if !*session.startup.borrow() {
                        session.cancel.cancel();
                    }
                    (session.submit.clone(), session.outcome.clone())
                }
                None => return false,
            }
        };
        let _gate = gate.lock().await;
        if outcome.load(std::sync::atomic::Ordering::SeqCst) == 1 {
            // 凭据已发布：取消不生效（否则会把刚提交的账号删掉）。
            return false;
        }
        let session = {
            let mut guard = self.lock();
            let Some(session) = guard.get(id) else {
                return false;
            };
            let outcome = match failure {
                Some(error) => {
                    self.remember_finished(id, &Err(error));
                    3
                }
                None => 2,
            };
            session
                .outcome
                .store(outcome, std::sync::atomic::Ordering::SeqCst);
            session.cancel.cancel();
            defer_release_in(&self.closing, id, &session.slot_owner);
            guard.remove(id)
        };
        let Some(session) = session else {
            return false;
        };
        let closed_flag = self
            .closed_flags
            .lock()
            .ok()
            .and_then(|guard| guard.get(id).cloned());
        // 关闭与目录清理是一个整体（R23-08/R24-06）：两者都成功才置「退净」，
        // 失败保留任务，由启动入口的回收流程重试；同一会话单飞。
        dispatch_desktop_close(
            &self.desktop_close_jobs,
            id,
            session.browser.clone(),
            session.profile_dir.clone(),
            closed_flag,
        );
        true
    }

    /// 轮询一次：完成则提取 + 保存 + 刷新目录并关闭窗口。
    pub async fn poll(
        &self,
        web: &Arc<rclaw_runtime::web_models::WebModels>,
        id: &str,
    ) -> Result<LoginPoll, String> {
        #[cfg(target_os = "android")]
        if let Some(poll) = self.poll_android(web, id).await? {
            return Ok(poll);
        }
        let (
            vendor,
            browser,
            persisted,
            submit,
            outcome,
            expected_generation,
            session_cancel,
            startup,
            saw_off_origin,
            silent_vendor_ticks,
            reloaded_after_login,
            last_doc_id,
        ) = {
            let guard = self.lock();
            let Some(session) = guard.get(id) else {
                return self
                    .cached_finished(id)
                    .unwrap_or_else(|| Err("登录窗口已关闭".to_string()));
            };
            let startup = *session.startup.borrow();
            (
                session.vendor,
                session.browser.clone(),
                session.persisted,
                session.submit.clone(),
                session.outcome.clone(),
                session.expected_generation,
                session.cancel.clone(),
                startup,
                session.saw_off_origin.clone(),
                session.silent_vendor_ticks.clone(),
                session.reloaded_after_login.clone(),
                session.last_doc_id.clone(),
            )
        };
        if persisted {
            return Ok(LoginPoll::ready(vendor));
        }
        if !startup {
            return Ok(LoginPoll::running(
                vendor,
                Some("正在打开厂商登录页…".to_string()),
            ));
        }

        // 只在厂商自己的页面上提取：防止被重定向到中间页/第三方登录页时误采。
        // 提示带当前实际地址（白屏/被劫持页自描述，v2.8.55 白屏排查需要）。
        // current_url 提升到 match 外：回站 reload 兜底（!complete 分支）还要
        // 用它判定 API JSON 落点。
        let current = browser.current_url().await;
        let origin = match &current {
            Ok(url) => match login_origin_for_url(url, vendor) {
                Some(origin) => origin,
                None => {
                    // 诊断提示只保留协议/主机名，不透出 query/fragment（用户
                    // 可能截图分享；自定义协议参数等敏感内容不上屏）。
                    let where_at = match tauri::Url::parse(url) {
                        Ok(parsed) => parsed
                            .host_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("{}（无主机名）", parsed.scheme())),
                        Err(_) => "地址不可用".to_string(),
                    };
                    // passport 链路标记（2026-12-09 mimo；主帧 host 判定，轮询
                    // 级采样——快速 SSO 的往返窗口与 Android 一致存在缺口，
                    // 桌面无主帧回调可挂，接受该窗口）。
                    if let Some(host) = tauri::Url::parse(url)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string))
                    {
                        let host = host.to_ascii_lowercase();
                        if host == "xiaomi.com" || host.ends_with(".xiaomi.com") {
                            saw_off_origin.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    // 连续回站计数只在厂商域上累计：离站即清零。
                    silent_vendor_ticks.store(0, std::sync::atomic::Ordering::SeqCst);
                    return Ok(LoginPoll::running(
                        vendor,
                        Some(format!("等待登录页…（当前窗口：{where_at}）")),
                    ));
                }
            },
            Err(error) if *error == rclaw_tools::cdp_browser::LOGIN_PAGE_UNAVAILABLE => {
                self.retire_desktop(id, Some(error.clone())).await;
                return Err(error.clone());
            }
            Err(error) => return Ok(LoginPoll::running(vendor, Some(error.clone()))),
        };
        let spec = login::spec(vendor);
        // 先跑提取脚本再看完成标记：Kimi 的授权头只能在真实 `/apiv2` 请求上
        // 观察到，hook 必须在登录请求发出之前就装上（§16.2/§21.5）。
        // 求值失败按四类提示交还本轮（评审 ws-r3 P2-01 / ws-r4 P2-02）：守卫
        // 空串=文档身份不符；宿主等待截止=提取超时；非空 JSON 解析失败与其
        // 余求值错误=读取失败重试。不再压成空值继续。
        // 文档身份与提取合并为**一次** eval。历史定案（评审 r1）：旧首段 eval
        // 的表达式带尾分号，进入 `() => (表达式)` 后是**语法错误**——整段脚本
        // 不解析、不上报（探针表象=静默必死，5/5 复现），nonce 恒空 →
        // same_document 恒假 → 登录永不完成。合并后单段完成「文档标记 + 完成
        // 标志 + 提取字段」，标记改用**每文档稳定 ID**（`__rclawDoc ||=`，优先
        // crypto.randomUUID、缺该 API 时用 getRandomValues 十六进制兜底，
        // 评审 r2 P2-02）：同文档重派发读到同一 ID；同源整页导航后新文档拿到
        // 不同 ID/空值，提交锁内复核以 ID 对比识别换文档（A07：材料不得跨文
        // 档拼接）。返回值显式 JSON.stringify：CDP 的 evaluate_string 只读取
        // 字符串形式的 result.value（协议本身支持对象按值返回，限制在本项目
        // 读取器——评审 r2 P2-03），WebView2 经 eval_with_callback 原生回调
        // 解包后交付原样字符串，CDP 直接从 result.value 取字符串，两端解析
        // 同构（评审 r1 P1-02）。
        let wrapped = format!(
            "(() => {{ if (window !== window.top || location.origin !== {}) return ''; window.__rclawDoc = window.__rclawDoc || (function () {{ try {{ if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {{ return crypto.randomUUID(); }} if (typeof crypto !== 'undefined' && crypto.getRandomValues) {{ return Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, '0')).join(''); }} }} catch (e) {{}} return ''; }})(); const d = {}; const out = (d && typeof d === 'object') ? d : {{}};              let complete = false; try {{ complete = !!({}); }} catch (e) {{ complete = false; }}              out.__rclawDoc = window.__rclawDoc || ''; out.__rclawComplete = complete; out.readyState = document.readyState; return JSON.stringify(out); }})()",
            serde_json::to_string(origin).unwrap_or_default(),
            spec.extract_js,
            spec.complete_js
        );
        let script = {
            // 四分支显式化（评审 ws-r3 P2-01）：空串=文档身份不符（顶层/origin
            // 守卫显式返回空串）；非空解析失败/普通 Err=读取失败；只有两端的
            // 确认超时错误标识才显示「提取超时」——异常正文可能恰好含「超时」
            // 字样。
            let parsed = match browser.evaluate_json(&wrapped).await {
                Ok(raw) if raw.is_empty() => Ok(serde_json::Value::Null),
                Ok(raw) => serde_json::from_str::<serde_json::Value>(&raw)
                    .map_err(|_| "登录页读取失败，正在重试…".to_string()),
                Err(error) => Err(
                    if error == "登录页脚本执行超时" || error == "CDP 命令 Runtime.evaluate 超时"
                    {
                        "登录页提取超时，正在重试…".to_string()
                    } else {
                        "登录页读取失败，正在重试…".to_string()
                    },
                ),
            };
            match parsed {
                Ok(script) => script,
                Err(note) => return Ok(LoginPoll::running(vendor, Some(note))),
            }
        };
        // 提取回包的文档 ID 必须非空：守卫空串或缺少有效文档 ID 的回包按
        // 「等待重新提取」处理（评审 r1：合并后 same_document 的筛选语义；
        // 解析失败/异常回包已在上方求值分支提前返回——评审 ws-r4 P2-02）。
        let doc_id = script
            .get("__rclawDoc")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        if doc_id.is_empty() {
            return Ok(LoginPoll::running(
                vendor,
                Some("页面已跳转，等待重新提取…".to_string()),
            ));
        }
        let complete = script
            .get("__rclawComplete")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if !complete {
            // 回站 reload 兜底（2026-12-09 mimo，与 Android WebLoginActivity
            // 同构，评审 r6 后用户指示桌面同修）：passport 链完成后落在厂商域
            // 的**应用外落点**（API JSON 页/营销落地页），SPA 的 ph/userId 完成
            // 标记要等登录后的应用页面触发 API 才会种上，外落点永远等不到。
            // 仅限 Mimo，会话内一次（CAS 去重防循环）；换文档即清零连续计数
            // （文档代次绑定，对齐 Android 的 pageGeneration 语义）。
            if vendor == WebVendor::Mimo {
                let doc_id = script
                    .get("__rclawDoc")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string();
                // 文档代次判定与计数更新在锁内完成、锁外决策：std MutexGuard
                // 非 Send，不得跨 .await 持有（tauri command future 必须 Send）。
                let (_doc_changed, ticks, saw_off) = {
                    let mut last_doc = last_doc_id
                        .lock()
                        .map_err(|_| "登录会话状态损坏".to_string())?;
                    if *last_doc != doc_id {
                        *last_doc = doc_id;
                        silent_vendor_ticks.store(0, std::sync::atomic::Ordering::SeqCst);
                        (
                            true,
                            0u32,
                            saw_off_origin.load(std::sync::atomic::Ordering::SeqCst),
                        )
                    } else {
                        let ticks =
                            silent_vendor_ticks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            false,
                            ticks + 1,
                            saw_off_origin.load(std::sync::atomic::Ordering::SeqCst),
                        )
                    }
                };
                let api_landing = current
                    .as_deref()
                    .ok()
                    .and_then(|value| {
                        tauri::Url::parse(value)
                            .ok()
                            .map(|parsed| parsed.path().to_string())
                    })
                    .map(|path| path == "/studio/open-apis/user/mi/get")
                    .unwrap_or(false);
                // 触发点 a：R2 链的明确落点——API JSON 页（user/mi/get），检测到
                // 即回站（无等待）；触发点 b：落地页兜底（见过 passport + 回站
                // 连续 5 轮未完成）。会话内一次（CAS 去重）；导航失败回滚标志，
                // 下一轮重试。
                if (api_landing || (saw_off && ticks >= 5))
                    && reloaded_after_login
                        .compare_exchange(
                            false,
                            true,
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                        )
                        .is_ok()
                {
                    tracing::info!(
                        vendor = vendor.id(),
                        "回站 reload：外落点等不到完成标记，导航回厂商起始页"
                    );
                    if let Err(error) = browser.navigate_reload(vendor.login_url()).await {
                        tracing::warn!(vendor = vendor.id(), %error, "回站导航失败（标志回滚，下轮重试）");
                        reloaded_after_login.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
            return Ok(LoginPoll::running(vendor, None));
        }
        // 完成为真也先等本次提取的文档完成解析（readyState≠loading）再读
        // cookie：cookies_for_url 在 Windows 事件处理器内阻塞等待（tauri 文档
        // 明载同步上下文有死锁风险；装载期是否真死锁仍是待验证假设——评审
        // ws-r1 P2-03）。interactive/complete 都放行；提交后的读取本机实测
        // 0~1ms 完成。
        // 装载门控只收 WebView2 原生路径：CDP 的 cookie 读取是异步协议请求，
        // 没有 WebView2 同步 Cookie API 的调用约束（评审 ws-r2 P1-01）。
        #[cfg(not(target_os = "android"))]
        let is_webview = matches!(browser.as_ref(), LoginBrowser::Webview(_));
        #[cfg(target_os = "android")]
        let is_webview = false;
        let ready_state = script.get("readyState").and_then(|value| value.as_str());
        if ready_state == Some("loading") && is_webview {
            return Ok(LoginPoll::running(
                vendor,
                Some("等待页面装载完成…".to_string()),
            ));
        }

        // 提取脚本执行期间文档可能被跳转：复核仍是同一获准顶层文档，
        // 否则本轮捕获作废（下次轮询重新提取）。
        match browser.current_url().await {
            Ok(url) if login_origin_for_url(&url, vendor) == Some(origin) => {}
            _ => {
                return Ok(LoginPoll::running(
                    vendor,
                    Some("页面已跳转，等待重新提取…".to_string()),
                ))
            }
        }
        // 只取**逐端点 cookie URL**（LoginSpec.cookie_urls，A07）实际会携带的
        // cookie：浏览器按 domain/path/secure 匹配，origin 根会把其它 path 的
        // 同名 cookie 也捞进来（歧义源）。
        // 逐端点捕获（R19-07）：保留「URL → 该端点实际会携带的 cookie」的归属，
        // 凭据按用途取用；合并表只服务单用途厂商。
        let host = origin.trim_start_matches("https://");
        let mut cookies_by_url: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        // 同一 URL 内同名不同值（R21-05/R22-10）：按 URL 记录，供 `build_credential`
        // 只对本用途的 URL 生效。
        let mut ambiguous_by_url: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for url in spec.cookie_urls {
            if vendor == WebVendor::Zai
                && !url
                    .strip_prefix(origin)
                    .is_some_and(|path| path.starts_with('/'))
            {
                continue;
            }
            // 读取失败 ≠ 空端点（R22-10）：保留为空端点会把「没采到」当成有效材料。
            let list = match browser.cookies_for_urls(&[*url]).await {
                Ok(list) => list,
                Err(error) => {
                    tracing::warn!(%error, "读取登录 Cookie 失败，本轮捕获作废");
                    return Ok(LoginPoll::running(
                        vendor,
                        Some("读取登录 Cookie 失败，正在重试…".to_string()),
                    ));
                }
            };
            let mut per: BTreeMap<String, String> = BTreeMap::new();
            // 原值比较表（R23-04）：空值也参与同名重复判定；输出表只保留非空值。
            let mut raw_values: BTreeMap<String, String> = BTreeMap::new();
            let mut url_ambiguous: Vec<String> = Vec::new();
            for cookie in list {
                if cookie.name.is_empty() {
                    continue;
                }
                // Cookie 型厂商（cookies_all）：capture 该端点会携带的全部 cookie。
                if !spec.cookies_all && !spec.cookies.contains(&cookie.name.as_str()) {
                    continue;
                }
                let domain = cookie.domain.trim_start_matches('.').to_ascii_lowercase();
                let same_domain = domain.is_empty()
                    || host == domain
                    || host.ends_with(&format!(".{domain}"))
                    || domain.ends_with(&format!(".{host}"));
                if !same_domain {
                    continue;
                }
                match raw_values.get(&cookie.name) {
                    // 空值与非空值也算重复名：无法确定哪一份适用，记歧义。
                    Some(existing) if existing != &cookie.value => {
                        url_ambiguous.push(cookie.name.clone());
                        continue;
                    }
                    Some(_) => {}
                    None => {
                        raw_values.insert(cookie.name.clone(), cookie.value.clone());
                    }
                }
                if !cookie.value.is_empty() {
                    per.insert(cookie.name, cookie.value);
                }
            }
            url_ambiguous.sort();
            url_ambiguous.dedup();
            if !url_ambiguous.is_empty() {
                ambiguous_by_url.insert((*url).to_string(), url_ambiguous);
            }
            cookies_by_url.insert((*url).to_string(), per);
        }
        // 合并表（兼容入口）：不同用途允许同名异值（R20-06），这里只做 first-wins；
        // 用途内的歧义由 `build_credential` 按用途分别拒绝（整轮作废的判断收口到那里）。
        let mut map = BTreeMap::new();
        for per in cookies_by_url.values() {
            for (name, value) in per {
                map.entry(name.clone()).or_insert_with(|| value.clone());
            }
        }
        let capture = LoginCapture {
            origin: Some(origin.to_string()),
            script,
            cookies: map,
            cookies_by_url,
            per_url: true,
            ambiguous_by_url,
            authorization: None,
        };
        let mut credential = match login::build_credential(vendor, &capture) {
            Ok(credential) => credential,
            Err(error) => {
                // 完成标记为真但字段不全（页面刚跳转/风控中间页）：继续等待。
                return Ok(LoginPoll::running(vendor, Some(error.to_string())));
            }
        };
        // 身份校验：游客/未完成登录不得保存为成功。
        match rclaw_llm::web::vendors::verify_for_login(&mut credential, Some(&session_cancel))
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                return Ok(LoginPoll::running(
                    vendor,
                    Some("登录尚未完成（身份校验未通过）".to_string()),
                ))
            }
            Err(error) => {
                return Ok(LoginPoll::running(
                    vendor,
                    Some(format!("身份校验失败：{error}")),
                ))
            }
        }
        // 提交临界区（§21.5）：与取消共用每会话提交锁；只有开始登录时的凭据代际
        // 未变才发布，取消先置 Cancelled 则回滚本代（旧凭据不受影响）。
        let _submit = submit.lock().await;
        // 文档复核移到取得提交权之后（R19-07）：最终发布的必须是这次捕获的文档，
        // 提交权之前页面被换掉（同源导航）一律作废本轮。
        match browser.current_url().await {
            Ok(url) if login_origin_for_url(&url, vendor) == Some(origin) => {}
            _ => {
                return Ok(LoginPoll::running(
                    vendor,
                    Some("页面已跳转，等待重新提取…".to_string()),
                ))
            }
        }
        // 复核只读当前文档的稳定 ID（IIFE 形状 + 顶层/origin 门）。要点
        // （评审 r1 P0-01）：回传是**裸字符串**，直接与提取轮 ID 比较，不走
        // JSON 解析。三分支（评审 ws-r2 P2-01）：Err=读取失败（区别于文档
        // 身份不符）、Ok 但 ID 不符/为空=文档已换、匹配=继续提交。
        match browser
            .evaluate_json(&format!(
                "(() => {{ if (window !== window.top || location.origin !== {}) return ''; return window.__rclawDoc || ''; }})()",
                serde_json::to_string(origin).unwrap_or_default()
            ))
            .await
        {
            Ok(raw) if raw == doc_id => {}
            Ok(_) => {
                return Ok(LoginPoll::running(
                    vendor,
                    Some("页面已跳转，等待重新提取…".to_string()),
                ))
            }
            Err(_) => {
                return Ok(LoginPoll::running(
                    vendor,
                    Some("登录页读取失败，正在重试…".to_string()),
                ))
            }
        }
        {
            let guard = self.lock();
            let still = guard
                .get(id)
                .map(|session| {
                    session.state == "running"
                        && session.outcome.load(std::sync::atomic::Ordering::SeqCst) == 0
                })
                .unwrap_or(false);
            if !still {
                return Ok(LoginPoll::running(vendor, Some("登录已取消".to_string())));
            }
        }
        let saved = web
            .save_login_credential_if(&credential, expected_generation)
            .await;
        if let Err(error) = saved {
            let close = {
                let mut guard = self.lock();
                if let Some(session) = guard.get_mut(id) {
                    session
                        .outcome
                        .store(3, std::sync::atomic::Ordering::SeqCst);
                    session.state = "error".to_string();
                    session.error = Some(format!("保存登录凭据失败: {error}"));
                }
                guard.get(id).map(|session| {
                    (
                        session.browser.clone(),
                        session.profile_dir.clone(),
                        session.slot_owner.clone(),
                    )
                })
            };
            if let Some((_, _, owner)) = close.as_ref() {
                defer_release_in(&self.closing, id, owner);
            }
            // 终态错误与成功/取消同口径登记关闭任务（R24-06）：即使前端不再发
            // 取消 IPC，后续启动回收也能关掉浏览器并释放槽。
            if let Some((browser, profile_dir, _)) = close {
                let closed_flag = self
                    .closed_flags
                    .lock()
                    .ok()
                    .and_then(|guard| guard.get(id).cloned());
                dispatch_desktop_close(
                    &self.desktop_close_jobs,
                    id,
                    browser,
                    profile_dir,
                    closed_flag,
                );
            }
            // 终态后移除活动登记（R26-05）：迟到的取消找不到会话，不会按同一
            // owner 再建一个关闭 job。
            self.lock().remove(id);
            return Err(format!("保存登录凭据失败: {error}"));
        }
        // 提交与取消共用同一门禁：到这里取消只可能是「已提交 → 未生效」，
        // 不再做保存后的代际回滚（那会删掉刚发布的账号）。
        let committed = {
            let mut guard = self.lock();
            match guard.get_mut(id) {
                Some(session) => {
                    outcome.store(1, std::sync::atomic::Ordering::SeqCst);
                    session.persisted = true;
                    session.state = "ready".to_string();
                    true
                }
                None => false,
            }
        };
        if !committed {
            // 登记被清理（极端的 10 分钟保留期竞态）：凭据已发布，按成功返回。
            tracing::warn!(vendor = vendor.id(), "登录会话登记已被清理，凭据已发布");
        }
        // 登录成功立即刷新目录（失败保留内置清单，UI 标 stale）。
        let web_clone = web.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(error) = web_clone.refresh_catalog(vendor).await {
                tracing::warn!(vendor = vendor.id(), %error, "登录后刷新模型目录失败");
            }
        });
        let browser_close = browser.clone();
        let profile = {
            let guard = self.lock();
            guard
                .get(id)
                .map(|session| (session.profile_dir.clone(), session.slot_owner.clone()))
        };
        if let Some((_, owner)) = profile.as_ref() {
            defer_release_in(&self.closing, id, owner);
        }
        let closed_flag = self
            .closed_flags
            .lock()
            .ok()
            .and_then(|guard| guard.get(id).cloned());
        if let Some((profile, _)) = profile {
            dispatch_desktop_close(
                &self.desktop_close_jobs,
                id,
                browser_close,
                profile,
                closed_flag,
            );
        }
        Ok(LoginPoll::ready(vendor))
    }
}

/// 登记并派发一次桌面关闭（R24-06）：同一会话复用一个任务；已有同会话任务
/// （失败留下的）时直接复用它的状态，不覆盖。
fn dispatch_desktop_close(
    jobs: &DesktopCloseJobs,
    session: &str,
    browser: Arc<LoginBrowser>,
    profile_dir: std::path::PathBuf,
    closed_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
) {
    let job = DesktopCloseJob {
        browser,
        profile_dir,
        closed_flag,
        attempt: Arc::new(Mutex::new(None)),
        done: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let job = {
        let Ok(mut guard) = jobs.lock() else {
            return;
        };
        if let Some(existing) = guard.get(session) {
            existing.clone()
        } else {
            guard.insert(session.to_string(), job.clone());
            job
        }
    };
    spawn_desktop_close(jobs.clone(), session.to_string(), job);
}

/// 单飞派发（R24-06/R26-09/R27-07）：返回**这一次尝试**的完成信号——检查、
/// 加入与创建在同一把 attempt 锁内串行（加入者不会读到 None 或旧信号）；
/// 上一次尝试已完成（信号已置 true）时开新尝试；无法判定时返回 None。
fn spawn_desktop_close(
    jobs: DesktopCloseJobs,
    session: String,
    job: DesktopCloseJob,
) -> Option<Arc<std::sync::atomic::AtomicBool>> {
    let mut slot = job.attempt.lock().ok()?;
    if let Some(current) = slot.as_ref() {
        if !current.load(std::sync::atomic::Ordering::SeqCst) {
            return Some(current.clone());
        }
    }
    let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    *slot = Some(signal.clone());
    drop(slot);
    let done = signal.clone();
    tauri::async_runtime::spawn(async move {
        finish_desktop_login_close(jobs, session, job).await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    Some(signal)
}

/// 宿主关闭表交接（R25-08）：终态路径在**移除活动登记之前**调用，保证即使
/// 调用方（命令）在等待中被丢弃，owner 也一定有人接管。
fn defer_release_in(
    closing: &std::sync::Arc<Mutex<Vec<ClosingLogin>>>,
    session: &str,
    owner: &str,
) {
    if let Ok(mut guard) = closing.lock() {
        if !guard.iter().any(|item| item.session == session) {
            guard.push(ClosingLogin {
                session: session.to_string(),
                owner: owner.to_string(),
                released: false,
            });
        }
    }
}

/// 桌面登录窗口的可重试关闭（R23-08/R24-06）：close 成功且目录删除成功才置
/// 退净标志；失败保留任务，由启动入口的 `retry_and_drain` 再次触发。
async fn finish_desktop_login_close(jobs: DesktopCloseJobs, session: String, job: DesktopCloseJob) {
    // 在途身份由 attempt 槽承载（R27-07）：任务结束时置完成位，下一次派发开
    // 新尝试；这里不再单独管理 in_flight 位。
    if job.done.load(std::sync::atomic::Ordering::SeqCst) {
        if let Ok(mut guard) = jobs.lock() {
            guard.remove(&session);
        }
        return;
    }
    let closed = job.browser.close().await.is_ok();
    let _ = tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let dir_gone = closed
        && match std::fs::remove_dir_all(&job.profile_dir) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                matches!(std::fs::symlink_metadata(&job.profile_dir), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            }
            Err(_) => false,
        };
    if dir_gone {
        job.done.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(flag) = job.closed_flag.as_ref() {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Ok(mut guard) = jobs.lock() {
            guard.remove(&session);
        }
    } else {
        tracing::warn!(session, "登录窗口关闭/目录清理失败，保留待重试");
    }
}

impl WebLoginSessions {
    /// Android：取走 `:weblogin` 进程回传的结果；没有结果 = 继续等待。
    #[cfg(target_os = "android")]
    async fn poll_android(
        &self,
        web: &Arc<rclaw_runtime::web_models::WebModels>,
        id: &str,
    ) -> Result<Option<LoginPoll>, String> {
        let session_info = {
            let guard = self
                .android
                .lock()
                .map_err(|_| "登录会话锁损坏".to_string())?;
            guard.get(id).cloned()
        };
        let Some(info) = session_info else {
            return match self.cached_finished(id) {
                Some(result) => result.map(Some),
                None => Err("登录窗口已关闭".to_string()),
            };
        };
        // 并发轮询必须串行：先取提交门禁，再复核会话仍登记（已被首轮收尾则直接返回）。
        let submit_gate = info.submit.clone();
        let gate = submit_gate.lock().await;
        // 已持有登记但终态已发布（R26-08）：排队等闸门期间 finisher 可能已完成
        // 保存并撤销活动项——直接返回同一份结果，不报「窗口已关闭」。
        if let Some(result) = info
            .finished_result
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
        {
            return result.map(Some);
        }
        if self
            .android
            .lock()
            .ok()
            .and_then(|guard| guard.get(id).cloned())
            .is_none()
        {
            return match self.cached_finished(id) {
                Some(result) => result.map(Some),
                None => Err("登录窗口已关闭".to_string()),
            };
        }
        let vendor = info.vendor;
        // 结果先落到宿主登记：即使本次 poll 的 future 被丢弃，收口任务仍能继续。
        let mut claimed = {
            let cached = info
                .pending_result
                .lock()
                .map_err(|_| "登录结果锁损坏".to_string())?
                .clone();
            match cached {
                Some(_) => true,
                None => match rclaw_android::take_web_login_result(id) {
                    rclaw_android::WebLoginTake::Result(raw) => {
                        if let Ok(mut slot) = info.pending_result.lock() {
                            *slot = Some(raw);
                        }
                        true
                    }
                    // 暂时读失败（R27-05）：保留登记与结果文件，等下一轮重试，
                    // 绝不能在这个分支里判死或撤销。
                    rclaw_android::WebLoginTake::Unavailable => {
                        return Ok(Some(LoginPoll::running(vendor, None)));
                    }
                    rclaw_android::WebLoginTake::Empty => false,
                },
            }
        };
        if !claimed {
            // 无结果路径仍然持有提交门禁（R25-07）：判死与「落明确失败」之间
            // 不允许另一轮 poll 领走结果。先确认进程退出，再在闸门内重取一次
            // 结果（原生可能刚送出），仍无结果才撤销登记。
            if !rclaw_android::web_login_process_exited(id) {
                return Ok(Some(LoginPoll::running(vendor, None)));
            }
            match rclaw_android::take_web_login_result(id) {
                rclaw_android::WebLoginTake::Result(raw) => {
                    if let Ok(mut slot) = info.pending_result.lock() {
                        *slot = Some(raw);
                    }
                    claimed = true;
                }
                // 暂时读失败（R27-05）：进程已退出但结果读不出来——保留登记
                // 与文件，等下一轮 poll 重试领取。
                rclaw_android::WebLoginTake::Unavailable => {
                    return Ok(Some(LoginPoll::running(vendor, None)));
                }
                rclaw_android::WebLoginTake::Empty => {}
            }
            if !claimed {
                // 明确失败先发布可重读终态（R26-08/R27-08）：登记与缓存都在
                // 撤销活动登记之前写好，并发/迟到 poll 读到同一份具体错误。
                let failed = Err("登录窗口进程已退出（没有返回结果），请重新登录".to_string());
                if let Ok(mut slot) = info.finished_result.lock() {
                    *slot = Some(failed.clone());
                }
                self.remember_finished(id, &failed);
                info.finished.notify_waiters();
                // 先交接 owner，再撤销活动登记与接收资格（R25-08）。
                defer_release_in(&self.closing, id, &info.slot_owner);
                if let Ok(mut guard) = self.android.lock() {
                    guard.remove(id);
                }
                rclaw_android::finish_web_login_session(id);
                return failed.map(Some);
            }
        }
        drop(gate);
        // 已领取的终态交给**宿主收口任务**（R24-05）：调用方停止等待（future 被
        // 丢弃）时任务仍会完成校验/保存/退净登记，槽位不会永远占住。
        if !info
            .finisher
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let android = self.android.clone();
            let closing = self.closing.clone();
            let finished = self.finished_sessions.clone();
            let web_clone = web.clone();
            let id_owned = id.to_string();
            let info_owned = info.clone();
            tauri::async_runtime::spawn(async move {
                let _ = finish_android_login(
                    android, closing, finished, web_clone, id_owned, info_owned,
                )
                .await;
            });
        }
        await_android_finished(&info).await.map(Some)
    }
}

/// 等待宿主收口任务发布终态（结果先写、再广播；重复调用读同一份）。
#[cfg(target_os = "android")]
async fn await_android_finished(info: &AndroidLogin) -> Result<LoginPoll, String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        // 先登记等待再检查结果（R25-11）：结果写入与通知之间的窗口不会丢唤醒；
        // notify_waiters 唤醒所有等待者。
        let notified = info.finished.notified();
        if let Some(result) = info
            .finished_result
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
        {
            return result;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("登录结果处理超时，请重试".to_string());
        }
        let _ = tokio::time::timeout(remaining, notified).await;
    }
}

/// 已领取终态的宿主收口（R24-05）：保存至多一次，终态结果只发布一次；无论
/// poll 是否还在等待，失败/成功都会登记到 `closing`（启动回收据此放槽）。
#[cfg(target_os = "android")]
async fn finish_android_login(
    android: std::sync::Arc<Mutex<HashMap<String, AndroidLogin>>>,
    closing: std::sync::Arc<Mutex<Vec<ClosingLogin>>>,
    finished: FinishedSessions,
    web: std::sync::Arc<rclaw_runtime::web_models::WebModels>,
    id: String,
    info: AndroidLogin,
) -> Result<LoginPoll, String> {
    // 从取得提交门禁到「复核活动登记 → 交接 owner → 发布终态 → 撤销登记」
    // 全程持有同一把闸门（R27-06）：取消在闸门内先赢，迟到 finisher 就不会再
    // 把已消费的关闭条目重新插回（读取与交接之间不再留缝）。
    let gate = info.submit.clone().lock_owned().await;
    // 已有终态（另一条路径已收口）：直接返回它，不重复保存。
    let existing = info
        .finished_result
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    let result = match existing {
        Some(result) => result,
        None => finish_android_login_locked(&web, &info).await,
    };
    // 已取消并移出登记的会话不再移交 owner（R26-05/R27-06）：复核与交接在
    // 同一闸门内完成，取消无法从中间穿过。
    let still_active = android
        .lock()
        .map(|guard| guard.contains_key(&id))
        .unwrap_or(false);
    if still_active {
        defer_release_in(&closing, &id, &info.slot_owner);
    }
    if let Ok(mut slot) = info.finished_result.lock() {
        *slot = Some(result.clone());
    }
    if let Ok(mut guard) = finished.lock() {
        guard.retain(|(session, _)| session != &id);
        guard.push((id.clone(), result.clone()));
        while guard.len() > 16 {
            let _ = guard.remove(0);
        }
    }
    info.finished.notify_waiters();
    if let Ok(mut guard) = android.lock() {
        guard.remove(&id);
    }
    rclaw_android::finish_web_login_session(&id);
    drop(gate);
    result
}

/// 在提交门禁内完成校验/保存（调用方必须已持 `info.submit`）。只返回终态，
/// 登记撤销由调用方在**发布结果之后**统一完成（R25-11）。
#[cfg(target_os = "android")]
async fn finish_android_login_locked(
    web: &std::sync::Arc<rclaw_runtime::web_models::WebModels>,
    info: &AndroidLogin,
) -> Result<LoginPoll, String> {
    let vendor = info.vendor;
    let outcome = info.outcome.clone();
    let cancelled = || LoginPoll {
        state: "error".to_string(),
        vendor: vendor.id().to_string(),
        login_state: "needs_login".to_string(),
        error: Some("登录已取消".to_string()),
    };
    let raw = match info
        .pending_result
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
    {
        Some(raw) => raw,
        None => return Err("登录窗口已关闭".to_string()),
    };
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => return Err("登录结果损坏".to_string()),
    };
    let state = value
        .get("state")
        .and_then(|state| state.as_str())
        .unwrap_or("error");
    if state != "ready" {
        return Ok(LoginPoll {
            state: "error".to_string(),
            vendor: vendor.id().to_string(),
            login_state: "needs_login".to_string(),
            error: Some(
                value
                    .get("error")
                    .and_then(|error| error.as_str())
                    .unwrap_or("登录已取消")
                    .to_string(),
            ),
        });
    }
    // C1：凭据已在 `:weblogin` 隔离进程内构造并校验，这里只反序列化，不再
    // 接收原始 script/cookie（缺失即视为旧协议，按失败处理）。
    let Some(credential) = value
        .get("credential")
        .cloned()
        .and_then(|raw| serde_json::from_value::<rclaw_llm::web::WebCredential>(raw).ok())
    else {
        return Ok(LoginPoll {
            state: "error".to_string(),
            vendor: vendor.id().to_string(),
            login_state: "needs_login".to_string(),
            error: Some("登录材料未在隔离进程内校验，请更新客户端后重试".to_string()),
        });
    };
    // R15-02/A09：凭据必须属于登记的厂商——跨厂商载荷一律按协议不符拒绝。
    if credential.vendor != vendor.id() {
        return Ok(LoginPoll {
            state: "error".to_string(),
            vendor: vendor.id().to_string(),
            login_state: "needs_login".to_string(),
            error: Some("登录结果与请求厂商不一致".to_string()),
        });
    }
    // 提交门禁已在入口取得（与取消共用）：取消先赢则不再发布。
    if outcome.load(std::sync::atomic::Ordering::SeqCst) != 0 {
        return Ok(cancelled());
    }
    let saved = web
        .save_login_credential_if(&credential, info.expected_generation)
        .await;
    if let Err(error) = saved {
        outcome.store(3, std::sync::atomic::Ordering::SeqCst);
        return Err(format!("保存登录凭据失败: {error}"));
    }
    outcome.store(1, std::sync::atomic::Ordering::SeqCst);
    let web_clone = web.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(error) = web_clone.refresh_catalog(vendor).await {
            tracing::warn!(vendor = vendor.id(), %error, "登录后刷新模型目录失败");
        }
    });
    Ok(LoginPoll::ready(vendor))
}

/// Z.ai 人机验证窗口登记（§23.1 / §24.1：一个 prompt 只恢复一次）。
#[derive(Default)]
pub struct WebCaptchaWindows {
    inner: Mutex<HashMap<String, CaptchaWindow>>,
    /// 桌面窗口关闭登记（R20-05）：session → 状态（0=关闭中，1=成功，2=失败）。
    /// 同一锁内从活动态转关闭态；失败保留窗口可重试。
    #[cfg(not(target_os = "android"))]
    closing_desktop: std::sync::Arc<
        Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicU8>>>,
    >,
    /// Android `:weblogin` 进程里的验证会话（session → 登记；closed 后保留到退净）。
    #[cfg(target_os = "android")]
    android: Mutex<HashMap<String, AndroidCaptchaEntry>>,
}

/// 单会话退净任务（R46-03/R47-01..04）：撤销、finish、退出判定与见证消费在
/// 同一任务里串行推进。`state`：0=可启动、1=在途、2=本轮清证成功、3=本轮
/// 未成功（下一轮可重新派发）。完成时 `notify_waiters`。
#[cfg(target_os = "android")]
#[derive(Default)]
struct NativeQuiesceTask {
    state: std::sync::atomic::AtomicU8,
    notify: tokio::sync::Notify,
}

/// 验证码终态已被另一请求收口（R28-04）：闸门输家的重复 poll 返回它，命令层
/// 据此**直接返回**，不再提交取消——终态（成功或取消）只由赢得收口权的一方
/// 提交，避免「取消抢先于有效结果」吃掉原发送。
pub const CAPTCHA_TERMINAL_TAKEN: &str = "验证窗口已由另一请求收口";

/// Android 验证窗口登记（R19-06）：结果读取/取消/超时/后台清理共用这一条。
#[cfg(target_os = "android")]
#[derive(Clone)]
pub struct AndroidCaptchaEntry {
    pub prompt_id: String,
    /// 已进入关闭状态（收到终态/被取消/prompt 终结），仍在等进程真实退出。
    pub closed: bool,
    /// 并发 poll 串行（R27-12）：首个终态的领取与 closed 置位在同一闸门内，
    /// 第二个 poll 只能看到「已关闭」，不重复领取、不落进取消路径。
    pub gate: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// 退净任务（R47-01..04）：随登记分配、固定句柄——迟到调用方与清证者
    /// 读同一任务的完成状态；登记移除后不会为旧 session 新建任务。
    quiesce: std::sync::Arc<NativeQuiesceTask>,
}

#[derive(Clone)]
pub struct CaptchaWindow {
    pub prompt_id: String,
    pub browser: Arc<CdpBrowser>,
    pub profile_dir: PathBuf,
}

impl WebCaptchaWindows {
    #[cfg_attr(target_os = "android", allow(clippy::needless_return))]
    /// Android 是否有进行中的验证码会话（与登录窗口互斥）。
    pub fn android_active(&self) -> bool {
        #[cfg(target_os = "android")]
        {
            return self
                .android
                .lock()
                .map(|guard| !guard.is_empty())
                .unwrap_or(false);
        }
        #[cfg(not(target_os = "android"))]
        false
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, CaptchaWindow>> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    #[cfg_attr(target_os = "android", allow(clippy::needless_return))]
    /// 打开可见验证窗口（阿里云 Captcha SDK，SceneId didk33e0）。
    pub fn start(&self, home: &std::path::Path, prompt_id: &str) -> Result<String, String> {
        #[cfg(target_os = "android")]
        {
            let _ = home;
            if let Ok(guard) = self.android.lock() {
                if !guard.is_empty() {
                    return Err("已有进行中的登录/验证窗口，请先完成或取消".to_string());
                }
            }
            // 登录与验证码共用一个宿主启动槽：另一类窗口进行中时拒绝。
            let session = rclaw_android::start_web_captcha(prompt_id, &captcha_page())
                .map_err(|error| error.to_string())?;
            if let Ok(mut guard) = self.android.lock() {
                guard.insert(
                    session.clone(),
                    AndroidCaptchaEntry {
                        prompt_id: prompt_id.to_string(),
                        closed: false,
                        gate: Arc::new(tokio::sync::Mutex::new(())),
                        quiesce: Arc::new(NativeQuiesceTask::default()),
                    },
                );
            }
            return Ok(session);
        }
        #[cfg(not(target_os = "android"))]
        {
            self.start_desktop(home, prompt_id)
        }
    }

    /// 该会话是否已进入关闭态（桌面：关闭登记存在即拒绝新的导航/求值，R21-04）。
    #[cfg(not(target_os = "android"))]
    fn desktop_closing(&self, session: &str) -> bool {
        self.closing_desktop
            .lock()
            .map(|guard| guard.contains_key(session))
            .unwrap_or(false)
    }

    /// 桌面（Windows）验证码窗口。
    #[cfg(not(target_os = "android"))]
    fn start_desktop(&self, home: &std::path::Path, prompt_id: &str) -> Result<String, String> {
        if !cfg!(target_os = "windows") {
            return Err("当前平台尚未接入验证码窗口".to_string());
        }
        let session = format!("captcha-{}-{}", std::process::id(), NowStamp::stamp());
        let profile_dir = home
            .join("web-login")
            .join(format!("captcha-{}", NowStamp::stamp()));
        let transport = Arc::new(HeadlessChromiumTransport::with_profile(
            profile_dir.clone(),
            profile_dir.clone(),
        ));
        transport.set_visible(true);
        let browser = Arc::new(CdpBrowser::new(transport));
        {
            let mut guard = self.lock();
            guard.insert(
                session.clone(),
                CaptchaWindow {
                    prompt_id: prompt_id.to_string(),
                    browser: browser.clone(),
                    profile_dir,
                },
            );
        }
        let html = captcha_page();
        let data_url = format!("data:text/html;base64,{}", base64_encode(html.as_bytes()));
        let session_for_nav = session.clone();
        let closing = self.closing_desktop.clone();
        tauri::async_runtime::spawn(async move {
            // 关闭可能在本任务取得浏览器操作锁之前发生（R21-04）：开始关闭后
            // 不得再拉起浏览器。
            let is_closing = || {
                closing
                    .lock()
                    .map(|guard| guard.contains_key(&session_for_nav))
                    .unwrap_or(false)
            };
            if is_closing() {
                return;
            }
            let result = browser.navigate_simple(&data_url).await;
            // 导航期间开始关闭：允许连接重连的行为也会把进程拉回来，补一次关闭。
            if is_closing() {
                let _ = browser.close().await;
                return;
            }
            if let Err(error) = result {
                tracing::warn!(%error, "验证窗口加载失败");
            }
        });
        Ok(session)
    }

    /// 读取页面回填的 `captcha_verify_param`（未完成返回 None）。
    /// 该窗口登记的 prompt_id（命令层不再信任调用方传入的 id）。
    pub fn prompt_id(&self, session: &str) -> Option<String> {
        #[cfg(target_os = "android")]
        if let Ok(guard) = self.android.lock() {
            if let Some(entry) = guard.get(session) {
                return Some(entry.prompt_id.clone());
            }
        }
        self.lock()
            .get(session)
            .map(|window| window.prompt_id.clone())
    }

    #[cfg_attr(target_os = "android", allow(clippy::needless_return))]
    /// `web` 仅 Android 分支使用：终态的运行时提交（Completed/Cancelled）与
    /// 领取/置位同在同一把会话闸门内完成（R29-06），闸门外只剩可重试退净。
    pub async fn poll(
        &self,
        web: &std::sync::Arc<rclaw_runtime::web_models::WebModels>,
        session: &str,
    ) -> Result<Option<String>, String> {
        #[cfg(target_os = "android")]
        {
            let registered = self
                .android
                .lock()
                .ok()
                .and_then(|guard| guard.get(session).cloned());
            let Some(_registered) = registered else {
                return Err("验证窗口已关闭".to_string());
            };
            // 并发 poll 串行（R27-12）：在闸门内复核登记、领取终态并置位；
            // 第二个 poll 看到的是已关闭，不会重复领取或报「已失效」。
            let gate = _registered.gate.clone();
            let _gate = gate.lock().await;
            let Some(registered) = self
                .android
                .lock()
                .ok()
                .and_then(|guard| guard.get(session).cloned())
            else {
                // 登记已被收口方移除（退净完成）：终态提交权在它那边（R28-04）。
                return Err(CAPTCHA_TERMINAL_TAKEN.to_string());
            };
            if registered.closed {
                // 已进入关闭态：终态提交权在置位方（poll 赢家或显式取消）（R28-04）。
                return Err(CAPTCHA_TERMINAL_TAKEN.to_string());
            }
            let raw = 'claimed: {
                match rclaw_android::take_web_login_result_staged_only(session) {
                    rclaw_android::WebLoginTake::Result(raw) => break 'claimed raw,
                    // 暂时读失败（R27-05）：保留登记与结果文件，等下一轮重试。
                    rclaw_android::WebLoginTake::Unavailable => return Ok(None),
                    rclaw_android::WebLoginTake::Empty => {
                        if !rclaw_android::web_login_process_exited(session) {
                            return Ok(None);
                        }
                        // 确认退出后在闸门内**再领取一次**（R28-05）：密文可能
                        // 在首次空读与退出判定之间完成发布。
                        match rclaw_android::take_web_login_result_staged_only(session) {
                            rclaw_android::WebLoginTake::Result(raw) => break 'claimed raw,
                            rclaw_android::WebLoginTake::Unavailable => return Ok(None),
                            rclaw_android::WebLoginTake::Empty => {
                                // 无结果终态的提交权也在本调用（R29-06）：闸门内
                                // 提交取消，闸门外的并发者只会看到已终结。
                                let _ = web.resolve_captcha(
                                    &registered.prompt_id,
                                    CaptchaResolution::Cancelled,
                                );
                                return Err("验证窗口进程已退出（没有返回结果）".to_string());
                            }
                        }
                    }
                }
            };
            let outcome = self.finish_captcha_claim(web, &registered, raw);
            if outcome.is_err() {
                // 解析失败/协议不符/提交失败也是本调用拥有的终态（R29-06）：
                // 闸门内提交取消；命令层不得再抢。
                let _ = web.resolve_captcha(&registered.prompt_id, CaptchaResolution::Cancelled);
            }
            // R44-05：已领取终态（成功或失败）在闸门内**统一收尾**——原 prompt
            // 迁移已完成（成功在 finish_captcha_claim 内，失败在上面按取消），
            // 现在才写 ack/确认暂存/标记关闭/撤销原生资格；Activity 读到 ack
            // 立即退出，不必等落盘重试。原判定结果原样返回。
            rclaw_android::finish_web_login_claim_cleanup(session);
            rclaw_android::confirm_web_login_staged_consumed(session);
            if let Ok(mut guard) = self.android.lock() {
                if let Some(entry) = guard.get_mut(session) {
                    entry.closed = true;
                }
            }
            rclaw_android::finish_web_login_session(session);
            match outcome {
                Ok(token) => Ok(Some(token)),
                Err(error) => Err(error),
            }
        }
        #[cfg(not(target_os = "android"))]
        {
            // 关闭态拒绝求值（R21-04）：evaluate 会为失效会话重连并重启进程。
            if self.desktop_closing(session) {
                return Err("验证窗口已关闭".to_string());
            }
            let (prompt_id, browser) = {
                let guard = self.lock();
                let window = guard
                    .get(session)
                    .ok_or_else(|| "验证窗口已关闭".to_string())?;
                (window.prompt_id.clone(), window.browser.clone())
            };
            if self.desktop_closing(session) {
                return Err("验证窗口已关闭".to_string());
            }
            let token = browser
                .evaluate_json("(window.__rclawCaptcha || '')")
                .await
                .unwrap_or_default();
            let token = token.trim().to_string();
            if token.is_empty() {
                return Ok(None);
            }
            // 桌面终态提交（R30-01/R31-06）：resolve_captcha 原子消费——拒绝
            // （迟到：已超时/取消/替换/并发赢家先到）时本调用不得报成功。
            let accepted =
                web.resolve_captcha(&prompt_id, CaptchaResolution::Completed(token.clone()));
            if !accepted {
                return Err("验证结果已失效，请重新发送".to_string());
            }
            Ok(Some(token))
        }
    }

    /// 验证码终态的解析/双键校验与原 prompt 提交（R28-05/R42-08）；调用方
    /// 必须持有该会话的并发闸门，并在返回（成功或失败）后统一收尾（R44-05）。
    #[cfg(target_os = "android")]
    fn finish_captcha_claim(
        &self,
        web: &std::sync::Arc<rclaw_runtime::web_models::WebModels>,
        registered: &AndroidCaptchaEntry,
        raw: String,
    ) -> Result<String, String> {
        // R41-08：**先解析**（校验/双键）——失败时暂存与登记保持原样（本调
        // 用在闸门内上抛，不会丢结果）；解析成功才确认消费暂存、标记关闭、
        // 撤销原生资格。先关会话再解析会让清理等待吃掉验证码有效期。
        let value: serde_json::Value =
            serde_json::from_str(&raw).map_err(|_| "验证结果损坏".to_string())?;
        let state = value
            .get("state")
            .and_then(|state| state.as_str())
            .unwrap_or("error");
        if state != "ready" {
            return Err(value
                .get("error")
                .and_then(|error| error.as_str())
                .unwrap_or("验证已取消")
                .to_string());
        }
        // 双键校验：结果必须属于本窗口登记的 prompt（session + prompt 组合身份）。
        if value.get("vendor").and_then(|vendor| vendor.as_str())
            != Some(registered.prompt_id.as_str())
        {
            return Err("验证结果与登记的请求不匹配".to_string());
        }
        let token = value
            .get("captcha")
            .and_then(|captcha| captcha.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if token.is_empty() {
            return Err("验证结果为空".to_string());
        }
        // R42-08：原 prompt 的原子终态迁移**先于清理**（仍在会话闸门内）——
        // 清理等待不再吃掉验证码有效期；提交失败（已被并发终结/已过期）原样
        // 返回错误。
        if !web.resolve_captcha(
            &registered.prompt_id,
            CaptchaResolution::Completed(token.clone()),
        ) {
            return Err("验证结果已失效，请重新发送".to_string());
        }
        Ok(token)
    }

    /// 从原始终态解析验证码 token（双键校验；R28-05）：失败返回 None。
    #[cfg(target_os = "android")]
    fn parse_captcha_token(&self, raw: &str, prompt_id: &str) -> Option<String> {
        let value: serde_json::Value = serde_json::from_str(raw).ok()?;
        if value.get("state").and_then(|state| state.as_str()) != Some("ready") {
            return None;
        }
        if value.get("vendor").and_then(|vendor| vendor.as_str()) != Some(prompt_id) {
            return None;
        }
        let token = value
            .get("captcha")
            .and_then(|captcha| captcha.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if token.is_empty() {
            return None;
        }
        Some(token)
    }

    /// 回收已进入关闭态但上次退净失败的窗口（R21-03/R29-06）：启动入口在竞争
    /// 槽之前调用。终态提交（Completed/Cancelled）在**同一把会话闸门内**完成，
    /// 返回**已确认退净**的 prompt_id（调用方据此释放 `captcha:<prompt>`）。
    pub async fn reclaim_closed(
        &self,
        web: &std::sync::Arc<rclaw_runtime::web_models::WebModels>,
    ) -> Vec<String> {
        self.reclaim_closed_with_deadline(
            web,
            std::time::Instant::now() + std::time::Duration::from_secs(4),
        )
        .await
    }

    /// 同上，但候选筛选、闸门等待与退净轮询共用**绝对截止**（R36-09）：
    /// 过期不开始新一条的回收（未消费的登记留待重试）。
    #[cfg_attr(not(target_os = "android"), allow(unused_variables))]
    pub async fn reclaim_closed_with_deadline(
        &self,
        web: &std::sync::Arc<rclaw_runtime::web_models::WebModels>,
        deadline: std::time::Instant,
    ) -> Vec<String> {
        // web 仅 Android 分支使用（终态提交在闸门内，R29-06）。
        let _ = web;
        #[allow(unused_mut)]
        let mut reclaimed: Vec<String> = Vec::new();
        #[cfg(target_os = "android")]
        {
            // 已标 closed，或进程已退出（无人轮询的死会话，R22-04）：两者都走
            // 同一退净流程。
            let closed: Vec<(String, String)> = self
                .android
                .lock()
                .map(|guard| {
                    guard
                        .iter()
                        .filter(|(session, entry)| {
                            entry.closed
                                || rclaw_android::web_login_process_exited_with_deadline(
                                    session, deadline,
                                )
                        })
                        .map(|(session, entry)| (session.clone(), entry.prompt_id.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let expired = || {
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
            };
            for (session, prompt_id) in closed {
                // 截止检查（R36-09）：过期不再回收新一条。
                if expired() {
                    break;
                }
                // 闸门内复核并领取（R29-06）：并发 poll/取消的终态提交权串行。
                // 闸门等待有界（R37-10）：按入口剩余预算；超时不再回收本条。
                let gate = {
                    let snapshot = self.android.lock().ok();
                    match snapshot.and_then(|guard| guard.get(&session).cloned()) {
                        Some(entry) => entry.gate.clone(),
                        None => continue,
                    }
                };
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let Ok(_gate) = tokio::time::timeout(remaining, gate.lock()).await else {
                    break; // 闸门等待越过截止：整轮回收结束（未消费留待重试）
                };
                // 取得闸门后复查截止（R37-10）：过期不再开始本条的领取/撤销。
                if expired() {
                    break;
                }
                let Some(entry) = self
                    .android
                    .lock()
                    .ok()
                    .and_then(|guard| guard.get(&session).cloned())
                else {
                    continue;
                };
                // 已进入关闭态（poll 赢家或显式取消已归属终态）：只补退净，
                // 不再提交（R29-06）。
                if entry.closed {
                    if self.cancel_quiesce_with_deadline(&session, deadline).await {
                        reclaimed.push(prompt_id);
                    }
                    continue;
                }
                let outcome = self
                    .take_web_login_result_staged_only_bounded(&session, deadline)
                    .await;
                // 领取晚返回已越过截止（R38-10）：不再提交任何终态（可重试；
                // Android 侧领取变体已保证破坏性提交未越过截止）。
                if expired() {
                    continue;
                }
                match outcome {
                    rclaw_android::WebLoginTake::Result(raw) => {
                        let token = self.parse_captcha_token(&raw, &entry.prompt_id);
                        // R40-05：终态迁移**先于**关闭标记与撤销——预算耗尽时
                        // 保留开放登记与可重读结果（暂存/claimed 未动，下一轮
                        // 按原 prompt 交付一次）；先关会话再提交会让原 prompt
                        // 永远 parked。
                        if expired() {
                            continue;
                        }
                        // 终态提交在闸门内（R29-06）：有效结果按 Completed 交付
                        // 原发送；解析失败/协议不符按取消（提交失败——已被并发
                        // 终结——resolve 自身返回 false，无副作用）。
                        match token {
                            Some(token) => {
                                let _ = web.resolve_captcha(
                                    &entry.prompt_id,
                                    CaptchaResolution::Completed(token),
                                );
                            }
                            None => {
                                let _ = web.resolve_captcha(
                                    &entry.prompt_id,
                                    CaptchaResolution::Cancelled,
                                );
                            }
                        }
                        // R44-06：先同步记录关闭/待退净（内存）——收尾超时或
                        // 任务被预占后下一轮只补退净；再把慢文件收尾交给持自
                        // 有 session 的阻塞任务（与入口截止共用）。
                        if let Ok(mut guard) = self.android.lock() {
                            if let Some(item) = guard.get_mut(&session) {
                                item.closed = true;
                            }
                        }
                        // R43-06：原 prompt 已提交——现在才补领取收尾（文件
                        // 删除/ack）；有效期不再被清理等待消耗。
                        self.finish_claim_cleanup_bounded(&session, deadline).await;
                        // R45-01：收尾等待可能耗尽预算——到期保留 closed 与
                        // 登记并立即返回（不在命令 future 内启动新的同步段）。
                        if expired() {
                            continue;
                        }
                        // 唯一终态迁移完成：确认消费暂存（R40-04/**R42-05**：
                        // 收**入口绝对截止**——不再重开两秒预算；超时保留暂存
                        // 由退净/收口路径续清）→ 退净（退净可重试：失败保留登
                        // 记，下一次回收继续）。
                        rclaw_android::confirm_web_login_staged_consumed_with_deadline(
                            &session, deadline,
                        );
                        // R47-01..04：撤销、finish、退出判定与见证消费在同一
                        // 在途任务里串行推进（登记固定句柄）；清证成功才撤
                        // 登记按 prompt 放槽。
                        if self
                            .ensure_quiesce(&session, &entry.quiesce, deadline)
                            .await
                            && self.commit_quiesced_removal(&session, deadline)
                        {
                            reclaimed.push(prompt_id);
                        }
                    }
                    // 暂时读失败（R27-05）：保留登记与密文，下次再试。
                    rclaw_android::WebLoginTake::Unavailable => continue,
                    rclaw_android::WebLoginTake::Empty => {
                        // 已确认退出且二次读取为空：本调用取得无结果提交权
                        // （R29-06），闸门内提交取消后收口。
                        let _ = web.resolve_captcha(&entry.prompt_id, CaptchaResolution::Cancelled);
                        if self.cancel_quiesce_with_deadline(&session, deadline).await {
                            reclaimed.push(prompt_id);
                        }
                    }
                }
            }
        }
        reclaimed
    }

    /// 只保留与当前 prompt 绑定的窗口；其余（已被运行时终结）退净后才归还占位。
    /// 返回**已确认退净**的 prompt_id（调用方据此放槽）；退净失败的条目保持登记，
    /// 下一次轮询会重试（R19-06：所有分支等待同一份退净结果，不放"假成功"）。
    pub async fn retain_prompt(&self, prompt: Option<&str>) -> Vec<String> {
        let mut closed_prompts = Vec::new();
        #[cfg(target_os = "android")]
        {
            let stale: Vec<(String, String)> = self
                .android
                .lock()
                .map(|guard| {
                    guard
                        .iter()
                        .filter(|(_, entry)| Some(entry.prompt_id.as_str()) != prompt)
                        .map(|(session, entry)| (session.clone(), entry.prompt_id.clone()))
                        .collect()
                })
                .unwrap_or_default();
            for (session, bound) in stale {
                // R45-03：先取该会话已登记的并发闸门（与 poll/取消同一把）——
                // 已在闸门内领取终态的 poll 先完成 ack 收尾，后台退净再撤销
                // 原生资格；取得闸门后回表复核候选未变。
                let gate = {
                    let snapshot = self.android.lock().ok();
                    match snapshot.and_then(|guard| guard.get(&session).cloned()) {
                        Some(entry) => entry.gate.clone(),
                        None => continue,
                    }
                };
                // R46-02：只尝试取闸门——正在领取终态的 poll 持有它时跳过
                // 本轮后台回收（下一轮 pending 轮询再来），绝不在持闸门时
                // 做同步退净。
                let Ok(_gate) = gate.try_lock() else {
                    continue;
                };
                let still = self
                    .android
                    .lock()
                    .ok()
                    .and_then(|guard| guard.get(&session).map(|entry| entry.prompt_id.clone()));
                if still.as_deref() != Some(bound.as_str()) {
                    continue;
                }
                if let Ok(mut guard) = self.android.lock() {
                    if let Some(entry) = guard.get_mut(&session) {
                        entry.closed = true;
                    }
                }
                // 复核与置位完成：释放闸门后再做有界退净（R46-02）。
                drop(_gate);
                if self.cancel_quiesce(&session).await {
                    closed_prompts.push(bound);
                }
            }
        }
        // 后台清理同样走关闭登记（R20-05）：不能先把窗口从活动表抹掉再 await
        // 关窗——那会给显式 poll/cancel 一个「缺项 = 已退净」的假成功。
        let stale: Vec<String> = {
            let guard = self.lock();
            guard
                .iter()
                .filter(|(_, window)| Some(window.prompt_id.as_str()) != prompt)
                .map(|(session, _)| session.clone())
                .collect()
        };
        for session in stale {
            let prompt_id = self
                .lock()
                .get(&session)
                .map(|window| window.prompt_id.clone());
            if self.cancel_quiesce(&session).await {
                if let Some(prompt_id) = prompt_id {
                    closed_prompts.push(prompt_id);
                }
            }
        }
        closed_prompts
    }

    /// 验证码专用有界领取（R43-06）：只发布暂存 + 已领取（不删文件、不写
    /// ack）——调用方先提交原 prompt，再经 `finish_web_login_claim_cleanup`
    /// 补收尾；超时丢弃时下一轮按暂存副本回放。
    #[cfg(target_os = "android")]
    async fn take_web_login_result_staged_only_bounded(
        &self,
        session: &str,
        deadline: std::time::Instant,
    ) -> rclaw_android::WebLoginTake {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return rclaw_android::WebLoginTake::Unavailable;
        }
        let session = session.to_string();
        let job = tauri::async_runtime::spawn_blocking(move || {
            rclaw_android::take_web_login_result_staged_only_with_deadline(&session, deadline)
        });
        match tokio::time::timeout(remaining, job).await {
            Ok(Ok(outcome)) => outcome,
            _ => rclaw_android::WebLoginTake::Unavailable,
        }
    }

    /// 验证码领取收尾的有界执行（R44-06）：文件删除/ack 放进持自有 session
    /// 的阻塞任务，按**入口剩余截止**限时——慢文件调用不再占用启动命令的
    /// future 与会话闸门；超时保留退净登记（下一轮续清）。
    #[cfg(target_os = "android")]
    async fn finish_claim_cleanup_bounded(&self, session: &str, deadline: std::time::Instant) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        let session = session.to_string();
        let job = tauri::async_runtime::spawn_blocking(move || {
            rclaw_android::finish_web_login_claim_cleanup_with_deadline(&session, deadline)
        });
        let _ = tokio::time::timeout(remaining, job).await;
    }

    /// 显式取消（R29-06）：在同一把会话闸门内提交取消终态（若终态仍归属本
    /// 调用），随后释放闸门交给可重试退净。返回是否取得了提交权（false =
    /// 终态已归属赢家或登记已消失，调用方不得再提交）。
    #[cfg(target_os = "android")]
    pub async fn cancel_terminal(
        &self,
        web: &std::sync::Arc<rclaw_runtime::web_models::WebModels>,
        session: &str,
    ) -> bool {
        let Some(entry) = self
            .android
            .lock()
            .ok()
            .and_then(|guard| guard.get(session).cloned())
        else {
            return false;
        };
        let gate = entry.gate.clone();
        let _gate = gate.lock().await;
        let Some(entry) = self
            .android
            .lock()
            .ok()
            .and_then(|guard| guard.get(session).cloned())
        else {
            return false;
        };
        if entry.closed {
            return false;
        }
        if let Ok(mut guard) = self.android.lock() {
            if let Some(item) = guard.get_mut(session) {
                item.closed = true;
            }
        }
        rclaw_android::revoke_web_login_session(session);
        rclaw_android::finish_web_login_session(session);
        let _ = web.resolve_captcha(&entry.prompt_id, CaptchaResolution::Cancelled);
        true
    }

    /// 有界退净全链（R46-01/R46-03/R47-01..04）：同一会话的撤销、finish、
    /// 退出判定与见证消费在**同一个**在途任务里串行推进。任务句柄随登记
    /// 分配（固定 Arc），登记移除后迟到调用方读到的仍是同一任务——不会
    /// 为旧 session 重建撤销、也不会在清证成功后重写 `.abort`。
    ///
    /// `2` = 本轮清证成功（可重放，复用它直接放槽）；`3` = 本轮未成功
    /// （下一轮可重新派发撤销——取消广播可重发）；`0/3` 都可 CAS 到 `1`。
    #[cfg(target_os = "android")]
    async fn ensure_quiesce(
        &self,
        session: &str,
        task: &std::sync::Arc<NativeQuiesceTask>,
        deadline: std::time::Instant,
    ) -> bool {
        // R49-01：CAS 赢家只等**自己派发**的 worker 并返回它的 done——返回
        // 后不再回读共享状态，并发接续者写入的 1/2 不会掩盖本轮的快速失败；
        // 未派发者仍凭共享状态与通知复用 2 或接续 3→1。每次调用至多派发
        // 一次（R48-01），worker 快速失败即返回 false 保留登记。
        loop {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return false;
            }
            let notified = task.notify.notified();
            match task.state.load(std::sync::atomic::Ordering::SeqCst) {
                // 2 = 本轮清证成功（见证已消费）：直接复用。
                2 => return true,
                // 1 = 在途：只等同一任务完成，绝不并发第二个。
                1 => {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return false;
                    }
                    let _ = tokio::time::timeout(remaining, notified).await;
                }
                // R47-01：0 与 3 都可原子迁移到 1（3 是上一轮未成功）。
                observed => {
                    if task
                        .state
                        .compare_exchange(
                            observed,
                            1,
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                        )
                        .is_err()
                    {
                        continue;
                    }
                    let owned = task.clone();
                    let name = session.to_string();
                    let handle = tauri::async_runtime::spawn_blocking(move || {
                        let mut done = false;
                        // 工作线程真正开始前重查派发截止（R46-03）：已过期
                        // 不进入原生调用（不写 .abort、不发广播），下轮重试。
                        if !deadline
                            .saturating_duration_since(std::time::Instant::now())
                            .is_zero()
                        {
                            rclaw_android::revoke_web_login_session_with_deadline(&name, deadline);
                            rclaw_android::finish_web_login_session_with_deadline(&name, deadline);
                            // 同一任务内串行推进撤销与清证（R47-03）：清证成功
                            // 才记 2，否则记 3（下一轮可重发取消广播）。
                            for _ in 0..30 {
                                if deadline
                                    .saturating_duration_since(std::time::Instant::now())
                                    .is_zero()
                                {
                                    break;
                                }
                                if rclaw_android::web_login_process_exited_with_deadline(
                                    &name, deadline,
                                ) {
                                    done =
                                        rclaw_android::consume_web_login_exit_witness_with_deadline(
                                            &name, deadline,
                                        );
                                    break;
                                }
                                let left =
                                    deadline.saturating_duration_since(std::time::Instant::now());
                                if left.is_zero() {
                                    break;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(100).min(left));
                            }
                        }
                        owned.state.store(
                            if done { 2 } else { 3 },
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        owned.notify.notify_waiters();
                        done
                    });
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return false;
                    }
                    // 只等自己的 worker：本轮结果原样返回，不被并发接续者
                    // 的状态覆盖（R49-01）；等待仍受同一绝对截止约束。
                    return match tokio::time::timeout(remaining, handle).await {
                        Ok(Ok(done)) => {
                            // R50-01：Tokio 的 Timeout 先轮询内部 future——句
                            // 柄就绪时可能已越过绝对截止；返回前用同一
                            // Instant 复查，越期按未退净返回 false（共享状态
                            // 已由 worker 发布，下一轮凭 state=2 放槽）。
                            if deadline
                                .saturating_duration_since(std::time::Instant::now())
                                .is_zero()
                            {
                                false
                            } else {
                                done
                            }
                        }
                        _ => false,
                    };
                }
            }
        }
    }

    /// 撤登记提交点（R51-01）：共享 `state=2` 复用与 `ensure_quiesce` 成功
    /// 都汇合到这里——取得登记锁后、删除前用**当前调用**的同一绝对截止复
    /// 查；越期保留登记与 `2`（下一轮复用），返回 false。删除一旦提交，调用
    /// 方继续按当前协议交付原 prompt 并释放 owner。
    #[cfg(target_os = "android")]
    fn commit_quiesced_removal(&self, session: &str, deadline: std::time::Instant) -> bool {
        let mut guard = match self.android.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
        {
            return false;
        }
        guard.remove(session);
        true
    }

    /// 终态后退净并确认（A11/R19-06）：关浏览器 → 删 profile 目录（桌面）；
    /// Android：撤销会话并等 `:weblogin` 进程**真实退出** + 宿主清理目录。
    /// 关闭状态保留登记直到退净；没有登记条目按已退净处理（重复终态收口）。
    /// 返回 false 表示尚未退净（条目仍在，可重试）。
    pub async fn cancel_quiesce(&self, session: &str) -> bool {
        self.cancel_quiesce_with_deadline(
            session,
            std::time::Instant::now() + std::time::Duration::from_secs(3),
        )
        .await
    }

    /// 同上，但退净轮询受**绝对截止**约束（R36-09）：过期立即返回 false
    /// （登记保留，下一次回收继续）；睡眠按剩余时长截断。
    #[cfg_attr(not(target_os = "android"), allow(unused_variables))]
    pub async fn cancel_quiesce_with_deadline(
        &self,
        session: &str,
        deadline: std::time::Instant,
    ) -> bool {
        #[cfg(target_os = "android")]
        {
            let Some(entry) = self
                .android
                .lock()
                .ok()
                .and_then(|guard| guard.get(session).cloned())
            else {
                return true;
            };
            // 复用同一份关闭状态：结果读取/取消/超时/后台清理都落到这一条。
            if let Ok(mut guard) = self.android.lock() {
                if let Some(item) = guard.get_mut(session) {
                    item.closed = true;
                }
            }
            // R47-01：上一轮任务已在预算内清证成功（state=2）——撤登记提交
            // 点带本轮截止复查（R51-01）。
            if entry
                .quiesce
                .state
                .load(std::sync::atomic::Ordering::SeqCst)
                == 2
            {
                return self.commit_quiesced_removal(session, deadline);
            }
            // 有界退净全链（同一任务、同一截止）；清证成功且仍在预算内才
            // 撤登记放槽（R51-01）。
            if self.ensure_quiesce(session, &entry.quiesce, deadline).await {
                return self.commit_quiesced_removal(session, deadline);
            }
            false
        }
        #[cfg(not(target_os = "android"))]
        {
            // 同一锁内「查登记 + 转关闭态」（R20-05）：拆成两次加锁会让显式
            // poll/cancel 在两步之间把缺项误认成已退净。
            enum Start {
                Waiter(std::sync::Arc<std::sync::atomic::AtomicU8>),
                Owner(std::sync::Arc<std::sync::atomic::AtomicU8>),
            }
            let start = {
                let mut closing = match self.closing_desktop.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                match closing.get(session) {
                    Some(state) => Start::Waiter(state.clone()),
                    None => {
                        let state = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
                        closing.insert(session.to_string(), state.clone());
                        Start::Owner(state)
                    }
                }
            };
            let owner_state = match start {
                Start::Waiter(state) => {
                    for _ in 0..30 {
                        let now = state.load(std::sync::atomic::Ordering::SeqCst);
                        if now != 0 {
                            return now == 1;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                    return false;
                }
                Start::Owner(state) => state,
            };
            // 关闭 future 在 await 中被丢弃时也要结束等待（R21-04）：置失败并
            // 摘除登记，后续调用可重新成为 owner 重试。
            struct CloseOwnerGuard {
                state: std::sync::Arc<std::sync::atomic::AtomicU8>,
                closing: std::sync::Arc<
                    Mutex<
                        std::collections::HashMap<
                            String,
                            std::sync::Arc<std::sync::atomic::AtomicU8>,
                        >,
                    >,
                >,
                session: String,
                finished: bool,
            }
            impl Drop for CloseOwnerGuard {
                fn drop(&mut self) {
                    if self.finished {
                        return;
                    }
                    self.state.store(2, std::sync::atomic::Ordering::SeqCst);
                    if let Ok(mut guard) = self.closing.lock() {
                        if guard
                            .get(&self.session)
                            .map(|current| std::sync::Arc::ptr_eq(current, &self.state))
                            .unwrap_or(false)
                        {
                            guard.remove(&self.session);
                        }
                    }
                }
            }
            let mut close_guard = CloseOwnerGuard {
                state: owner_state.clone(),
                closing: self.closing_desktop.clone(),
                session: session.to_string(),
                finished: false,
            };
            let window = match self.lock().get(session).cloned() {
                Some(window) => window,
                None => {
                    // 已无窗口登记：确实没有可关闭对象（重复终态收口）。
                    owner_state.store(1, std::sync::atomic::Ordering::SeqCst);
                    if let Ok(mut closing) = self.closing_desktop.lock() {
                        closing.remove(session);
                    }
                    return true;
                }
            };
            // 先确认浏览器实例退出，再删目录（R22-02）：进程仍存活时删目录既不是
            // 退净见证，也会破坏重试（profile 被清掉后无法再关）。
            let closed = window.browser.close().await.is_ok();
            let _ = tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let dir_gone = closed
                && (std::fs::remove_dir_all(&window.profile_dir).is_ok()
                    || !window.profile_dir.exists());
            let success = closed && dir_gone;
            if success {
                // 只有观测到浏览器关停 + 目录消失才销毁登记。
                let mut guard = self.lock();
                guard.remove(session);
            }
            // 失败保留窗口与登记：后续重试还能再关一次。
            owner_state.store(
                if success { 1 } else { 2 },
                std::sync::atomic::Ordering::SeqCst,
            );
            if let Ok(mut closing) = self.closing_desktop.lock() {
                closing.remove(session);
            }
            close_guard.finished = true;
            success
        }
    }

    pub fn cancel(&self, session: &str) -> bool {
        #[cfg(target_os = "android")]
        if let Ok(mut guard) = self.android.lock() {
            if let Some(entry) = guard.get_mut(session) {
                // 只进入关闭状态并撤销接收资格；登记保留到真实退净（R19-06）。
                entry.closed = true;
                rclaw_android::revoke_web_login_session(session);
                return true;
            }
        }
        let Some(window) = self.lock().remove(session) else {
            return false;
        };
        tauri::async_runtime::spawn(async move {
            let _ = window.browser.close().await;
            let _ = tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let _ = std::fs::remove_dir_all(window.profile_dir);
        });
        true
    }
}

/// 阿里云验证码页面。
///
/// `SceneId=didk33e0` 来自协议研究；`prefix` 由 Z.ai 前端配置下发，这里用其公开
/// 默认值，若线上校验失败需要在真实账号验收时校准（上线门）。
fn captcha_page() -> String {
    r##"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<title>Z.ai 人机验证</title>
<style>body{font-family:system-ui,sans-serif;padding:24px;background:#0f131b;color:#e5e7eb}
h3{font-size:15px}button{padding:8px 16px;border-radius:8px;border:1px solid #4c6ef5;background:#4c6ef5;color:#fff;cursor:pointer}
#msg{margin-top:12px;font-size:12px;color:#9ca3af}</style></head>
<body><h3>Z.ai 人机验证</h3>
<p id="msg">请完成下方验证；完成后窗口会自动关闭并恢复刚才的发送。</p>
<div id="captcha"></div><button id="btn">开始验证</button>
<script src="https://o.alicdn.com/captcha-frontend/aliyunCaptcha.js"></script>
<script>
window.__rclawCaptcha = "";
try {
  window.AliyunCaptchaConfig = { region: "sgp", prefix: "1ichmm" };
  initAliyunCaptcha({
    SceneId: "didk33e0",
    mode: "popup",
    element: "#captcha",
    button: "#btn",
    captchaVerifyCallback: function (param) {
      window.__rclawCaptcha = param;
      document.getElementById("msg").textContent = "验证完成，正在恢复发送…";
      return { captchaResult: true, bizResult: true };
    },
    onBizResultCallback: function () {}
  });
} catch (error) {
  document.getElementById("msg").textContent = "验证组件初始化失败：" + error;
}
</script></body></html>"##
        .to_string()
}

#[cfg_attr(target_os = "android", allow(dead_code))]
fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LoginPoll {
    pub state: String,
    pub vendor: String,
    pub login_state: String,
    pub error: Option<String>,
}

impl LoginPoll {
    fn running(vendor: WebVendor, error: Option<String>) -> Self {
        LoginPoll {
            state: "running".to_string(),
            vendor: vendor.id().to_string(),
            login_state: "needs_login".to_string(),
            error,
        }
    }

    fn ready(vendor: WebVendor) -> Self {
        LoginPoll {
            state: "ready".to_string(),
            vendor: vendor.id().to_string(),
            login_state: "ready".to_string(),
            error: None,
        }
    }
}

/// 只允许厂商已知的顶层 HTTPS origin（§16.2）。
fn login_origin_for_url(url: &str, vendor: WebVendor) -> Option<&'static str> {
    let url = tauri::Url::parse(url).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    match vendor {
        WebVendor::Zai => rclaw_llm::web::zai_login_origin(&origin),
        WebVendor::Minimax => rclaw_llm::web::minimax_login_origin(&origin),
        _ => {
            let expected = vendor.api_origin();
            (origin == expected).then_some(expected)
        }
    }
}

/// 纳秒时间戳（临时 profile 目录名，进程内唯一）。
/// 桌面登录/验证码窗口的临时 profile 命名用。
#[cfg(not(target_os = "android"))]
struct NowStamp;

#[cfg(not(target_os = "android"))]
impl NowStamp {
    fn stamp() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    }
}
