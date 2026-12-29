//! RClaw Android 原生宿主。
//!
//! 装配由 `rclaw-desktop` 的 `assemble_apk_agent`（nativeStart 触发）完成，
//! 本 crate 提供配置解析 / 环境胶水 / 健康信号 / JNI 桥内核。Rust/Tokio 运行
//! 在应用进程内；gbrain 通过 `rclaw-gbrain` 直接注册工具，不创建 CLI 或 MCP
//! 子进程；skill Python 经 `bridge_executor::BridgePythonExecutor`（Chaquopy
//! 桥）执行。

mod bridge_executor;
#[cfg(target_os = "android")]
pub mod browser;
#[cfg(unix)]
pub mod cdp_browser;
mod host_glue;
pub mod keep_alive;

pub use bridge_executor::{BridgePythonExecutor, PendingApproval, SkillApprovalStore};
pub use host_glue::prepare_gbrain;
pub use host_glue::{
    approval_gate, build_channels, install_skill_gate, prepare_environment, read_marker_prefix,
    ApkChannels, ApprovalGateHandle, PreparedEnvironment,
};

#[cfg(target_os = "android")]
pub use jni_bridge::{set_java_vm, set_python_bridge};

use anyhow::{anyhow, Context, Result};
use rclaw_cli::config::Config as RClawConfig;
use rclaw_gbrain::{GBrainConfig, GBrainTools};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::Duration;

const RUNTIME_HEARTBEAT_STALE_AFTER_MS: u64 = 150_000;
const SKILL_CONFIG_MAX_COUNT: usize = 128;
const SKILL_CONFIG_MAX_BYTES: usize = 1024 * 1024;
const SKILL_CONFIG_TOTAL_MAX_BYTES: usize = 8 * 1024 * 1024;
const APPROVED_SCRIPT_MAX_COUNT: usize = 512;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AndroidConfig {
    /// Android `Context.filesDir` 的绝对路径。
    pub files_dir: String,
    /// 允许 gbrain 读取和上传的 app 私有工作目录；缺省与 TOML 的 agent.base_dir 相同。
    pub workspace_dir: Option<String>,
    /// Complete app-managed `rclaw.toml`.
    pub toml_config: Option<String>,
    /// App-private directory populated from APK skill assets by the Java host.
    pub bundled_skills_dir: Option<String>,
    /// App-private, non-backed-up directory for APK-managed skill config files.
    pub skill_configs_dir: Option<String>,
    /// Java 侧 `PackageManager.lastUpdateTime`（与内置 skill marker 同源的版本号）：
    /// 版本握手用——Rust 只在 marker 等于该值时才认为解包完成，避免与 Java 原地
    /// 重解包并发遍历同一棵树（覆盖安装后旧 marker 会让只查存在性的等待秒过）。
    pub bundled_skills_version: Option<String>,
    /// APK 管理的独立 skill 配置：相对 `agent/skills` 的路径 -> 完整文件内容。
    #[serde(default)]
    pub skill_configs: HashMap<String, String>,
    /// 用户通过 APK 文件编辑器明确保存过的 Python 脚本：相对 skills 路径 -> SHA-256。
    #[serde(default)]
    pub approved_skill_scripts: HashMap<String, String>,
    /// C2 首迁的 APK 安装代际（PackageManager 事实，由 Java 侧随启动 JSON 下发）：
    /// bootstrap 用它核对「这次迁移来自哪一次安装」，不再只依赖可被陈旧记录遮蔽的
    /// 落盘见证（R19 P1-03）。
    #[serde(default)]
    pub apk_last_update_time_ms: Option<i64>,
    #[serde(default)]
    pub apk_first_install_time_ms: Option<i64>,
    #[serde(default)]
    pub apk_source_dir: Option<String>,
    #[serde(default)]
    pub apk_package: Option<String>,
    /// 本次进程的 filesDir（Kotlin `context.getFilesDir()`）：首迁的落盘见证只在
    /// 这个固定私有位置读取，不再靠「向上找名为 files 的祖先」（R20 P1-03）。
    #[serde(default)]
    pub apk_files_dir: Option<String>,
    /// 安装事实版本（R22 P2-04）：新宿主恒为 1；缺失 = 旧宿主，取证失败时可与
    /// 「旧宿主不支持」区分（前者 fail closed，后者才允许落盘见证回退）。
    #[serde(default)]
    pub apk_facts_version: Option<i64>,
}

impl AndroidConfig {
    /// 最小宿主上下文（nativeInit 阶段：只有 filesDir；GUI 早于服务装配时，
    /// `resolve_android_config` 从 `filesDir/rclaw.toml` 文件补全——见 resolve_android_config）。
    pub fn minimal(files_dir: &str) -> Self {
        Self {
            files_dir: files_dir.to_string(),
            ..Default::default()
        }
    }
}

/// 启动取证日志（Android；宿主/桌面共用 filesDir/boot_debug.log）。
pub fn log_boot(step: &str) {
    let Some(context) = host_context() else {
        tracing::warn!(step, "boot log: 宿主上下文未就绪");
        return;
    };
    let path = context.files_dir.join("boot_debug.log");
    // 诊断日志只增不减会无限增长：超过 1MB 时截断重开（保留最近一次启动从
    // from_toml 取证起的内容会随下次启动自然补齐，无需归档）。
    if std::fs::metadata(&path)
        .map(|m| m.len() > 1024 * 1024)
        .unwrap_or(false)
    {
        let _ = std::fs::write(&path, "");
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let _ = writeln!(
            f,
            "[{}] {step}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        );
    }
}

pub struct ResolvedAndroidConfig {
    pub files_dir: PathBuf,
    pub workspace_dir: PathBuf,
    pub bundled_skills_dir: PathBuf,
    pub skill_configs_dir: PathBuf,
    /// 版本握手期望值（launch JSON 与 JNI 缓存取先 non-empty 者；均缺 = None，退旧语义）。
    pub bundled_skills_version: Option<String>,
    pub skill_configs: HashMap<String, String>,
    pub approved_skill_scripts: HashMap<String, String>,
    pub config: RClawConfig,
}

// ---- 内置 skill 版本握手：Java（MainActivity/AppConfig.toJson）→ Rust 的同源版本号 ----

/// Java 侧经 `nativeSetBundledSkillsVersion` 推送的当前 APK 版本（可覆盖更新，
/// 不用 OnceLock：同进程 instrumentation / 异常时序下二次 set 必须生效）。
static BUNDLED_SKILLS_VERSION: RwLock<Option<String>> = RwLock::new(None);

/// 记录 Java 推送的版本号；空串/空白视为清除。
/// 锁中毒时沿用 `into_inner` 恢复（与读路径一致）：版本握手不能因前一个 panic
/// 静默失效——失效会退回「只查 marker 存在」的旧语义，正是本次事故的成因。
pub fn set_bundled_skills_version(version: Option<String>) {
    let v = version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut slot = BUNDLED_SKILLS_VERSION
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = v;
}

pub fn cached_bundled_skills_version() -> Option<String> {
    BUNDLED_SKILLS_VERSION
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// 版本握手期望值：launch JSON 字段优先，JNI 缓存兜底；两边的空白串都按缺省处理。
fn effective_bundled_skills_version(launch: Option<&str>, cached: Option<&str>) -> Option<String> {
    let clean = |v: Option<&str>| {
        v.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    clean(launch).or_else(|| clean(cached))
}

/// v2（GUI 共享运行时）健康信号：`assemble_apk_agent` 成功后置位并周期喂心跳；
/// `is_healthy()` 只读它（v0.2.0 独立 host 线程路径已删除）。
static V2_RUNTIME_HEALTHY: AtomicBool = AtomicBool::new(false);
static V2_LAST_HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);
/// 装配在途标记：nativeStart 秒回后 Java 的 nativeStarted 立即为 true，而装配
/// （Python 导入、通道连接）在低端机上可超过 60 秒——这段窗口内健康检查必须
/// 判活，否则看门狗在装配完成前就杀进程（冷启动必死循环）。上限防装配死锁。
static ASSEMBLY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static ASSEMBLY_STARTED_AT_MS: AtomicU64 = AtomicU64::new(0);
const ASSEMBLY_GRACE_MS: u64 = 300_000;

/// v2 装配成功/停机时置位与清除。
pub fn set_runtime_healthy(healthy: bool) {
    V2_RUNTIME_HEALTHY.store(healthy, Ordering::Relaxed);
    if healthy {
        V2_LAST_HEARTBEAT_MS.store(unix_time_millis(), Ordering::Relaxed);
    }
}

/// 用系统浏览器打开外部链接（Android intent；Java 侧持有 app context）。
pub fn open_url(url: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::open_url(url)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = url;
        Err(anyhow!(
            "open_url 仅在 Android 宿主可用（桌面走系统 shell）"
        ))
    }
}

/// Android 独立文档任务窗：拉起 `DocTaskActivity`（独立 task，最近任务可见、
/// 可与 RClaw 主任务像两个 app 一样切换）。`payload` 为私有载荷文件绝对路径；
/// `doc_key` 为每篇文档的稳定标识（文档身份哈希 path|chatId|blob，Intent data
/// URI 主体：同一篇复用任务卡、不同文档各开一张）；`meta_path` 为本篇 meta
/// 文件路径（冷重建/关闭清理以它为准）。
pub fn start_doc_task(
    display: &str,
    path: &str,
    payload: &str,
    theme: &str,
    doc_key: &str,
    meta_path: &str,
) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::start_doc_task(display, path, payload, theme, doc_key, meta_path)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (display, path, payload, theme, doc_key, meta_path);
        Err(anyhow!("start_doc_task 仅在 Android 宿主可用"))
    }
}

/// 应用内更新：拉起系统安装器安装已下载的 APK。`apk_abs` 必须位于 FileProvider
/// 暴露的 files/ 之下（file_paths.xml 的 `<files-path path="."/>`；下载命令落在
/// files/update/）。Android 8+ 首次会先引导到「未知来源安装」授权页。
pub fn install_update(apk_abs: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::install_update(apk_abs)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = apk_abs;
        Err(anyhow!(
            "install_update 仅在 Android 宿主可用（桌面走自替换脚本）"
        ))
    }
}

/// 应用内更新预检：待装 APK 必须与已安装包同包名、同签名，且 versionCode 不
/// 降级——系统安装器对这几类问题分别只报「软件包与现有软件包存在冲突」/
/// 「版本降级」，用户看不出是签名问题，也不知道重装会丢本地配置。
/// 返回 `Ok("ok")`；否则返回可直接展示的中文原因。
pub fn verify_update_apk(apk_abs: &str) -> Result<String> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::verify_update_apk(apk_abs)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = apk_abs;
        Err(anyhow!(
            "verify_update_apk 仅在 Android 宿主可用（桌面走自替换脚本）"
        ))
    }
}

/// CDP 浏览器会话就绪信息（Java start JSON 带回；pid 供拼 DevTools socket 名，
/// 尺寸为 WebView 离屏布局的真实 Display CSS 视口，指纹一致性记录用）。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct BrowserSessionInfo {
    pub pid: u32,
    /// WebView 创建代际（Java 侧 createEpoch）：复用不变、重建递增。
    /// 触摸降级标志据此判定「WebView 是否真的换了」（pid 是应用进程号，
    /// 销毁重建也不变，不能当实例身份）。
    pub epoch: u32,
    pub width: i64,
    pub height: i64,
    pub dpr: f64,
}

/// CDP 浏览器会话：确保长驻调试 WebView 在跑（阻塞至就绪，至多 15s）。
pub fn browser_session_start() -> Result<BrowserSessionInfo> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::browser_session_start()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(anyhow!("CDP 浏览器仅在 Android 宿主可用"))
    }
}

/// CDP 浏览器会话：销毁长驻 WebView（下次使用自动重建）。
pub fn browser_session_stop() -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::browser_session_stop()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(anyhow!("CDP 浏览器仅在 Android 宿主可用"))
    }
}

/// CDP 浏览器会话：离屏截图到 PNG（View.draw 软件位图，不走 CDP——离屏 WebView
/// 无合成器帧）。阻塞至绘制完成（至多 20s）。
pub fn browser_session_screenshot(abs_path: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::browser_session_screenshot(abs_path)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = abs_path;
        Err(anyhow!("CDP 浏览器仅在 Android 宿主可用"))
    }
}

/// CDP 浏览器悬浮窗：展开面板并挂载 WebView（Google 风控页人工过码入口）。
/// 无悬浮窗权限时发引导通知并返回错误（park 不阻断）。
pub fn browser_overlay_expand() -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::browser_overlay_expand()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(anyhow!("CDP 浏览器仅在 Android 宿主可用"))
    }
}

/// CDP 浏览器悬浮窗：展开面板并导航到指定 http(s) URL（聊天链接默认应用内
/// 打开；仅 Android 宿主可用，桌面走系统浏览器）。
pub fn browser_overlay_open_url(url: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::browser_overlay_open_url(url)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = url;
        Err(anyhow!("CDP 浏览器仅在 Android 宿主可用"))
    }
}

/// CDP 浏览器悬浮窗：收起为气泡（WebView 摘回离屏，agent 不受影响）。
pub fn browser_overlay_collapse() -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::browser_overlay_collapse()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(anyhow!("CDP 浏览器仅在 Android 宿主可用"))
    }
}

/// CDP 浏览器悬浮窗：摘窗（WebView 回离屏，不销毁会话）。
pub fn browser_overlay_dismiss() -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::browser_overlay_dismiss()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(anyhow!("CDP 浏览器仅在 Android 宿主可用"))
    }
}

/// WebView 当前是否挂在悬浮窗面板里（截图分流：attached 走 CDP 截图）。
/// 查询失败按离屏处理。
pub fn browser_overlay_attached() -> bool {
    #[cfg(target_os = "android")]
    {
        jni_bridge::browser_overlay_attached().unwrap_or(false)
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}

/// Google 风控页命中：高优通知 + 尽力自动展开悬浮窗。失败仅记日志不阻断
/// （park 照常等待；桌面无此能力为 no-op）。
pub fn notify_captcha_detected(url: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::notify_captcha_detected(url)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = url;
        Ok(())
    }
}

/// 会话内点开工作区媒体（相对 agent/ 的路径，如 media/skilltest_fish.mp4）：
/// 经 FileProvider 只读 URI 拉起系统播放器/查看器。
pub fn open_media(relative_path: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::open_media(relative_path)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = relative_path;
        Err(anyhow!(
            "open_media 仅在 Android 宿主可用（桌面走系统 shell）"
        ))
    }
}

/// 前台服务通知状态更新（任务运行中 busy=true：绿色 accent + 进度动画；
/// 空闲：上下文占用 + 内存文案）。桌面平台 no-op。
pub fn update_runtime_status(text: &str, busy: bool) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::update_runtime_status(text, busy)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (text, busy);
        Ok(())
    }
}

/// turn 收尾提醒通知（独立「任务完成」通道；调用方负责前台门闸过滤）。
/// 桌面平台 no-op。
pub fn notify_turn_done(
    channel: &str,
    chat_id: &str,
    record_id: i64,
    reply_id: i64,
    text: &str,
) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::notify_turn_done(channel, chat_id, record_id, reply_id, text)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (channel, chat_id, record_id, reply_id, text);
        Ok(())
    }
}

/// 撤销 desktop 同一会话记录中已查看的回复。i64::MAX 仅用于该记录已删除。
pub fn cancel_turn_done(chat_id: &str, record_id: i64, reply_id: i64) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::cancel_turn_done(chat_id, record_id, reply_id)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (chat_id, record_id, reply_id);
        Ok(())
    }
}

/// 一次性领取任务完成通知的会话导航（JSON 包含 chat_id、record_id、reply_id）。
pub fn take_done_chat() -> Result<Option<String>> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::take_done_chat()
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(None)
    }
}

/// ask_user 待应答通知（独立「提问确认」通道；调用方负责前台门闸过滤）。
/// 桌面平台 no-op。
pub fn notify_ask_user(question_id: &str, title: &str, body: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::notify_ask_user(question_id, title, body)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (question_id, title, body);
        Ok(())
    }
}

/// 撤销一条 ask_user 通知（终态时调用）。桌面平台 no-op。
pub fn cancel_ask_user_notification(question_id: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::cancel_ask_user_notification(question_id)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = question_id;
        Ok(())
    }
}

/// 清理全部 ask_user 通知（runtime 启动时清进程死亡残留）。桌面平台 no-op。
pub fn cancel_all_ask_user_notifications() -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::cancel_all_ask_user_notifications()
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(())
    }
}

/// 应用 GUI 是否在前台（完成通知的门闸）。桌面恒 true。
pub fn app_foreground() -> bool {
    #[cfg(target_os = "android")]
    {
        jni_bridge::app_foreground().unwrap_or(true)
    }
    #[cfg(not(target_os = "android"))]
    {
        true
    }
}

/// 当前网络是否按流量计费（蜂窝数据、标了「按流量计费」的 Wi-Fi）。多端同步只在两处
/// 看它：界面在后台时的轮询只在非计费网络下进行、计费网络下的首次同步要用户确认。问不到
/// （JavaVM 没就绪、没有网络）时按不计费算。桌面恒 false。
pub fn network_metered() -> bool {
    #[cfg(target_os = "android")]
    {
        jni_bridge::network_metered().unwrap_or(false)
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}

/// 拍照/录视频/扫配对码（kind: photo|video|scan）：起系统相机，结果走 Activity onActivityResult
/// → CaptureBridge 落盘 uploads/ + 写 capture_result.json。扫码时 `request_id` 贯穿到
/// Java/Kotlin 侧，用来认领本轮的标记、照片与结果；拍照/录视频传空串。
pub fn capture(kind: &str, request_id: &str) -> Result<String> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::capture(kind, request_id)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (kind, request_id);
        Err(anyhow!("capture 仅在 Android 宿主可用"))
    }
}

pub fn record_start(keep_original: bool) -> Result<String> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::record_start(keep_original)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = keep_original;
        Err(anyhow!("录音仅 Android 宿主支持"))
    }
}

pub fn record_stop() -> Result<String> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::record_stop()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(anyhow!("录音仅 Android 宿主支持"))
    }
}

pub fn record_cancel() -> Result<bool> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::record_cancel()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(anyhow!("录音仅 Android 宿主支持"))
    }
}

pub fn record_amplitude() -> i32 {
    #[cfg(target_os = "android")]
    {
        jni_bridge::record_amplitude().unwrap_or(0)
    }
    #[cfg(not(target_os = "android"))]
    {
        0
    }
}

pub fn record_haptic() {
    #[cfg(target_os = "android")]
    let _ = jni_bridge::record_haptic();
}

/// 保存到系统相册（MediaStore）。kind: photo|video|audio。
pub fn save_to_gallery(abs_path: &str, kind: &str) -> Result<String> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::save_to_gallery(abs_path, kind)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (abs_path, kind);
        Err(anyhow!("保存到相册仅 Android 宿主支持"))
    }
}

/// 转发工作区媒体到其它应用（ACTION_SEND 系统分享面板；相对 agent/ 的路径）。
pub fn share_file(relative_path: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::share_file(relative_path)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = relative_path;
        Err(anyhow!("转发仅 Android 宿主支持"))
    }
}

/// 项目工作目录文件的系统打开（v2.8.82）：Rust 已把文件复制到 filesDir 下的
/// 暂存目录，`rel_under_files` 相对 files 目录（FileProvider 的 config_root "."
/// 覆盖整个 files 目录）。
pub fn open_media_under_files(rel_under_files: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::open_media_under_files(rel_under_files)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = rel_under_files;
        Err(anyhow!("open_media_under_files 仅 Android 宿主支持"))
    }
}

/// 受控外部编辑快照（filesDir 下 .doc_open 等快照，codex R8 #41）：在 files
/// 根内做 containment 校验后以 ACTION_EDIT + 读写 URI 授权交给系统编辑器；
/// 无 ACTION_EDIT 处理器时回退只读 ACTION_VIEW（NativeBridge.openMediaEditableUnderFiles）。
pub fn open_media_editable_under_files(rel_under_files: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::open_media_editable_under_files(rel_under_files)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = rel_under_files;
        Err(anyhow!(
            "open_media_editable_under_files 仅 Android 宿主支持"
        ))
    }
}

/// 项目工作目录文件的系统转发（暂存副本同上）。
pub fn share_file_under_files(rel_under_files: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::share_file_under_files(rel_under_files)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = rel_under_files;
        Err(anyhow!("share_file_under_files 仅 Android 宿主支持"))
    }
}

/// 把纯文本分享到其它应用（ACTION_SEND text/plain：微信/QQ 收为聊天文字）。
pub fn share_text(title: &str, text: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::share_text(title, text)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (title, text);
        Err(anyhow!("分享文本仅 Android 宿主支持"))
    }
}

/// 读系统剪贴板落盘到 dest_dir（文本 → .txt；content:// URI → 原名文件）。
/// 返回 "ok:<文件名>" / "empty" / "error:<原因>"。
pub fn read_clipboard_to_file(dest_dir: &str) -> Result<String> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::read_clipboard_to_file(dest_dir)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = dest_dir;
        Err(anyhow!("读取系统剪贴板仅 Android 宿主支持"))
    }
}

/// 把文件以 FileProvider URI 写入系统剪贴板（文件管理器可粘贴）。
pub fn copy_file_to_clipboard(abs_path: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::copy_file_to_clipboard(abs_path)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = abs_path;
        Err(anyhow!("复制到系统剪贴板仅 Android 宿主支持"))
    }
}

/// 文档保存到系统下载目录（MediaStore.Downloads）。
/// 返回 "ok" / "permission_requested" / "error:<原因>"。
pub fn save_to_downloads(abs_path: &str) -> Result<String> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::save_to_downloads(abs_path)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = abs_path;
        Err(anyhow!("保存到下载目录仅 Android 宿主支持"))
    }
}

/// 解码音频为 16kHz 单声道 WAV。返回 "ok" 或 "error:<原因>"。
pub fn decode_to_wav(audio_abs: &str, wav_abs: &str) -> Result<String> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::decode_to_wav(audio_abs, wav_abs)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (audio_abs, wav_abs);
        Err(anyhow!("音频解码仅 Android 宿主支持"))
    }
}

pub fn load_whisper_lib() -> Result<bool> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::load_whisper_lib()
    }
    #[cfg(not(target_os = "android"))]
    {
        Err(anyhow!("whisper 仅 Android 宿主支持"))
    }
}

/// whisper 转写（阻塞，工作线程调用）。返回转写文本或 "error:<原因>"。
pub fn whisper_transcribe(model: &str, wav: &str, lang: &str) -> Result<String> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::whisper_transcribe(model, wav, lang)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (model, wav, lang);
        Err(anyhow!("whisper 仅 Android 宿主支持"))
    }
}

/// 后台线程下载 whisper 模型（多镜像，进度写状态文件）。
pub fn whisper_model_download(urls: &[&str], dest_name: &str) -> Result<bool> {
    #[cfg(target_os = "android")]
    {
        jni_bridge::whisper_model_download(urls, dest_name)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (urls, dest_name);
        Err(anyhow!("模型下载仅 Android 宿主支持"))
    }
}

/// v2 心跳：agent loop 存活期间每 30 秒调用（与 v0.2.0 run() 的节奏一致）。
pub fn mark_v2_heartbeat() {
    V2_LAST_HEARTBEAT_MS.store(unix_time_millis(), Ordering::Relaxed);
}

/// 装配开始/结束（`assemble_apk_agent` 进入时置位，Drop 守卫清除）。
pub fn begin_assembly() {
    ASSEMBLY_STARTED_AT_MS.store(unix_time_millis(), Ordering::Relaxed);
    ASSEMBLY_IN_FLIGHT.store(true, Ordering::Relaxed);
}

pub fn end_assembly() {
    ASSEMBLY_IN_FLIGHT.store(false, Ordering::Relaxed);
}

/// 宿主启动上下文（MainActivity/nativeStart 记录；桌面 GUI 装配与 home 解析读取）。
#[derive(Clone)]
pub struct AndroidHostContext {
    pub files_dir: PathBuf,
    pub config_json: String,
}

static HOST_CONTEXT: OnceLock<Mutex<Option<AndroidHostContext>>> = OnceLock::new();

/// `:weblogin` 进程回传的登录结果（session → JSON；只保存成功/终止状态）。
static WEB_LOGIN_RESULTS: OnceLock<Mutex<std::collections::HashMap<String, String>>> =
    OnceLock::new();

/// 宿主已启动、仍可接收结果的登录会话（取消后即撤销接收资格）。
static WEB_LOGIN_ACTIVE: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();

/// 已领取终态、等待宿主校验/保存的会话（拒绝第二个终态进入结果表）。
static WEB_LOGIN_CLAIMED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();

/// 已结束的 :weblogin 会话记录（R19-05）：`(session, pid, 宿主清理完成)`。
///
/// Activity 在**杀进程前**发出的帧只能证明「窗口已收尾」；真正的退出见证由宿主
/// 按登记的 pid 观察（kill(pid, 0) == ESRCH），随后由宿主幂等清理本会话目录，
/// 两步都完成才算退净。撤销/取消**不清除**该记录（已结束的进程无法补发帧）。
static WEB_LOGIN_FINISHED: OnceLock<Mutex<std::collections::VecDeque<(String, i32, bool)>>> =
    OnceLock::new();

fn web_login_finished() -> &'static Mutex<std::collections::VecDeque<(String, i32, bool)>> {
    WEB_LOGIN_FINISHED.get_or_init(|| Mutex::new(std::collections::VecDeque::new()))
}

/// 启动握手文件（R22-01）：宿主在拉起 Activity 前写入 `abort=0`，Activity 在
/// **初始化 WebView 之前**把自己 pid 写进去并检查 abort；取消先到则该 Activity
/// 拒绝初始化。没有 pid 又没有 abort 的会话不能证明退出（保持占用）。
fn handshake_path(session: &str) -> Option<std::path::PathBuf> {
    host_context().map(|context| {
        context
            .files_dir
            .join(format!("weblogin-{session}.handshake"))
    })
}

fn abort_marker_path(session: &str) -> Option<std::path::PathBuf> {
    host_context().map(|context| context.files_dir.join(format!("weblogin-{session}.abort")))
}

/// 隔离进程的终态结果文件（R26-04）：Activity 在广播/退出之前原子写入，
/// 广播迟到或进程先退出都不会丢结果；宿主领取后删除。
fn result_file_path(session: &str) -> Option<std::path::PathBuf> {
    host_context().map(|context| context.files_dir.join(format!("weblogin-{session}.result")))
}

/// 交接确认文件（R28-03）：宿主成功领取终态后写入；:weblogin 进程的交接
/// 循环看到它即确认「宿主已纳管」，结束交接等待并退出进程。
fn ack_file_path(session: &str) -> Option<std::path::PathBuf> {
    host_context().map(|context| context.files_dir.join(format!("weblogin-{session}.ack")))
}

/// 握手状态文件（R24-01）：`prepared` = 宿主已准备、Activity 未领取；
/// `pid=<n>` = Activity 已在**跨进程锁内**领取并登记进程；`aborted` = 宿主在
/// 领取前取消。领取与撤销在同一个锁目录里串行，不存在「读旧状态再覆写」。
const HANDSHAKE_PREPARED: &str = "prepared";
const HANDSHAKE_ABORTED: &str = "aborted";

/// 跨进程临界区（R25-02/R26-01）：**全局** lock 文件上的内核互斥（Android 用
/// fcntl，与 Kotlin 的 FileChannel.lock 同一机制）。POSIX 记录锁按进程归属，
/// 同进程两个线程可以同时取得——因此宿主内再叠一把进程级互斥，从打开 FD 到
/// 关闭 FD 全程串行；持有进程退出时内核释放。锁文件是全局且**永不删除**的，
/// 避免等待者锁住旧 inode、新持有者锁住新 inode。
fn handshake_lock_path() -> Option<std::path::PathBuf> {
    host_context().map(|context| context.files_dir.join("weblogin-handshake.lock"))
}

static HANDSHAKE_PROCESS_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

struct HandshakeLock<'a> {
    _file: std::fs::File,
    /// 宿主进程内互斥（R26-01）：POSIX 记录锁不区分同进程的两个 FD。
    _process: std::sync::MutexGuard<'a, ()>,
}

#[cfg(target_os = "android")]
fn try_lock_handshake(file: &std::fs::File) -> bool {
    use std::os::unix::io::AsRawFd as _;
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    lock.l_start = 0;
    lock.l_len = 0;
    // F_SETLK 非阻塞：被其他进程持有时返回 EAGAIN/EACCES。
    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock as *const libc::flock) == 0 }
}

#[cfg(not(target_os = "android"))]
fn try_lock_handshake(_file: &std::fs::File) -> bool {
    // 该握手协议只在 Android 使用；桌面编译期保留无锁实现。
    true
}

fn acquire_handshake_lock(_session: &str) -> Option<HandshakeLock<'static>> {
    acquire_handshake_lock_budget(_session, std::time::Duration::from_secs(2))
}

/// 同上，但锁等待预算可调（R31-07）：启动路径的重判按剩余时间截断锁等待。
fn acquire_handshake_lock_budget(
    _session: &str,
    budget: std::time::Duration,
) -> Option<HandshakeLock<'static>> {
    acquire_handshake_lock_deadline(_session, std::time::Instant::now() + budget)
}

/// 有界取锁（R38-10/R39-09）：try 轮询按剩余时长截断，**取锁成功前也复
/// 查截止**（到期即使锁恰好可用也不领取）；损坏按可取处理（into_inner，
/// 同进程其它入口已按损坏续作）。
fn bounded_lock<T>(
    lock: &Mutex<T>,
    deadline: std::time::Instant,
) -> Option<std::sync::MutexGuard<'_, T>> {
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match lock.try_lock() {
            Ok(guard) => {
                // 取得后复查截止（R41-06）：到期归还锁（不使用其内容）。
                if deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
                {
                    return None;
                }
                return Some(guard);
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(5).min(remaining));
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                // 取得后复查截止（R41-06）：同上（损坏恢复也不在截止后使用）。
                if deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
                {
                    return None;
                }
                return Some(poisoned.into_inner());
            }
        }
    }
}

/// 同上，但**直接接收绝对截止**（R38-09）：进程内互斥与文件锁的两层等待
/// 都按同一截止轮询（睡眠按剩余时长截断，不再以固定步长越过截止）；调用
/// 方取得锁后仍须紧邻读操作复查同一截止（锁内成功不延长截止）。
fn acquire_handshake_lock_deadline(
    _session: &str,
    deadline: std::time::Instant,
) -> Option<HandshakeLock<'static>> {
    // 进程内先串行（R26-01）：同一进程的两个 FD 对同一 inode 都能拿到 F_SETLK，
    // 且关闭任一 FD 会释放该进程全部锁——必须在宿主内也互斥。两层等待共用
    // **同一**截止（R33-07）：文件锁不再重新计时，预算不会被叠吃。
    let process = loop {
        match HANDSHAKE_PROCESS_LOCK.try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10).min(remaining));
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                break poisoned.into_inner();
            }
        }
    };
    let path = handshake_lock_path()?;
    // 进程锁拿到后先复查截止（R36-07）：过期不再打开/创建锁文件。
    if std::time::Instant::now() >= deadline {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .ok()?;
    loop {
        // 先查截止再尝试（R35-08/R38-09）：过期后即使锁恰好可用也不领取；
        // 等待睡眠按剩余时长截断。
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        if try_lock_handshake(&file) {
            return Some(HandshakeLock {
                _file: file,
                _process: process,
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(20).min(remaining));
    }
}

/// 同目录临时文件写完再原子替换（R25-02）：进程中途退出不会留下半截状态。
fn write_state_atomic(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    write_state_atomic_with_deadline(
        path,
        text,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

/// 同上，但写入与替换之间复查**绝对截止**（R35-08）：过期不替换（原子性
/// 保持：正式文件未被触碰；临时文件顺手清掉，下一轮幂等重写）。
fn write_state_atomic_with_deadline(
    path: &std::path::Path,
    text: &str,
    deadline: std::time::Instant,
) -> std::io::Result<()> {
    // 入口先查截止（R36-07）：过期不开始写入。
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "截止已过，未写入",
        ));
    }
    let tmp = path.with_extension("state.tmp");
    std::fs::write(&tmp, text)?;
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "写入后截止已过，未替换正式文件",
        ));
    }
    std::fs::rename(&tmp, path)
}

/// 准备一次握手（R24-01）：失败必须上抛，调用方**不得**继续拉起 Activity。
fn prepare_web_login_handshake(session: &str) -> anyhow::Result<()> {
    let lock = acquire_handshake_lock(session)
        .ok_or_else(|| anyhow::anyhow!("登录握手锁不可用，请重试"))?;
    let handshake = handshake_path(session).ok_or_else(|| anyhow::anyhow!("宿主目录不可用"))?;
    // 旧取消标记清不掉就**不能**开始新一轮（R27-01）：残留标记会在
    // read_handshake_state 的 prepared+标记 分支把本次登录误判成已取消。
    if let Some(path) = abort_marker_path(session) {
        if path.exists() {
            std::fs::remove_file(path)
                .map_err(|error| anyhow::anyhow!("清理旧取消标记失败: {error}"))?;
        }
    }
    write_state_atomic(&handshake, &format!("{HANDSHAKE_PREPARED}\n"))
        .map_err(|error| anyhow::anyhow!("写入登录握手失败: {error}"))?;
    drop(lock);
    Ok(())
}

#[allow(dead_code)]
/// 取消尚未完成领取的启动（R24-01/R25-02）：取消标记先写（不依赖锁）；锁内
/// 只有状态仍是 `prepared`（未领取）才改成 `aborted`——已领取的会话必须等
/// 真实进程退出，绝不能被取消方改写。本次取锁失败时，后续退出探测的锁内
/// 重试会按 abort 标记补做撤销。
fn cancel_web_login_handshake(session: &str) {
    cancel_web_login_handshake_with_deadline(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

/// 同上，但标记写入、握手锁与 prepared 替换共用**绝对截止**（R37-10）：
/// 过期不再开始/继续撤销（下次调用重试）。
fn cancel_web_login_handshake_with_deadline(session: &str, deadline: std::time::Instant) {
    let expired = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
    };
    if expired() {
        return;
    }
    if let Some(path) = abort_marker_path(session) {
        let _ = std::fs::write(path, "abort=1\n");
    }
    if expired() {
        return;
    }
    let Some(lock) = acquire_handshake_lock_deadline(session, deadline) else {
        return;
    };
    if expired() {
        return;
    }
    if let Some(path) = handshake_path(session) {
        // 只有**完整单帧 prepared** 才允许转 aborted（R26-01/R31-02）：混合
        // 内容/半截/读失败保持待确认，由后续锁内重试处理，绝不能覆盖已领取
        // 的 PID。
        if let Ok(text) = std::fs::read_to_string(&path) {
            if matches!(parse_handshake_frame(&text), HandshakeFrame::Prepared) {
                let _ = write_state_atomic_with_deadline(
                    &path,
                    &format!("{HANDSHAKE_ABORTED}\n"),
                    deadline,
                );
            }
        }
    }
    drop(lock);
}

/// 无帧时的握手状态（R24-01）：读取在跨进程锁内完成，与 Activity 的领取串行。
#[cfg(target_os = "android")]
enum HandshakeState {
    Claimed(i32),
    Aborted,
    Pending,
}

#[cfg(target_os = "android")]
fn read_handshake_state_with_deadline(
    session: &str,
    deadline: std::time::Instant,
) -> HandshakeState {
    let Some(lock) = acquire_handshake_lock_deadline(session, deadline) else {
        // 取不到锁 = 正在领取/撤销：不能证明退出，保持占用。
        return HandshakeState::Pending;
    };
    let state = read_handshake_state_locked(session, deadline);
    drop(lock);
    state
}

/// 锁内读取握手状态（调用方必须已持握手锁；R28-02）：清扫与状态判定共用，
/// 握手内容**单帧**解析（R31-02）：只接受完整单帧——`prepared`、`aborted`、
/// 或单条 `pid=<正 i32>`（兼容尾换行）；混合内容/多行/半截/非法 PID 一律
/// Unknown，绝不猜。清扫与现行会话的读取/取消按同一格式判定。
enum HandshakeFrame {
    Prepared,
    Aborted,
    // pid 只在 Android 目标被读取（判活/登记）；非 Android 只匹配 Prepared。
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    Claimed(i32),
    Unknown,
}

fn parse_handshake_frame(text: &str) -> HandshakeFrame {
    // 只剥**协议允许的帧尾换行**（R32-02）：前导空白/其他空白 = 非法帧；
    // PID 字段必须是非空 ASCII 十进制数字（正值、i32 范围），跨行/带空白
    // 的 PID 一律 Unknown——与 Kotlin 端的全文字面比较语义对齐。
    let trimmed = text.trim_end_matches(['\n', '\r']);
    if trimmed == HANDSHAKE_PREPARED {
        return HandshakeFrame::Prepared;
    }
    if trimmed == HANDSHAKE_ABORTED {
        return HandshakeFrame::Aborted;
    }
    if let Some(value) = trimmed.strip_prefix("pid=") {
        if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(pid) = value.parse::<i32>() {
                if pid > 0 {
                    return HandshakeFrame::Claimed(pid);
                }
            }
        }
    }
    HandshakeFrame::Unknown
}

/// 避免同进程内重复取锁（POSIX 记录锁按进程归属，嵌套取锁会互相干扰）。
/// 调用方必须已持锁且已复查截止（R38-10）：锁内 Prepared 补写收同一截止。
#[cfg(target_os = "android")]
fn read_handshake_state_locked(session: &str, deadline: std::time::Instant) -> HandshakeState {
    let state = match handshake_path(session) {
        Some(path) => match std::fs::read_to_string(&path) {
            Ok(text) => match parse_handshake_frame(&text) {
                HandshakeFrame::Claimed(pid) => HandshakeState::Claimed(pid),
                HandshakeFrame::Aborted => HandshakeState::Aborted,
                HandshakeFrame::Prepared => {
                    if abort_marker_path(session)
                        .map(|abort| abort.exists())
                        .unwrap_or(false)
                        && write_state_atomic_with_deadline(
                            &path,
                            &format!("{HANDSHAKE_ABORTED}\n"),
                            deadline,
                        )
                        .is_ok()
                    {
                        // 补写**成功**才算已安全撤销（R27-01）：写失败保持
                        // Pending，等下一轮锁内重试，绝不提前提供退出见证。
                        HandshakeState::Aborted
                    } else {
                        HandshakeState::Pending
                    }
                }
                // 空/半截/混合状态（R31-02）：保持待确认，不据此放槽。
                HandshakeFrame::Unknown => HandshakeState::Pending,
            },
            // 文件**确实不存在**且取消标记存在：取消赢在准备完成之前，清理
            // 幂等（R27-01）。其它读取错误一律 Pending——读错误不能当作
            // 「已安全撤销」的退出见证，否则已领取且活着的进程会被误判退净。
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if abort_marker_path(session)
                    .map(|abort| abort.exists())
                    .unwrap_or(false)
                {
                    HandshakeState::Aborted
                } else {
                    HandshakeState::Pending
                }
            }
            Err(_) => HandshakeState::Pending,
        },
        None => HandshakeState::Pending,
    };
    state
}

#[allow(dead_code)]
/// 删除握手产物（状态文件、abort 标记与临时文件）。清理也走同一握手协议
/// （R26-01）：持锁期间领取/撤销不能插进来；**全局锁文件保留**，避免等待者
/// 锁住旧 inode 而新持有者锁住另一个 inode。
fn remove_handshake_files(session: &str) {
    let Some(_lock) = acquire_handshake_lock(session) else {
        // 取不到锁：不删（宁可残留状态文件，也不能在临界区外删除）。
        return;
    };
    remove_handshake_files_locked(session);
}

#[allow(dead_code)]
/// 锁内删除握手产物（调用方必须已持握手锁；R28-02）。
fn remove_handshake_files_locked(session: &str) {
    remove_handshake_files_locked_with_deadline(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    );
}

/// 同上，但各批删除之间复查**绝对截止**（R35-08）：返回 false = 未全部删完
/// （调用方按「未清净」处理，下一轮幂等重试；已删部分不回滚）。
fn remove_handshake_files_locked_with_deadline(
    session: &str,
    deadline: std::time::Instant,
) -> bool {
    // 删除顺序（R36-08）：关联产物（结果/取消标记/ack）**先**删，终态
    // 握手**最后**删——中断后握手帧仍在，下一次重判读到同一状态就会续
    // 清；握手先没而产物残留会被 Missing 分支误消费。每次删除都核对成
    // 败（Ok 或 NotFound = 已消失；其它错误 = 未清净）。
    let gone = |path: &std::path::Path| match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    };
    let expired = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
    };
    // 入口先查截止（R38-09）：过期不开始任何删除。
    if expired() {
        return false;
    }
    let handshake = handshake_path(session);
    let tmps: Vec<std::path::PathBuf> = handshake
        .as_ref()
        .map(|path| {
            vec![
                path.with_extension("state.tmp"),
                path.with_extension("handshake.tmp"),
            ]
        })
        .unwrap_or_default();
    // ① 结果密文与临时副本（R38-09：逐项删除之间复查截止，一项晚返回
    // 后下一项不再自动开始）。
    let mut all_gone = true;
    if let Some(path) = result_file_path(session) {
        if expired() {
            return false;
        }
        all_gone &= gone(&path);
        if !all_gone || expired() {
            return false;
        }
        all_gone &= gone(&path.with_extension("result.tmp"));
        if !all_gone || expired() {
            return false;
        }
    }
    // ② 取消标记
    if let Some(path) = abort_marker_path(session) {
        if expired() {
            return false;
        }
        all_gone &= gone(&path);
        if !all_gone || expired() {
            return false;
        }
    }
    // ③ 交接确认
    if let Some(path) = ack_file_path(session) {
        if expired() {
            return false;
        }
        all_gone &= gone(&path);
        if !all_gone || expired() {
            return false;
        }
    }
    // ④ 临时文件（Rust/Kotlin 两套，R27-02）
    for tmp in tmps {
        if expired() {
            return false;
        }
        all_gone &= gone(&tmp);
        if !all_gone || expired() {
            return false;
        }
    }
    // ⑤ 终态握手**最后**删（R36-08）。
    if let Some(path) = handshake.as_ref() {
        if expired() {
            return false;
        }
        all_gone &= gone(path);
    }
    // 声明清净前复查截止（R38-09）：最后一项的删除晚返回后不再越过截止。
    if expired() {
        return false;
    }
    all_gone
}

/// 「已证明取消」退净见证的哨兵 pid（R39-07）：与有效 PID 区分——判活
/// 路径见到哨兵跳过 kill(pid,0)，按目录清净与否续清。
const WEB_LOGIN_ABORT_SENTINEL: i32 = -1;

/// 有界登记一次结束帧（session → pid）。超出上限淘汰最旧（同时只有一个登录槽，
/// 正常不会触发）。
#[cfg(target_os = "android")]
fn record_web_login_finished(session: &str, pid: i32) {
    if let Ok(mut guard) = web_login_finished().lock() {
        if let Some(entry) = guard.iter_mut().find(|item| item.0 == session) {
            entry.1 = pid;
            entry.2 = false;
            return;
        }
        guard.push_back((session.to_string(), pid, false));
        while guard.len() > 32 {
            guard.pop_front();
        }
    }
}

/// 登记「已证明取消」的退净见证（R39-07，无 PID 帧的登录会话）：pid 用
/// 哨兵与有效 PID 区分；cleaned 标志随后由判活路径更新。已有**有效 pid**
/// 证据的条目不动（更强的证据优先）。
#[cfg(target_os = "android")]
fn record_web_login_finished_aborted(session: &str) {
    if let Ok(mut guard) = web_login_finished().lock() {
        if let Some(entry) = guard.iter_mut().find(|item| item.0 == session) {
            if entry.1 > 0 {
                return;
            }
            entry.1 = WEB_LOGIN_ABORT_SENTINEL;
            return;
        }
        guard.push_back((session.to_string(), WEB_LOGIN_ABORT_SENTINEL, false));
        while guard.len() > 32 {
            guard.pop_front();
        }
    }
}

/// 该会话的独立进程是否已确认退出且宿主清理完目录（调用方可据此释放启动槽）。
pub fn web_login_process_exited(session: &str) -> bool {
    web_login_process_exited_with_deadline(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

/// 同上，但目录清理/握手读锁/递归判定共用**绝对截止**（R36-09）：过期
/// 返回 false（未清净，调用方可重试），绝不越过预算开始新的清理。
pub fn web_login_process_exited_with_deadline(session: &str, deadline: std::time::Instant) -> bool {
    let expired = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
    };
    if expired() {
        return false;
    }
    let Ok(mut guard) = web_login_finished().lock() else {
        return false;
    };
    if expired() {
        return false;
    }
    let Some(index) = guard.iter().position(|item| item.0 == session) else {
        drop(guard);
        // 没有帧记录：按跨进程握手协议判定（R24-01）。锁内读到 pid = Activity
        // 已领取（迟到帧也走正常判活）；读到 aborted = 取消赢在领取之前，迟到
        // Activity 会拒绝初始化，目录可清；其余一律不能证明退出，保持占用。
        #[cfg(target_os = "android")]
        {
            // R38-10：读取收**同一绝对截止**（不再用独立预算重新计时）。
            match read_handshake_state_with_deadline(session, deadline) {
                HandshakeState::Claimed(pid) => {
                    if expired() {
                        return false;
                    }
                    record_web_login_finished(session, pid);
                    return web_login_process_exited_with_deadline(session, deadline);
                }
                HandshakeState::Aborted => {
                    // R39-07：取消已证明（无 PID 帧）：把取消证明写进退净见
                    // 证（哨兵 pid）——后续重试凭此续清，不再依赖磁盘上的
                    // abort 标记（最后一项删除晚返回不再丢退出依据）。
                    record_web_login_finished_aborted(session);
                    return cleanup_web_login_dirs_with_deadline(session, deadline);
                }
                HandshakeState::Pending => return false,
            }
        }
        // 非 Android 没有独立进程：保持原语义（桌面由关闭标志判定）。
        #[cfg(not(target_os = "android"))]
        return false;
    };
    let pid = guard[index].1;
    if pid == WEB_LOGIN_ABORT_SENTINEL {
        // R39-07：取消证明（无 PID 帧）：跳过判活，按目录清净与否续清。
        if guard[index].2 {
            return true;
        }
        if expired() {
            return false;
        }
        let cleaned = cleanup_web_login_dirs_with_deadline(session, deadline);
        if let Some(entry) = guard.get_mut(index) {
            entry.2 = cleaned;
        }
        return cleaned;
    }
    if pid <= 0 || process_alive(pid) {
        return false;
    }
    if guard[index].2 {
        return true;
    }
    // 进程已退出：宿主清理本会话目录（幂等；Activity 自己的清理失败也不残留）。
    if expired() {
        return false;
    }
    let cleaned = cleanup_web_login_dirs_with_deadline(session, deadline);
    if let Some(entry) = guard.get_mut(index) {
        entry.2 = cleaned;
    }
    cleaned
}

/// 消费退净记录（启动槽释放后调用，避免长期增长）。
pub fn clear_web_login_exited(session: &str) {
    clear_web_login_exited_with_deadline(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

/// 同上，但锁获取与产物清理收**绝对截止**（R37-10/R38-11）：统一走消费
/// 语义——清理**成功才**撤退净见证（失败/超时保留见证与可重试条目，下
/// 一轮续清）。
pub fn clear_web_login_exited_with_deadline(session: &str, deadline: std::time::Instant) {
    let _ = consume_web_login_exit_witness_with_deadline(session, deadline);
}

/// 消费退净见证（R38-11）：返回**清理是否完成**——true = 见证已撤下且提
/// 手产物清净（调用方可同时撤下登记并放槽）；false = 预算耗尽或清理失败
///（见证与可重试条目保留，下一轮续清）。已发布的终态仍可重读（不受影响）。
pub fn consume_web_login_exit_witness_with_deadline(
    session: &str,
    deadline: std::time::Instant,
) -> bool {
    let expired = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
    };
    if expired() {
        return false;
    }
    // R43-05：产物清理与领取收尾串行（收尾可能正要写 ack——不能一边删一边
    // 重建）；清理锁只包产物阶段。
    let Some(_cleanup) = bounded_lock(web_login_cleanup(), deadline) else {
        return false;
    };
    // 先试清理产物（锁与删除收截止）；**成功才**撤内存见证——失败保留
    //（调用方不得据此放槽，下一轮续清）。
    let Some(_lock) = acquire_handshake_lock_deadline(session, deadline) else {
        return false;
    };
    if expired() {
        return false;
    }
    if !remove_handshake_files_locked_with_deadline(session, deadline) {
        return false;
    }
    let Some(mut guard) = bounded_lock(web_login_finished(), deadline) else {
        // 取锁超时（R41-06）：见证保留，**不报成功**（调用方不得据此放槽）。
        return false;
    };
    // 取得锁后复查截止（R40-06）：过期不消费见证（保留，下一轮续清）。
    if expired() {
        return false;
    }
    guard.retain(|item| item.0 != session);
    true
}

#[cfg(target_os = "android")]
fn process_alive(pid: i32) -> bool {
    // 同 UID 进程仍可投递时必须等其实际退出。只有无权投递的旧 PID
    // 才需要向系统核对身份，避免把进程列表的短暂缺失当成真实退出。
    let result = unsafe { libc::kill(pid, 0) };
    let login_pid = if result == 0 {
        None
    } else {
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => return false,
            Some(libc::EPERM) => jni_bridge::web_login_pid(),
            _ => None,
        }
    };
    may_be_login_process(pid, login_pid)
}

/// 重启后旧 PID 可能属于当前宿主甚至其他 UID。查不到应用进程信息时
/// 保留原有阻塞，不能把 JNI 故障当成登录进程已退出。
#[cfg(any(target_os = "android", test))]
fn may_be_login_process(pid: i32, login_pid: Option<i32>) -> bool {
    pid != std::process::id() as i32 && login_pid.is_none_or(|current| pid == current)
}

#[cfg(not(target_os = "android"))]
fn process_alive(_pid: i32) -> bool {
    false
}

/// 删除本会话的 WebView 数据目录（与 Activity 的候选列表一致；幂等）。
/// 受**绝对截止**约束（R33-07）：固定睡眠按剩余时长截断，截止已过不再开启
/// 下一轮清理。
fn cleanup_web_login_dirs_with_deadline(session: &str, deadline: std::time::Instant) -> bool {
    let Some(context) = host_context() else {
        return false;
    };
    let Some(base) = context.files_dir.parent() else {
        return false;
    };
    let candidates = [
        base.join(format!("app_webview_weblogin-{session}")),
        base.join("app_webview").join(format!("weblogin-{session}")),
    ];
    for _ in 0..3 {
        // 每轮开始前复查截止（R34-08）：过期不开新一轮删除。
        if deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
        {
            return false;
        }
        for dir in &candidates {
            // 逐候选复查截止（R35-08）：第一条删除晚返回后，第二条不再启动。
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return false;
            }
            let _ = std::fs::remove_dir_all(dir);
        }
        // 只认 metadata 的 NotFound = 目录确认消失（R30-04）：`exists()` 把
        // 权限/IO 错误也当「不存在」，会让清扫误报清净。逐项验证前复查截止
        //（R37-09）：第一项晚返回 NotFound 后，第二项不再自动开始。
        let mut all_gone = true;
        for dir in &candidates {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return false;
            }
            let gone = match std::fs::metadata(dir) {
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
                Ok(_) => false,
            };
            if !gone {
                all_gone = false;
            }
        }
        if all_gone {
            // 声明清净前复查截止（R38-09）：最后一项 metadata 晚返回
            // NotFound 后不再越过截止报清净。
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return false;
            }
            return true;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(120).min(remaining));
    }
    false
}

/// 无预算调用方的便捷形态（同步路径）：给一个短的自然预算。当前无调用
/// 方（判活与重判都收截止），保留为协议便捷入口。
#[allow(dead_code)]
fn cleanup_web_login_dirs(session: &str) -> bool {
    cleanup_web_login_dirs_with_deadline(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

fn web_login_claimed() -> &'static Mutex<std::collections::HashSet<String>> {
    WEB_LOGIN_CLAIMED.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn web_login_active() -> &'static Mutex<std::collections::HashSet<String>> {
    WEB_LOGIN_ACTIVE.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// 登记一个可接收结果的登录会话（启动成功后调用）。
pub fn register_web_login_session(session: &str) -> anyhow::Result<()> {
    // 握手先于 Activity 启动写入（R24-01）：准备失败必须上抛，不能继续拉起
    // Activity（否则 Activity 只会看到缺失登记并静默退出）。
    prepare_web_login_handshake(session)?;
    if let Ok(mut guard) = web_login_active().lock() {
        guard.insert(session.to_string());
    }
    Ok(())
}

/// 取消会话：撤销接收资格并丢弃已收到的结果（迟到回调不再生效）。
pub fn revoke_web_login_session(session: &str) {
    revoke_web_login_session_with_deadline(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

/// 同上，但撤销动作收**绝对截止**（R37-10/R38-10）：锁等待有界（try 轮
/// 询按剩余时长截断），结果文件删除与窗口广播在**提交前**复查截止——过
/// 期只完成已开始的内存表撤销，磁盘与广播留待下一轮。
#[cfg_attr(not(target_os = "android"), allow(clippy::needless_return))]
pub fn revoke_web_login_session_with_deadline(session: &str, deadline: std::time::Instant) {
    let expired = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
    };
    // 撤销尚未完成领取的启动（R24-01）：跨进程锁内写 abort；已领取的会话
    // 保持 pid 状态，等真实进程退出。
    cancel_web_login_handshake_with_deadline(session, deadline);
    // 撤销只影响「接收结果」的资格；退净记录必须保留（R19-05：已结束的进程
    // 无法补发结束帧，擦掉会让槽位等待永远失败）。锁等待有界（R38-10）。
    if let Some(mut guard) = bounded_lock(web_login_active(), deadline) {
        guard.remove(session);
    }
    if let Some(mut guard) = bounded_lock(web_login_claimed(), deadline) {
        guard.remove(session);
    }
    if let Some(mut guard) = bounded_lock(web_login_results(), deadline) {
        guard.remove(session);
    }
    // 暂存一并撤下（R39-05）：取消后迟到的暂存终态不再可恢复。
    if let Some(mut guard) = bounded_lock(web_login_staged(), deadline) {
        guard.remove(session);
    }
    // R44-02：接收资格已撤销——**立即**关闭原生窗口（不依赖文件清理锁：
    // 锁等待失败/截止过期都不能吞掉用户可见的取消广播）。已完成初始化的
    // Activity 依赖按 session 路由的广播响应取消。
    #[cfg(target_os = "android")]
    cancel_web_login_window(session);
    if expired() {
        return;
    }
    // R43-05：文件阶段与领取收尾串行（表锁已释放；清理锁只包文件阶段）。
    let Some(_cleanup) = bounded_lock(web_login_cleanup(), deadline) else {
        return;
    };
    if expired() {
        return;
    }
    if let Some(path) = result_file_path(session) {
        // 成对删除逐项过截止门（R39-09）。
        if expired() {
            return;
        }
        let _ = std::fs::remove_file(&path);
        if expired() {
            return;
        }
        let _ = std::fs::remove_file(path.with_extension("result.tmp"));
    }
    // ack 不在这里删（R29-04）：领取方刚写下的确认可能被生产方的轮询观察
    // 到之前就被收口清掉，交接循环会白等满预算。ack 随退净清理
    //（clear_web_login_exited → remove_handshake_files）或下一次清扫删除。
}

fn web_login_results() -> &'static Mutex<std::collections::HashMap<String, String>> {
    WEB_LOGIN_RESULTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// 宿主暂存（R39-05/R40-04）：领取的终态在破坏性收尾（claimed 标记、来
/// 源清理、ack）**之前**先落到这里——外层限时丢弃接收端时，结果仍可由
/// 下一轮领取经暂存**副本**恢复，不会被判成「无结果」。取消/收口时撤下；
/// 恢复交付不撤——由宿主确认消费（`confirm_web_login_staged_consumed`）
/// 后才撤下。
fn web_login_staged() -> &'static Mutex<std::collections::HashMap<String, String>> {
    static WEB_LOGIN_STAGED: std::sync::OnceLock<Mutex<std::collections::HashMap<String, String>>> =
        std::sync::OnceLock::new();
    WEB_LOGIN_STAGED.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// 领取收尾与撤销/收口的**文件阶段**串行锁（R43-05）：内存表锁只负责状态
/// 变化；结果/临时文件删除与 ack 写入必须在这两者之间串行——否则收尾可能
/// 越过撤销把 ack 写回，或撤销删完产物后收尾又重建。
fn web_login_cleanup() -> &'static Mutex<()> {
    static WEB_LOGIN_CLEANUP: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    WEB_LOGIN_CLEANUP.get_or_init(|| Mutex::new(()))
}

/// 宿主确认消费暂存终态（R40-04）：登录存入 pending_result / 验证码完成
/// 终态迁移 / 明确取消后调用——撤下暂存条目（下次领取回到正常来源）。
pub fn confirm_web_login_staged_consumed(session: &str) {
    confirm_web_login_staged_consumed_with_deadline(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

/// 同上，但撤下收**绝对截止**（R41-06）：超时保留暂存（已保存终态的收口
/// 路径稍后续清——finish/revoke 会再撤）。
pub fn confirm_web_login_staged_consumed_with_deadline(
    session: &str,
    deadline: std::time::Instant,
) {
    if let Some(mut guard) = bounded_lock(web_login_staged(), deadline) {
        if deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
        {
            return;
        }
        guard.remove(session);
    }
}

/// 主进程广播接收器调用：登记一次登录结果（迟到/未知 session 只丢弃）。
#[cfg(target_os = "android")]
pub fn submit_web_login_result(json: &str) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return;
    };
    let Some(session) = value.get("session").and_then(|item| item.as_str()) else {
        return;
    };
    let state = value.get("state").and_then(|state| state.as_str());
    // 启动帧先登记 pid（R20-04）：没有结束帧的崩溃/回收也能被宿主观测并清理。
    if matches!(state, Some("started") | Some("exited")) {
        let pid = value
            .get("pid")
            .and_then(|item| item.as_i64())
            .unwrap_or(0)
            .clamp(0, i32::MAX as i64) as i32;
        record_web_login_finished(session, pid);
        return;
    }
    // 校验与写入同序持有两把锁（active → results）：取消（results 删除 + active 撤销）
    // 与迟到结果不会交错（§24.2）。
    if let Ok(active) = web_login_active().lock() {
        if !active.contains(session) {
            return; // 未登记/已取消：丢弃
        }
        if let Ok(claimed) = web_login_claimed().lock() {
            if claimed.contains(session) {
                return; // 已领取终态：第二个终态不进入结果表
            }
        }
        if let Ok(mut results) = web_login_results().lock() {
            results
                .entry(session.to_string())
                .or_insert_with(|| json.to_string());
        }
    }
}

/// 结果领取的三态（R27-05）：`Result` = 已领取；`Empty` = 确认无结果；
/// `Unavailable` = 暂时读失败（保留登记与结果文件，等下次重试，绝不能据此
/// 判死或撤销会话）。
pub enum WebLoginTake {
    Result(String),
    Empty,
    Unavailable,
}

/// 解密三态（R28-08）：`Plain` = 有效明文；`Invalid` = 确认无效（格式/认证/
/// 会话绑定不符，可销毁）；`Unavailable` = 暂时不可用（JNI/Keystore 本次
/// 失败，必须保留密文与登记等重试）。
enum DecryptOutcome {
    // Plain/Unavailable 只在 Android 目标被构造（:weblogin 专属通道）。
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    Plain(String),
    Invalid,
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    Unavailable,
}

/// 解密 :weblogin 进程落盘的终态（R27-02/R28-08）：Keystore AES-GCM 密文
/// （Base64(iv||ct)，SecureStore 同款），解密后核对会话绑定。
#[cfg(target_os = "android")]
fn decrypt_web_login_result(session: &str, cipher: &str) -> DecryptOutcome {
    match jni_bridge::secure_decrypt_strict(cipher) {
        // JNI/Keystore 调用本身失败：暂时不可用，保留密文。
        Err(_) => DecryptOutcome::Unavailable,
        // Java 侧确认解密失败（密文损坏/密钥失效）：无效，可销毁。
        Ok(None) => DecryptOutcome::Invalid,
        Ok(Some(plain)) => {
            if plain.is_empty() {
                return DecryptOutcome::Invalid;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&plain) else {
                return DecryptOutcome::Invalid;
            };
            if value.get("session").and_then(|item| item.as_str()) != Some(session) {
                return DecryptOutcome::Invalid;
            }
            DecryptOutcome::Plain(plain)
        }
    }
}

#[cfg(not(target_os = "android"))]
fn decrypt_web_login_result(session: &str, cipher: &str) -> DecryptOutcome {
    // 非 Android 没有 :weblogin 落盘通道；占位使文件兜底分支可编译。
    let _ = (session, cipher);
    DecryptOutcome::Invalid
}

/// 取走某 session 的结果（一次；**保留保存资格**，由宿主核验提交后收口）。
///
/// 普通入口给短自然预算（2s），与有界入口共用同一提交/收尾实现（R43-03：
/// 删除原先持锁期间自等待的第二份实现——暂存回放不再重入 claimed 锁）。
pub fn take_web_login_result(session: &str) -> WebLoginTake {
    take_web_login_result_impl(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
        true,
    )
}

/// 同上，但锁等待与破坏性领取收**绝对截止**（R38-10）：过期不做 claimed
/// 标记 / 结果文件删除 / ack 写入，已取到的内容放回内存表（可重读，下一
/// 轮再领取）；「已取消」分支的清理与「确认无效」分支的销毁同样过截止门。
pub fn take_web_login_result_with_deadline(
    session: &str,
    deadline: std::time::Instant,
) -> WebLoginTake {
    take_web_login_result_impl(session, deadline, true)
}

/// 验证码专用（R43-06）：只发布「暂存 + 已领取」并交付副本，**不做**结果
/// 文件删除与 ack——调用方须先在同一会话闸门内提交原 prompt，再经
/// `finish_web_login_claim_cleanup` 补收尾。超时/丢弃时暂存仍在，下一轮
/// 领取按副本回放并补收尾。
pub fn take_web_login_result_staged_only(session: &str) -> WebLoginTake {
    take_web_login_result_impl(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
        false,
    )
}

/// 同上，收**绝对截止**（验证码回收路径）。
pub fn take_web_login_result_staged_only_with_deadline(
    session: &str,
    deadline: std::time::Instant,
) -> WebLoginTake {
    take_web_login_result_impl(session, deadline, false)
}

/// 领取实现（R43-03/04/05）：`cleanup` 为 true 时返回前完成收尾（登录凭据
/// 无有效期窗口）；false 时只发布状态（验证码先提交原 prompt）。
///
/// 提交临界区（R43-05）：暂存与 claimed 在同一临界区发布——广播接收看到
/// claimed 即丢弃重发，撤销/收口不会与「只写了一半」的领取交错。
fn take_web_login_result_impl(
    session: &str,
    deadline: std::time::Instant,
    cleanup: bool,
) -> WebLoginTake {
    let expired = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
    };
    if expired() {
        return WebLoginTake::Unavailable;
    }
    // 领取临界区（R27-12/R41-03）：**active → claimed → staged** 锁序与
    // 广播接收/普通领取一致（不存在反向等待）；暂存写入与副本交付在持
    // active 的短临界区内复核资格（与撤销互斥）；文件读取与 JNI 解密在
    // 锁外完成，重取锁后复核资格并重读暂存/claimed 再决定提交。
    let mut active_guard = match bounded_lock(web_login_active(), deadline) {
        Some(guard) => guard,
        None => return WebLoginTake::Unavailable,
    };
    if !active_guard.contains(session) {
        // 已取消：迟到结果不再接受，暂存撤下（内存）；**产物删除交给撤销/
        // 退净路径**（R44-04：领取只观察与交付，不在早退分支删文件）。
        if expired() {
            return WebLoginTake::Unavailable;
        }
        drop(active_guard);
        if let Some(mut guard) = bounded_lock(web_login_staged(), deadline) {
            guard.remove(session);
        }
        return WebLoginTake::Empty;
    }
    let mut claimed = match bounded_lock(web_login_claimed(), deadline) {
        Some(guard) => guard,
        None => return WebLoginTake::Unavailable,
    };
    // 暂存优先（R39-05/R40-04）：上次「已暂存但接收端超时丢弃」的终态从
    // 这里以**副本**恢复——claimed 已置位也不能判 Empty（否则正确结果会
    // 被误判成无结果）；普通轮询与有界领取共用同一恢复逻辑。暂存条目由
    // 宿主确认消费后才撤下（恢复交付不撤）。
    let staged_peek = match bounded_lock(web_login_staged(), deadline) {
        Some(guard) => guard.get(session).cloned(),
        None => return WebLoginTake::Unavailable,
    };
    if let Some(staged) = staged_peek {
        // 回放同样走**幂等收尾**（R42-04/R43-03）：claimed 已在提交临界区
        // 发布，这里只可能在清理文件/ack（锁外执行，不再自等待表锁）。
        drop(claimed);
        drop(active_guard);
        if cleanup {
            finish_claim_tail(session, deadline);
        }
        return WebLoginTake::Result(staged);
    }
    if claimed.contains(session) {
        return WebLoginTake::Empty;
    }
    if expired() {
        return WebLoginTake::Unavailable;
    }
    // 来源读取（R40-04）：暂存写成之前**保留原来源**——内存表只窥视不摘
    // 除（暂存锁超时/截止越过时来源仍在，下一轮可重读）。
    let taken = match bounded_lock(web_login_results(), deadline) {
        Some(guard) => guard.get(session).cloned(),
        None => return WebLoginTake::Unavailable,
    };
    let prepared = match taken {
        Some(plain) => Some(plain),
        None => {
            // 文件读取与 JNI 解密在**锁外**完成（R41-03）：释放 active/
            // claimed 后重取，复核资格并重读暂存/claimed 再决定提交。
            drop(claimed);
            drop(active_guard);
            if expired() {
                return WebLoginTake::Unavailable;
            }
            // 锁外观察结果（R42-03/R43-04/R44-04）：命中 / 明确无效（版本
            // 复核也在**锁外**完成；领取路径不销毁产物）/ 缺失；读失败上抛。
            enum Observed {
                Plain(String),
                Invalid,
                Missing,
            }
            let observed = match result_file_path(session) {
                Some(path) => match std::fs::read_to_string(&path) {
                    Ok(cipher) => {
                        // 读到密文后先过截止门（R39-09）：到期不再进入 JNI
                        // 解密（保留密文，下一轮重试）。
                        if expired() {
                            return WebLoginTake::Unavailable;
                        }
                        match decrypt_web_login_result(session, &cipher) {
                            // 解密成功：接管内容（标记与清理放提交段）。
                            DecryptOutcome::Plain(plain) => Observed::Plain(plain),
                            // 确认无效（格式/认证/会话不符）：锁外复核版本
                            //（R44-04）；慢解密可能已耗尽预算——二次读取前
                            // 复查截止（R45-02），到期不再发起文件 I/O。
                            DecryptOutcome::Invalid => {
                                if expired() {
                                    return WebLoginTake::Unavailable;
                                }
                                match std::fs::read_to_string(&path) {
                                    Ok(current) if current == cipher => Observed::Invalid,
                                    Ok(_) => return WebLoginTake::Unavailable,
                                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                        Observed::Missing
                                    }
                                    Err(_) => return WebLoginTake::Unavailable,
                                }
                            }
                            // 暂时不可用（R28-08）：保留密文与登记，等下一轮。
                            DecryptOutcome::Unavailable => {
                                return WebLoginTake::Unavailable;
                            }
                        }
                    }
                    // 文件确实不存在：正常空轮询。
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Observed::Missing,
                    // 暂时读失败（R27-05）：保留结果文件，等下一轮重试领取。
                    Err(_) => return WebLoginTake::Unavailable,
                },
                None => Observed::Missing,
            };
            // 重取锁（同一锁序），复核资格与暂存/claimed（R41-03）。
            active_guard = match bounded_lock(web_login_active(), deadline) {
                Some(guard) => guard,
                None => return WebLoginTake::Unavailable,
            };
            if !active_guard.contains(session) {
                // 锁外期间被撤销：只撤内存暂存；产物删除交给撤销/退净路径
                //（R44-04：领取只观察与交付）。
                if expired() {
                    return WebLoginTake::Unavailable;
                }
                drop(active_guard);
                if let Some(mut guard) = bounded_lock(web_login_staged(), deadline) {
                    guard.remove(session);
                }
                return WebLoginTake::Empty;
            }
            claimed = match bounded_lock(web_login_claimed(), deadline) {
                Some(guard) => guard,
                None => return WebLoginTake::Unavailable,
            };
            let staged_now = match bounded_lock(web_login_staged(), deadline) {
                Some(guard) => guard.get(session).cloned(),
                None => return WebLoginTake::Unavailable,
            };
            if staged_now.is_some() {
                // 锁外期间另一领取者已提交但**尚未确认消费**（R44-01）：
                // 本轮不能判 Empty——启动回收会据此发布「无结果」并撤销暂
                // 存；按 Unavailable 保留登记，下一轮经首查回放暂存。
                return WebLoginTake::Unavailable;
            }
            if claimed.contains(session) {
                // 另一领取者已提交并确认消费（暂存已撤，R44-01）：重复领取。
                return WebLoginTake::Empty;
            }
            // R42-03：**重读内存来源**——锁外读取期间到达的广播终态优先交付
            //（文件缺失/无效不能盖过刚到达的结果）。
            let memory = match bounded_lock(web_login_results(), deadline) {
                Some(guard) => guard.get(session).cloned(),
                None => return WebLoginTake::Unavailable,
            };
            if expired() {
                return WebLoginTake::Unavailable;
            }
            match memory {
                Some(plain) => Some(plain),
                None => match observed {
                    Observed::Plain(plain) => Some(plain),
                    // 明确无效（R44-04）：领取不销毁产物（版本已在锁外复核）；
                    // 无效产物由撤销/已证实退出的退净路径清理。
                    Observed::Invalid => return WebLoginTake::Empty,
                    Observed::Missing => {
                        return WebLoginTake::Empty;
                    }
                },
            }
        }
    };
    let Some(result) = prepared else {
        return WebLoginTake::Empty;
    };
    // 破坏性领取前复查截止（R38-10/R40-08）：过期不暂存、不摘来源（可重
    // 读，下一轮重试）。
    if expired() {
        return WebLoginTake::Unavailable;
    }
    // 提交临界区（R39-05/R40-04/R43-05）：终态写入宿主暂存**与** claimed
    // 标记在同一临界区发布——广播接收据此立刻丢弃重发，撤销/收口也不会
    // 与半成品领取交错。暂存锁超时返回 Unavailable（来源未动）。
    match bounded_lock(web_login_staged(), deadline) {
        Some(mut guard) => guard.insert(session.to_string(), result.clone()),
        None => return WebLoginTake::Unavailable,
    };
    claimed.insert(session.to_string());
    drop(claimed);
    drop(active_guard);
    // 收尾在**锁外**执行（R43-03：慢 I/O 不再阻塞广播与普通领取；收尾与
    // 回放共用同一段，逐项过截止门，越过截止保留暂存，下一轮续做）。
    if cleanup {
        finish_claim_tail(session, deadline);
    }
    WebLoginTake::Result(result)
}

/// 暂存回放与首次提交共用的**幂等收尾**（R42-04/R43-03/R43-05）：摘内存
/// 来源 → ack →（与撤销/收口串行的）结果文件删除。逐项过截止门；越过截
/// 止保留暂存，下一轮回放续做。
///
/// 文件阶段先取清理串行锁，再复核会话仍是「活动且已领取」——撤销/收口
/// 已把会话撤下时直接跳过，绝不重建 claimed/ack（R43-05）；表锁只包住
/// 内存状态变化，文件 I/O 不占全局表锁。
fn finish_claim_tail(session: &str, deadline: std::time::Instant) {
    let expired = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
    };
    if let Some(mut guard) = bounded_lock(web_login_results(), deadline) {
        guard.remove(session);
    }
    if expired() {
        return;
    }
    // 文件阶段与撤销/收口串行（R43-05）：撤销先取同一把锁再删产物；收尾
    // 取到锁后复核会话仍活动且已领取——已撤销/已收口时不再写 ack。
    let Some(_cleanup) = bounded_lock(web_login_cleanup(), deadline) else {
        return;
    };
    if expired() {
        return;
    }
    let active = match bounded_lock(web_login_active(), deadline) {
        Some(guard) => guard.contains(session),
        None => return,
    };
    if !active {
        return;
    }
    let claimed = match bounded_lock(web_login_claimed(), deadline) {
        Some(guard) => guard.contains(session),
        None => return,
    };
    if !claimed {
        return;
    }
    if expired() {
        return;
    }
    // 交接确认（R28-03/R44-06）：暂存已发布，宿主已纳管终态——**先写 ack**
    // 让隔离进程立即结束等待（文件删除可能较慢；剩余步骤下一轮幂等续做）。
    if let Some(path) = ack_file_path(session) {
        let _ = std::fs::write(path, "ack\n");
    }
    if expired() {
        return;
    }
    if let Some(path) = result_file_path(session) {
        if expired() {
            return;
        }
        let _ = std::fs::remove_file(&path);
        if expired() {
            return;
        }
        let _ = std::fs::remove_file(path.with_extension("result.tmp"));
    }
}

/// 验证码路径的领取收尾（R43-06）：原 prompt 提交成功后调用，补做结果
/// 文件删除与 ack（幂等；会话已撤销/收口时自动跳过）。
pub fn finish_web_login_claim_cleanup(session: &str) {
    finish_claim_tail(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

/// 同上，收**绝对截止**。
pub fn finish_web_login_claim_cleanup_with_deadline(session: &str, deadline: std::time::Instant) {
    finish_claim_tail(session, deadline);
}

/// 宿主已消费终态（成功保存或明确失败）：撤销接收资格并丢弃残留结果。
/// **保留** exited 标记（R18-04）：槽位释放命令在终态之后才等退净见证，
/// 提前擦掉会让等待永远失败、槽位泄漏。
pub fn finish_web_login_session(session: &str) {
    finish_web_login_session_with_deadline(
        session,
        std::time::Instant::now() + std::time::Duration::from_secs(2),
    )
}

/// 同上，但锁等待与结果文件清理收**绝对截止**（R38-10）：过期只完成内存
/// 表撤销，文件删除留待下一轮（幂等）。
pub fn finish_web_login_session_with_deadline(session: &str, deadline: std::time::Instant) {
    let expired = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
    };
    if let Some(mut guard) = bounded_lock(web_login_active(), deadline) {
        guard.remove(session);
    }
    if let Some(mut guard) = bounded_lock(web_login_claimed(), deadline) {
        guard.remove(session);
    }
    if let Some(mut guard) = bounded_lock(web_login_results(), deadline) {
        guard.remove(session);
    }
    // 暂存一并撤下（R39-05）：宿主已消费终态。
    if let Some(mut guard) = bounded_lock(web_login_staged(), deadline) {
        guard.remove(session);
    }
    if expired() {
        return;
    }
    // R43-05：文件阶段与领取收尾串行（表锁已释放；清理锁只包文件阶段）。
    let Some(_cleanup) = bounded_lock(web_login_cleanup(), deadline) else {
        return;
    };
    if expired() {
        return;
    }
    if let Some(path) = result_file_path(session) {
        // 成对删除逐项过截止门（R39-09）。
        if expired() {
            return;
        }
        let _ = std::fs::remove_file(&path);
        if expired() {
            return;
        }
        let _ = std::fs::remove_file(path.with_extension("result.tmp"));
    }
    // ack 同 R29-04：留待退净清理/清扫删除。
}

/// 启动失败/放弃：撤销接收资格并清掉握手产物（R23-02）。
#[cfg(target_os = "android")]
fn abandon_web_login_session(session: &str) {
    revoke_web_login_session(session);
    remove_handshake_files(session);
}

/// 冷启动清扫已执行的进程级标记（R28-02）：主 Activity 每次重建都会再次
/// 调用 nativeInit——活动会话的产物绝不能被重复清扫。
static WEB_LOGIN_SWEEP_DONE: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// 冷启动清扫（R27-02/R28-02）：**进程内一次**。每个会话在握手锁内按状态
/// 判定：旧隔离进程仍活着 → 保留全部产物与退净见证（新宿主的回收流程在
/// 其退净后接管）；已领取且进程已退出 → 清目录与产物；已取消/未领取 →
/// 撤销并清理；握手锁不可用 → 跳过该会话（宁残留，不误删）。全局锁文件
/// 保留。只认本功能命名，避免误伤。
/// 首次清扫的**进程内串行锁**（R32-01）：复查/枚举/发布/置位在同一临界区
/// 完成——两个启动入口并发补扫时，后到者看到完成标记即直接返回，不可能
/// 在前一个补扫的枚举间隙发布「新启动的会话」进外来清单。
fn first_sweep_lock() -> &'static Mutex<()> {
    static FIRST_SWEEP_LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    FIRST_SWEEP_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn sweep_web_login_artifacts() -> anyhow::Result<()> {
    sweep_web_login_artifacts_with_deadline(
        std::time::Instant::now() + std::time::Duration::from_secs(4),
    )
}

/// 同上，但串行锁等待、枚举与发布共用**绝对截止**（R34-08）：命令触发的
/// 补扫把入口截止传下来——排队/迟启动的任务不再重新计时；截止后不发布
/// 不置位（状态留待下一轮）。
pub fn sweep_web_login_artifacts_with_deadline(deadline: std::time::Instant) -> anyhow::Result<()> {
    // 串行锁等待按剩余时间截断（R34-08）；损坏按可重试失败（状态未知）。
    let _sweep = loop {
        match first_sweep_lock().try_lock() {
            Ok(guard) => break guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                if deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
                {
                    return Err(anyhow::anyhow!("登录窗口状态扫描锁不可用，请稍后重试"));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                break poisoned.into_inner();
            }
        }
    };
    if WEB_LOGIN_SWEEP_DONE.get().is_some() {
        return Ok(());
    }
    // 拿到串行锁后先复查截止（R35-08）：过期不进入目录扫描。
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return Err(anyhow::anyhow!("登录窗口状态扫描截止已过，请稍后重试"));
    }
    // 无宿主上下文 = 状态完全未知（R31-01）：返回可重试错误，不置完成标记。
    let Some(context) = host_context() else {
        return Err(anyhow::anyhow!("宿主目录不可用，登录窗口状态未知"));
    };
    // 扫描失败**不置**完成标记（R30-03/R31-01）：启动入口会在占槽前重试；
    // 重试仍失败则以可重试错误拒绝开窗（无法证明没有旧进程时 fail-closed）。
    let entries = std::fs::read_dir(&context.files_dir)
        .map_err(|error| anyhow::anyhow!("登录目录扫描失败: {error}"))?;
    // 先收集**完整**清单（R31-01）：迭代中途的 I/O 错误一并传播，绝不静默
    // 跳过。
    let mut sessions: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| anyhow::anyhow!("登录目录枚举失败: {error}"))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("weblogin-") else {
            continue;
        };
        // 全局锁文件永不删除；无点号的杂项不碰。
        if rest == "handshake.lock" || !rest.contains('.') {
            continue;
        }
        let suffix = rest.rsplit('.').next().unwrap_or_default();
        if !matches!(suffix, "handshake" | "abort" | "result" | "tmp" | "ack") {
            continue;
        }
        // 会话名不含点（lg-<millis>-<u32> / captcha-<pid>-<stamp>）。
        let session = rest.split('.').next().unwrap_or_default().to_string();
        if session.is_empty() || sessions.contains(&session) {
            continue;
        }
        sessions.push(session);
    }
    // 发布前复查截止（R34-08）：过期不发布不置位（状态留待下一轮）。
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return Err(anyhow::anyhow!("登录窗口状态扫描截止已过，请稍后重试"));
    }
    // 发布到外来清单（R32-01/R33-10/R35-08/R38-08）：清单锁等待受截止约束
    //（try 轮询，睡眠按剩余时长截断）——锁不可用（含损坏/等待过期）一律
    // 返回可重试错误、不置完成标记；合并结果先落局部、**提交前**复查截止，
    // 提交与完成位在同一临界区发布（合并越过截止 = 清单不变、完成位不置位，
    // 不再有「清单已变而完成位未设置」的中间态）。
    let published = loop {
        // 每次尝试前复查截止（R36-07）：过期不再参与锁竞争。
        if deadline
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
        {
            break false;
        }
        match foreign_pending().try_lock() {
            Ok(mut guard) => {
                // 拿到锁后复查截止（R36-07/R37-08）：过期放弃整批发布。
                if deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
                {
                    break false;
                }
                // 合并结果先落到局部（R38-08）：合并期间越过截止就不动共
                // 享清单——提交前复查同一截止。
                let mut merged = guard.clone();
                for session in &sessions {
                    if !merged.contains(session) {
                        merged.push(session.clone());
                    }
                }
                if deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
                {
                    break false;
                }
                // 提交与完成位在同一临界区发布（R38-08）。
                *guard = merged;
                let _ = WEB_LOGIN_SWEEP_DONE.set(());
                break true;
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(10).min(remaining));
            }
            Err(std::sync::TryLockError::Poisoned(_)) => break false,
        }
    };
    if !published {
        return Err(anyhow::anyhow!("登录窗口状态清单不可用，请稍后重试"));
    }
    // 判定不在初扫做（R31-07）：初扫只枚举+登记；重判由启动路径在预算内
    // 进行（文件操作不占主 Activity 线程）。
    Ok(())
}

/// 冷启动发现的旧会话登记表（R30-03）：清扫把磁盘上的旧会话放进来，启动
/// 入口的阻塞等待就地重判，清净/无需阻塞才移除。
fn foreign_pending() -> &'static Mutex<Vec<String>> {
    static FOREIGN_PENDING: std::sync::OnceLock<Mutex<Vec<String>>> = std::sync::OnceLock::new();
    FOREIGN_PENDING.get_or_init(|| Mutex::new(Vec::new()))
}

/// 初扫只发布一次，之后外来清单只减不增。未完成或正在发布时仍走有界回收。
pub fn web_login_sweep_clear() -> bool {
    WEB_LOGIN_SWEEP_DONE.get().is_some()
        && foreign_pending()
            .try_lock()
            .is_ok_and(|pending| pending.is_empty())
}

/// 旧宿主可能写完撤销标记却来不及发广播；已注册接收器的窗口不会再读取该标记。
/// 仍有存活 PID 时允许重发，同时避免每次 100ms 轮询都发广播。
#[cfg(any(target_os = "android", test))]
fn foreign_abort_due(marker: &std::path::Path, now: std::time::SystemTime) -> bool {
    std::fs::metadata(marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|written| now.duration_since(written).ok())
        .is_none_or(|age| age >= std::time::Duration::from_secs(1))
}

/// 外来旧会话的就地重判（R30-03/R30-04）：持握手锁读**一次**内容并分类处置。
/// 返回 true = 仍阻塞（存活进程/不可判定/清理失败）；false = 已清净或无需
/// 阻塞（登记可移除）。取锁与各分支的磁盘操作共用**绝对截止**（R31-07/
/// R33-07）：过期后不再开启新一轮清理/写入/消费登记。
#[cfg(target_os = "android")]
fn judge_foreign_session_with_deadline(session: &str, deadline: std::time::Instant) -> bool {
    // 登录和验证码共用接收表，当前宿主已登记的会话只能由本地流程收口。
    if bounded_lock(web_login_active(), deadline).is_none_or(|active| active.contains(session)) {
        return true;
    }
    let Some(_lock) = acquire_handshake_lock_deadline(session, deadline) else {
        // 取锁超时/领取撤销在途：保守阻塞（可能有活的 Activity）。
        return true;
    };
    // 取锁成功后、读取前复查截止（R37-09）。
    if deadline
        .saturating_duration_since(std::time::Instant::now())
        .is_zero()
    {
        return true;
    }
    let Some(path) = handshake_path(session) else {
        return true; // 宿主目录不可用：保守阻塞
    };
    // 只读一次，按**单帧**分类（R31-02）：与现行领取/判活/取消同一格式；
    // 混合内容/半截/非法 PID（含 0 与负值）一律 Unknown，绝不覆盖、不查杀。
    enum Content {
        Claimed(i32),
        Aborted,
        Prepared,
        Missing,
        Unknown,
    }
    let content = match std::fs::read_to_string(&path) {
        Ok(text) => match parse_handshake_frame(&text) {
            HandshakeFrame::Claimed(pid) => Content::Claimed(pid),
            HandshakeFrame::Aborted => Content::Aborted,
            HandshakeFrame::Prepared => Content::Prepared,
            // 混合/半截/非法 PID（含 0 与负值，R31-02）：不可判定。
            HandshakeFrame::Unknown => Content::Unknown,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Content::Missing,
        Err(_) => Content::Unknown,
    };
    match content {
        // 活进程：保留产物，登记 pid 供判活，阻塞。截止已过不再消费登记
        //（R33-07：退净见证写入也算登记消费）。
        Content::Claimed(pid) if process_alive(pid) => {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return true;
            }
            record_web_login_finished(session, pid);
            // 旧宿主已消失，旧 Activity 仍可能等待用户输入十分钟。按旧会话
            // 通知退出，注册广播前的窗口则通过 abort 文件观察取消。仍须等
            // PID 真正退出后才能清目录，不能用「已发送取消」代替退出确认。
            if let Some(marker) = abort_marker_path(session) {
                if foreign_abort_due(&marker, std::time::SystemTime::now())
                    && std::time::Instant::now() < deadline
                {
                    let _ = std::fs::write(marker, "abort=1\n");
                    drop(_lock);
                    if std::time::Instant::now() < deadline {
                        cancel_web_login_window(session);
                    }
                }
            }
            true
        }
        // 已退出：目录清理**成功**才删产物；失败继续阻塞（重试）。截止已过
        // 不再开启新一轮清理（R32-07/R33-07）。
        Content::Claimed(_) => {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return true;
            }
            if !cleanup_web_login_dirs_with_deadline(session, deadline) {
                return true;
            }
            // 清理成功后复查截止（R34-08）：过期不再删握手产物（可重试）。
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return true;
            }
            // 握手产物删除也受截止约束（R35-08）：未全部删完 = 未清净。
            if !remove_handshake_files_locked_with_deadline(session, deadline) {
                return true;
            }
            false
        }
        // 已取消：产物可清（截止已过不再动磁盘，R33-07/R35-08）。
        Content::Aborted => {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return true;
            }
            if !remove_handshake_files_locked_with_deadline(session, deadline) {
                return true;
            }
            false
        }
        // 确认 prepared（无 pid/aborted 混入）：锁内补做撤销（R30-04），写
        // **成功**才清产物；本进程尚未开始任何登录，不存在误杀活动会话。
        // 截止已过不再动磁盘（R33-07）。
        Content::Prepared => {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return true;
            }
            // 原子写也收截止（R35-08）：写入后过期不替换（保持原子性）。
            if write_state_atomic_with_deadline(&path, &format!("{HANDSHAKE_ABORTED}\n"), deadline)
                .is_ok()
            {
                if !remove_handshake_files_locked_with_deadline(session, deadline) {
                    return true;
                }
                false
            } else {
                true
            }
        }
        // 缺失握手（R36-08/R37-01）：可能是上次清理中断留下的残余（
        // .abort/.result/.ack 还在）——锁内按同一协议**续清**；清理函数
        // 返回「已清净」，阻塞判定取**反**（清净 → 可移除；删不净/过期
        // → 继续阻塞）。
        Content::Missing => {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return true;
            }
            let cleaned = remove_handshake_files_locked_with_deadline(session, deadline);
            !cleaned
        }
        // 混合/半截/读取错误：不可判定，保留全部产物并阻塞（R30-04）。
        Content::Unknown => true,
    }
}

/// 新宿主侧的「外来旧会话」阻塞清单（R29-02）：清扫发现仍存活的旧
/// `:weblogin` 进程时把它登记进进程级 witness 表；启动入口在占槽前必须等
/// 这些会话退净——旧 singleTask 实例会把新 Intent 投递给旧实例（领取只在
/// onCreate），新握手永远等不到 PID。只统计**存活 pid** 的登记。
pub fn foreign_web_login_blockers() -> anyhow::Result<Vec<String>> {
    foreign_web_login_blockers_with_budget(std::time::Duration::from_secs(4))
}

/// 同上，但整体受**截止预算**约束（R31-07/R33-07）：每条的锁等待按剩余时间
/// 截断，预算耗尽时未判定的条目保留在清单里并计入返回值（调用方按可重试
/// 处理）。清单读取失败**显式传播**（R33-10）：吞掉会变「没有外来阻塞」，
/// 启动入口会放行本不该放行的窗口。
pub fn foreign_web_login_blockers_with_budget(
    budget: std::time::Duration,
) -> anyhow::Result<Vec<String>> {
    foreign_web_login_blockers_with_deadline(std::time::Instant::now() + budget)
}

/// 整体受**绝对截止**约束（R33-07）：排队/迟启动的阻塞任务统一按调用方入口
/// 的截止判定，不再各自重新计时。
pub fn foreign_web_login_blockers_with_deadline(
    deadline: std::time::Instant,
) -> anyhow::Result<Vec<String>> {
    #[cfg(target_os = "android")]
    {
        // 清单克隆受**入口**截止约束（R37-08）：每次尝试前与取得后复查；
        // 过期/损坏返回可重试错误（绝不静默当「没有外来阻塞」）。
        let pending: Vec<String> = loop {
            if deadline
                .saturating_duration_since(std::time::Instant::now())
                .is_zero()
            {
                return Err(anyhow::anyhow!("登录窗口状态清单不可用，请稍后重试"));
            }
            match foreign_pending().try_lock() {
                Ok(guard) => {
                    if deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .is_zero()
                    {
                        return Err(anyhow::anyhow!("登录窗口状态清单不可用，请稍后重试"));
                    }
                    break guard.clone();
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(anyhow::anyhow!("登录窗口状态清单不可用，请稍后重试"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5).min(remaining));
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return Err(anyhow::anyhow!("登录窗口状态清单不可用，请稍后重试"));
                }
            }
        };
        let mut blocked = Vec::new();
        for session in pending {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                blocked.push(session);
                continue;
            }
            if judge_foreign_session_with_deadline(&session, deadline) {
                blocked.push(session);
            } else {
                // 消费登记同样传播取锁失败（R34-09）：吞掉会变「没有外来阻
                // 塞」，命令可能在截止前放行。拿到锁后按同一截止复查，过期
                // 不消费（计入阻塞，可重试）。
                // 消费登记同样受截止约束（R36-07）：try 轮询。
                let mut guard = loop {
                    match foreign_pending().try_lock() {
                        Ok(guard) => break guard,
                        Err(std::sync::TryLockError::WouldBlock) => {
                            let remaining =
                                deadline.saturating_duration_since(std::time::Instant::now());
                            if remaining.is_zero() {
                                return Err(anyhow::anyhow!("登录窗口状态清单不可用，请稍后重试"));
                            }
                            std::thread::sleep(std::time::Duration::from_millis(5).min(remaining));
                        }
                        Err(std::sync::TryLockError::Poisoned(_)) => {
                            return Err(anyhow::anyhow!("登录窗口状态清单不可用，请稍后重试"));
                        }
                    }
                };
                if deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
                {
                    blocked.push(session);
                    continue;
                }
                guard.retain(|item| item != &session);
            }
        }
        Ok(blocked)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = deadline;
        Ok(Vec::new())
    }
}

/// 会话是否仍有资格保存结果（取消后为 false）。
pub fn session_still_active(session: &str) -> bool {
    web_login_active()
        .lock()
        .map(|guard| guard.contains(session))
        .unwrap_or(false)
}

/// 通知原生窗口关闭（取消/撤销时）。
#[cfg(target_os = "android")]
pub fn cancel_web_login_window(session: &str) {
    if let Some(vm) = jni_bridge::JAVA_VM.get() {
        if let Ok(mut env) = vm.attach_current_thread() {
            if let Ok(class) = jni_bridge::native_bridge_class(&mut env) {
                if let Ok(j_session) = env.new_string(session) {
                    let _ = env.call_static_method(
                        class,
                        "cancelWebLogin",
                        "(Ljava/lang/String;)V",
                        &[jni::objects::JValue::Object(&jni::objects::JObject::from(
                            j_session,
                        ))],
                    );
                }
            }
        }
    }
}

/// 启动阶段的放弃守卫（R23-02）：提前注册的会话在任一失败 `?` 上都要撤销，
/// 不能把「未领取」的登记留给别人清理。
#[cfg(target_os = "android")]
struct LoginStartGuard<'a> {
    session: &'a str,
    armed: bool,
}

#[cfg(target_os = "android")]
impl Drop for LoginStartGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            abandon_web_login_session(self.session);
        }
    }
}

/// 启动 `:weblogin` 独立进程登录窗口；返回 session id。
#[cfg(target_os = "android")]
pub fn start_web_login(
    vendor: &str,
    url: &str,
    // 提取/轮询门的目标 origin 与「回站」目标（2026-12-09 mimo：起始 URL 可以
    // 是 passport 域，Activity 的 originHost 不能从起始 URL 推导）。
    origin: &str,
    home: &str,
    spec: &rclaw_llm::web::login::LoginSpec,
) -> anyhow::Result<String> {
    use jni::objects::{JObject, JValue};
    let session = format!(
        "wl-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    );
    // 登记与握手必须先于 startActivity（R23-02/R24-01）：先装放弃守卫再准备，
    // 任一后续失败都会撤销登记并清掉握手产物；准备失败时**不拉起** Activity。
    let mut start_guard = LoginStartGuard {
        session: &session,
        armed: true,
    };
    register_web_login_session(&session)?;
    let vm = jni_bridge::JAVA_VM
        .get()
        .ok_or_else(|| anyhow::anyhow!("JavaVM 尚未初始化"))?;
    let mut env = vm
        .attach_current_thread()
        .context("附加登录线程到 JavaVM 失败")?;
    let class = jni_bridge::native_bridge_class(&mut env)
        .map_err(|error| anyhow!("获取 NativeBridge 类失败: {error}"))?;
    let j_session = env.new_string(&session)?;
    let j_vendor = env.new_string(vendor)?;
    let j_url = env.new_string(url)?;
    let j_origin = env.new_string(origin)?;
    let j_home = env.new_string(home)?;
    let j_complete = env.new_string(spec.complete_js)?;
    let j_extract = env.new_string(spec.extract_js)?;
    // 只有 LoginSpec 声明的 cookie 名允许回传（A07）。
    let j_cookies = env.new_string(spec.cookies.join(","))?;
    // 逐端点 cookie URL：Activity 只读这些端点会携带的 cookie（A07）。
    let j_cookie_urls = env.new_string(spec.cookie_urls.join(","))?;
    // Cookie 型厂商：Activity 不按名单过滤（capture 该端点全部 cookie）。
    let j_cookies_all = env.new_string(if spec.cookies_all { "1" } else { "" })?;
    let value = env
        .call_static_method(
            class,
            "startWebLogin",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
            &[
                JValue::Object(&JObject::from(j_session)),
                JValue::Object(&JObject::from(j_vendor)),
                JValue::Object(&JObject::from(j_url)),
                JValue::Object(&JObject::from(j_origin)),
                JValue::Object(&JObject::from(j_home)),
                JValue::Object(&JObject::from(j_complete)),
                JValue::Object(&JObject::from(j_extract)),
                JValue::Object(&JObject::from(j_cookies)),
                JValue::Object(&JObject::from(j_cookie_urls)),
                JValue::Object(&JObject::from(j_cookies_all)),
            ],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            anyhow!("调用 startWebLogin 失败: {error}")
        })?;
    let object = value.l()?;
    let text = jni_bridge::jstring_to_string(&mut env, object)?;
    if text.starts_with("ok") {
        start_guard.armed = false;
        drop(start_guard);
        Ok(session)
    } else {
        Err(anyhow!("启动登录窗口失败: {text}"))
    }
}

/// 启动 `:weblogin` 独立进程的 Z.ai 运行时验证窗口；返回 session id。
#[cfg(target_os = "android")]
pub fn start_web_captcha(prompt_id: &str, page: &str) -> anyhow::Result<String> {
    use jni::objects::{JObject, JValue};
    let session = format!(
        "cap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    );
    // 同登录：登记/握手先于 startActivity（R23-02/R24-01）。
    let mut start_guard = LoginStartGuard {
        session: &session,
        armed: true,
    };
    register_web_login_session(&session)?;
    let vm = jni_bridge::JAVA_VM
        .get()
        .ok_or_else(|| anyhow::anyhow!("JavaVM 尚未初始化"))?;
    let mut env = vm
        .attach_current_thread()
        .context("附加验证线程到 JavaVM 失败")?;
    let class = jni_bridge::native_bridge_class(&mut env)
        .map_err(|error| anyhow!("获取 NativeBridge 类失败: {error}"))?;
    let j_session = env.new_string(&session)?;
    let j_prompt = env.new_string(prompt_id)?;
    let j_page = env.new_string(page)?;
    let value = env
        .call_static_method(
            class,
            "startWebCaptcha",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
            &[
                JValue::Object(&JObject::from(j_session)),
                JValue::Object(&JObject::from(j_prompt)),
                JValue::Object(&JObject::from(j_page)),
            ],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            anyhow!("调用 startWebCaptcha 失败: {error}")
        })?;
    let object = value.l()?;
    let text = jni_bridge::jstring_to_string(&mut env, object)?;
    if text.starts_with("ok") {
        start_guard.armed = false;
        drop(start_guard);
        Ok(session)
    } else {
        Err(anyhow!("启动验证窗口失败: {text}"))
    }
}

/// Android Keystore 支持的凭据加密（`CredentialCipher` 实现，注入 rclaw-llm）。
#[cfg(target_os = "android")]
pub struct KeystoreCipher;

#[cfg(target_os = "android")]
impl rclaw_llm::web::store::CredentialCipher for KeystoreCipher {
    fn encrypt(&self, plaintext: &[u8]) -> rclaw_llm::Result<Vec<u8>> {
        let text = std::str::from_utf8(plaintext)
            .map_err(|_| rclaw_llm::LlmError::Config("凭据不是 UTF-8".to_string()))?;
        let encoded = jni_bridge::secure_encrypt(text)
            .map_err(|error| rclaw_llm::LlmError::Config(format!("Keystore 加密失败: {error}")))?;
        if encoded.is_empty() {
            return Err(rclaw_llm::LlmError::Config(
                "Keystore 加密失败（密钥不可用）".to_string(),
            ));
        }
        Ok(encoded.into_bytes())
    }

    fn decrypt(&self, ciphertext: &[u8]) -> rclaw_llm::Result<Vec<u8>> {
        let text = std::str::from_utf8(ciphertext)
            .map_err(|_| rclaw_llm::LlmError::Config("凭据密文损坏".to_string()))?;
        let plain = jni_bridge::secure_decrypt(text)
            .map_err(|error| rclaw_llm::LlmError::Config(format!("Keystore 解密失败: {error}")))?;
        if plain.is_empty() {
            return Err(rclaw_llm::LlmError::Config(
                "凭据无法解密（密钥已失效，请重新登录）".to_string(),
            ));
        }
        Ok(plain.into_bytes())
    }
}

/// 在 nativeInit/nativeStart 早期调用：让 `platform_store` 用 Keystore 落盘。
#[cfg(target_os = "android")]
pub fn install_web_credential_cipher() {
    // 装配时做一次加解密往返探测：Keystore 不可用（密钥损坏/设备策略）时不注入，
    // 让 platform_store 报 unavailable，UI 在登录前就知道不可用（§21.3）。
    use rclaw_llm::web::store::CredentialCipher as _;
    let cipher = KeystoreCipher;
    let Ok(encrypted) = cipher.encrypt(b"rclaw-probe") else {
        return;
    };
    match cipher.decrypt(&encrypted) {
        Ok(plain) if plain == b"rclaw-probe" => {
            rclaw_llm::web::store::install_platform_cipher(std::sync::Arc::new(cipher));
        }
        _ => {}
    }
}

pub fn record_host_context(files_dir: PathBuf, config_json: String) {
    *HOST_CONTEXT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(AndroidHostContext {
        files_dir,
        config_json,
    });
}

pub fn host_context() -> Option<AndroidHostContext> {
    HOST_CONTEXT
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

static GBRAIN_ENV_ORIGINALS: OnceLock<Mutex<HashMap<String, Option<OsString>>>> = OnceLock::new();

pub(crate) struct GBrainEnvGuardForProcess;
impl Drop for GBrainEnvGuardForProcess {
    fn drop(&mut self) {
        let _ = replace_gbrain_env(&HashMap::new());
    }
}

/// 宿主是否健康：V2 共享运行时心跳新鲜即活；装配在途按宽限期判活。
pub fn is_healthy() -> bool {
    if V2_RUNTIME_HEALTHY.load(Ordering::Relaxed) {
        let now_ms = unix_time_millis();
        let last_ms = V2_LAST_HEARTBEAT_MS.load(Ordering::Relaxed);
        return heartbeat_is_fresh(now_ms, last_ms);
    }
    // 装配在途（V2 尚未置位）：进程活着、装配进行中，判活；超过宽限期仍
    // 未完成按故障放行给看门狗恢复。
    if ASSEMBLY_IN_FLIGHT.load(Ordering::Relaxed) {
        let started = ASSEMBLY_STARTED_AT_MS.load(Ordering::Relaxed);
        if started != 0 && unix_time_millis().saturating_sub(started) <= ASSEMBLY_GRACE_MS {
            return true;
        }
    }
    false
}

/// 心跳 / 装配计时用的单调毫秒计数（进程内起点，恒 ≥ 1，0 保留为「未置位」）。
/// 不能用墙钟：安卓开机后 NTP 校时、用户改时间都会让 `SystemTime` 跳变，看门狗
/// 单次探到「心跳过期 / 时间倒退」就直接杀进程重启，一次校时就是一次无故重启。
fn unix_time_millis() -> u64 {
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(std::time::Instant::now);
    origin.elapsed().as_millis().min(u64::MAX as u128 - 1) as u64 + 1
}

fn heartbeat_is_fresh(now_ms: u64, last_ms: u64) -> bool {
    last_ms != 0 && now_ms >= last_ms && now_ms - last_ms <= RUNTIME_HEARTBEAT_STALE_AFTER_MS
}

/// 解析启动 TOML 并做启动期配置改写（与桌面 `load_from_dir_for_startup` 共用
/// `prepare_config_startup_writes`）：Windows 路径字面量归一化、物理删除已退役
/// 的遗留配置节、补默认 DeepSeek 配置、修复 provider 条目的隐式兜底——内存改写
/// 的同时写回 `files_dir/rclaw.toml`（AppConfig.toJson 从该文件读全文传给 Rust，
/// 文件是唯一真源；toml_edit 保真，注释与格式不动）。写回失败只落 boot 日志，
/// 本次仍按改写结果加载，下次启动再试。deny_unknown_fields 会把遗留键当
/// 「拼错的键」拒绝（实例：v2.8.0 删除 [web_browser]，v2.7.x 配置在其上
/// 启动即「解析 rclaw.toml 失败」），所以解析前必须剥离。
fn from_toml_purging_legacy(
    toml: &str,
    files_dir: &Path,
    mut file_authoritative: bool,
) -> Result<RClawConfig> {
    let path = files_dir.join("rclaw.toml");
    let mut text = toml.to_string();
    // CAS 冲突说明文件在读取后被改过：重新读取并用最终快照构建运行态。
    for _ in 0..3 {
        // 与桌面 load_from_dir 共用同一改写规则（归一化 Windows 路径字面量 → 剥离
        // 遗留节 → 补默认 DeepSeek 配置），合并为一次 CAS 写回。顺序上先按改写后的
        // 文本完成解析校验、再写盘：改写结果不合法时保持文件原样。
        let (final_text, changed) = rclaw_cli::config::prepare_config_startup_writes(&text);
        let config = RClawConfig::from_toml(&final_text)?;
        // 与桌面同一语义校验（web_search 装配期校验）提前到写盘前：不合法时保持
        // 文件原样，不让迁移先改写、装配期才报错。
        config
            .web_search_runtime_config()
            .map_err(|error| anyhow!("web_search 配置非法: {error:#}"))?;
        if !changed.is_empty() {
            // 原子写 + CAS：rclaw.toml 是唯一真源（含 API key），截断窗口内被杀
            // 会让整份配置归零；写回失败只落 boot 日志，本次仍按改写结果加载。
            match rclaw_store::RclawToml::new(&path).write_text_expecting(&final_text, Some(&text))
            {
                Ok(()) => log_boot(&format!(
                    "已从 rclaw.toml 物理移除已退役配置节并/或补齐默认 DeepSeek 配置（含路径归一化写回）: {}",
                    changed.join(", ")
                )),
                Err(error) if rclaw_store::toml_file::is_cas_conflict(&error) => {
                    log_boot(&format!(
                        "rclaw.toml 在启动读取期间被修改，重新读取后重试: {error}"
                    ));
                    text = match std::fs::read_to_string(&path) {
                        Ok(text) if text.trim().is_empty() => {
                            if file_authoritative {
                                return Err(anyhow!("rclaw.toml 在启动读取期间被清空，装配中止"));
                            }
                            return Ok(config);
                        }
                        Ok(text) => {
                            // 重读到非空磁盘文件后，后续冲突必须按磁盘权威处理。
                            file_authoritative = true;
                            text
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            if file_authoritative {
                                return Err(anyhow!("rclaw.toml 在启动读取期间被删除，装配中止"));
                            }
                            return Ok(config);
                        }
                        Err(_) => {
                            return Err(anyhow!("重新读取 rclaw.toml 失败，装配中止"));
                        }
                    };
                    continue;
                }
                Err(error) => {
                    if file_authoritative {
                        // 写失败前先确认磁盘内容仍是我们读到的这份；若文件已变得
                        // 不可读/被改写，继续用旧文本装配会与重启分叉。
                        match std::fs::read_to_string(&path) {
                            Ok(current) if current == text => log_boot(&format!(
                                "rclaw.toml 启动改写失败: {error}（内容未变，按本次迁移结果加载）"
                            )),
                            _ => {
                                return Err(anyhow!(
                                    "rclaw.toml 在启动读取期间变得不可读或已被修改，装配中止"
                                ));
                            }
                        }
                    } else {
                        log_boot(&format!(
                            "rclaw.toml 启动改写失败: {error}（仅内嵌快照，按内存迁移结果加载）"
                        ));
                    }
                }
            }
        }
        return Ok(config);
    }
    Err(anyhow!(
        "rclaw.toml 在启动读取期间被反复修改，遗留节清理无法取得稳定快照"
    ))
}

/// Resolve the effective app-private agent directory without requiring an LLM key.
/// The APK file editor uses this before the runtime has necessarily started.
/// 读取权威配置文件：缺失 / 空白 → None；其它 I/O 错误直接失败（不能悄悄回退旧快照）。
///
/// 空白按「缺失」处理是有意的：启动参数里的 `toml_config` 是 Java 启动前一刻读**同一个
/// 文件**得到的（`AppConfig.toJson`，不是另行持久化的旧快照）。磁盘空白只可能是外部
/// 进程恰好在 Java 读完后截断了文件——此时按那份刚读到的内容继续、且绝不写回空白
/// 文件（`from_toml_purging_legacy` 以它为 CAS 基线，磁盘已变就放弃写入）。文件持续
/// 空白时 Java 读到的也是空白，装配会报「配置不能为空」，不会带着旧配置悄悄运行。
fn read_config_file(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => {
            log_boot("rclaw.toml 在磁盘上是空白（可能正被其它进程改写）：本次不读取；启动参数里的配置非空则按它继续，写回由 CAS 基线决定");
            Ok(None)
        }
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow!(
            "读取 {} 失败（{}），拒绝用旧快照继续",
            path.display(),
            error.kind()
        )),
    }
}

pub fn resolve_agent_root(config_json: &str) -> Result<PathBuf> {
    let launch: AndroidConfig = serde_json::from_str(config_json)
        .map_err(|error| anyhow!("解析 Android 配置 JSON 失败: {error}"))?;
    if launch.files_dir.trim().is_empty() {
        return Err(anyhow!("files_dir 不能为空"));
    }
    let files_dir = PathBuf::from(launch.files_dir.trim());
    if !is_android_absolute(&files_dir) {
        return Err(anyhow!("files_dir 必须是 Android 应用私有目录的绝对路径"));
    }
    let path = files_dir.join("rclaw.toml");
    let file_text = read_config_file(&path)?;
    let file_authoritative = file_text.is_some();
    let toml = match file_text {
        Some(text) => text,
        None => launch
            .toml_config
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| anyhow!("APK 完整 TOML 配置不能为空"))?
            .to_string(),
    };
    let config = from_toml_purging_legacy(&toml, &files_dir, file_authoritative)?;
    Ok(resolve_private_path(
        &files_dir,
        &files_dir,
        &config.agent.base_dir,
        &files_dir.join("rclaw"),
    ))
}

pub fn resolve_android_config(launch: AndroidConfig) -> Result<ResolvedAndroidConfig> {
    if launch.files_dir.trim().is_empty() {
        return Err(anyhow!("files_dir 不能为空"));
    }
    let files_dir = PathBuf::from(launch.files_dir.trim());
    if !is_android_absolute(&files_dir) {
        return Err(anyhow!("files_dir 必须是 Android 应用私有目录的绝对路径"));
    }

    // 文件是唯一真源：Java 在启动时读出的 toml_config 只是快照，读完之后文件
    // 可能已被保存/向导更新（模型、端点、轮换的 key）。Rust 装配时优先读取当前
    // 文件；只有文件不存在/为空时才回退到 Java 快照（兼容 GUI 早于服务装配的
    // nativeInit 最小上下文）。
    let path = PathBuf::from(files_dir.as_os_str()).join("rclaw.toml");
    let file_text = read_config_file(&path)?;
    let used_file = file_text.is_some();
    let toml_from_file = file_text.unwrap_or_default();
    let toml = if used_file {
        toml_from_file.as_str()
    } else {
        launch
            .toml_config
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "rclaw.toml 不可读且未提供内嵌配置（{}）：首次使用请完成配置向导",
                    path.display()
                )
            })?
    };
    let mut config = from_toml_purging_legacy(toml, &files_dir, used_file).map_err(|error| {
        // 真机取证（vivo logcat 被裁剪）：只落来源与长度；配置原文（含凭据）
        // 绝不能进 boot log。
        let boot = format!(
            "from_toml 失败: {error:#}
  toml_config 来源: {}
  长度: {} 字节
",
            if used_file {
                "filesDir/rclaw.toml（Rust 现读）"
            } else {
                "Java toml_config（文件缺失/为空）"
            },
            toml.len()
        );
        crate::log_boot(&boot);
        error
    })?;

    // 兜底目录必须与 GUI/Java 侧硬编码的工作区根（filesDir/agent）一致：
    // 双根会让媒体预览、上传、文件编辑各自指向不同的树。
    let default_base = files_dir.join("agent");
    let legacy_base = files_dir.join("rclaw");
    let base_dir = resolve_private_path(
        &files_dir,
        &files_dir,
        &config.agent.base_dir,
        &default_base,
    );
    config.agent.base_dir = base_dir.to_string_lossy().into_owned();
    // 存量迁移：旧版本兜底目录是 filesDir/rclaw——仅当本次解析结果就是默认
    // 根（未显式改 base_dir）且旧树存在、新树缺失时整体搬移（会话/审批表/
    // bot 定义/uploads），否则升级后老数据"消失"。显式配置指向旧路径的
    // 用户不受影响。
    if base_dir == default_base && legacy_base.is_dir() && default_base_known_only(&default_base) {
        // R17/R18 的安装见证曾提前把 agent/ 建出来（甚至只留下一个见证文件）：
        // 确认没有库/会话等用户状态后清掉空壳，再整体搬旧树（R19 P1-03）。
        if default_base.exists() {
            // 只有半写/损坏的见证（例如 .tmp 未完成）不能把默认根当空壳：继续
            // 启动会在旧树旁初始化第二套状态（R22 P1-03），fail closed。真正的
            // 空目录没有需要举证的暂存内容，可安全移除后搬移（R23 P1-03）。
            if !default_base_has_valid_witness(&default_base)
                && !default_base_is_empty(&default_base)
            {
                anyhow::bail!(
                    "默认数据根只有未完成的安装见证（{}）；为避免与旧工作区并存两套 \
                     状态，已阻止启动。请确认该目录内容后重试",
                    default_base.display()
                );
            }
            // 只删**已核实的安装见证文件**，再 remove_dir 确认已空（R20 P1-03）：
            // 用户自己的同名目录/文件不能跟着 remove_dir_all 一起被删掉。
            // 清空失败 = 不能安全搬移：阻止启动，避免在默认根初始化第二套状态
            //（R21 P1-03）。
            clear_default_base_shell(&default_base).map_err(|error| {
                anyhow::anyhow!(
                    "默认数据根只含安装见证但仍无法清空（{error}）；为避免初始化第二套 \
                     状态，已阻止启动。请确认 {} 的内容后重试",
                    default_base.display()
                )
            })?;
        }
        std::fs::rename(&legacy_base, &default_base).map_err(|error| {
            anyhow::anyhow!(
                "旧工作区目录迁移失败（{error}）；已阻止在默认根初始化新状态。请确认 \
                 {} 与 {} 后重试，或显式配置 agent.base_dir",
                legacy_base.display(),
                default_base.display()
            )
        })?;
    }

    let default_logs = base_dir.join("logs");
    let log_dir = resolve_private_path(&files_dir, &base_dir, &config.log.dir, &default_logs);
    config.log.dir = log_dir.to_string_lossy().into_owned();
    config.log.file_name = safe_file_name(&config.log.file_name, "rclaw.log");

    // Validate the selected provider before the background host thread starts.
    config.build_provider_config()?;

    // Keep gbrain file upload rooted at the same private directory used by
    // RClaw files and skill outputs. An embedding host may still narrow this
    // with an explicit workspace_dir.
    let default_workspace = base_dir.clone();
    let workspace_dir = launch
        .workspace_dir
        .as_deref()
        .map(|path| resolve_private_path(&files_dir, &files_dir, path, &default_workspace))
        .unwrap_or(default_workspace);
    let bundled_skills_dir = launch
        .bundled_skills_dir
        .as_deref()
        .map(|path| {
            resolve_private_path(
                &files_dir,
                &files_dir,
                path,
                &files_dir.join("runtime/bundled-skills"),
            )
        })
        .unwrap_or_else(|| files_dir.join("runtime/bundled-skills"));
    let app_data_dir = files_dir
        .parent()
        .ok_or_else(|| anyhow!("files_dir 缺少 app 数据目录父级"))?;
    let default_skill_configs_dir = app_data_dir.join("no_backup/rclaw-skill-configs");
    let skill_configs_dir = launch
        .skill_configs_dir
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or(default_skill_configs_dir);
    if !is_android_absolute(&skill_configs_dir)
        || skill_configs_dir
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
        || !skill_configs_dir.starts_with(app_data_dir)
        || skill_configs_dir.starts_with(&files_dir)
        || skill_configs_dir == app_data_dir
    {
        return Err(anyhow!(
            "skill_configs_dir 必须位于 app 私有数据目录内且处于 files_dir 之外"
        ));
    }
    validate_skill_configs(&launch.skill_configs)?;
    validate_approved_skill_scripts(&launch.approved_skill_scripts)?;

    // 版本握手期望值：launch JSON（服务全量路径）优先，JNI 缓存（MainActivity setter，
    // 覆盖 GUI-minimal 路径）兜底。都缺时退化为旧语义（只等 marker 存在）——调用方
    // 会打 boot log 提示「可能与解包并发」，不静默。
    let bundled_skills_version = effective_bundled_skills_version(
        launch.bundled_skills_version.as_deref(),
        cached_bundled_skills_version().as_deref(),
    );
    if bundled_skills_version.is_none() {
        log_boot("未收到内置 skill 版本号，按旧语义等待 marker（可能与解包并发）");
    }

    // C2 首迁：把 launch JSON 里的 PackageManager 事实写进进程私有环境变量，
    // 供 rclaw-cli 的首迁门禁核对（R19 P1-03）。缺失时清掉，避免沿用旧值。
    publish_launch_apk_install_facts(&launch);
    Ok(ResolvedAndroidConfig {
        files_dir,
        workspace_dir,
        bundled_skills_dir,
        skill_configs_dir,
        bundled_skills_version,
        skill_configs: launch.skill_configs,
        approved_skill_scripts: launch.approved_skill_scripts,
        config,
    })
}

/// 发布 APK 安装代际（C2 §8.15）：只设本进程私有环境变量，来源是 Java 启动
/// JSON（PackageManager），不是用户可写文件。
fn publish_launch_apk_install_facts(launch: &AndroidConfig) {
    let pairs = [
        (
            "RCLAW_APK_FACTS_VERSION",
            launch.apk_facts_version.map(|value| value.to_string()),
        ),
        ("RCLAW_APK_PACKAGE", launch.apk_package.clone()),
        ("RCLAW_APK_FILES_DIR", launch.apk_files_dir.clone()),
        ("RCLAW_APK_SOURCE_DIR", launch.apk_source_dir.clone()),
        (
            "RCLAW_APK_INSTALL_LAST_UPDATE_MS",
            launch
                .apk_last_update_time_ms
                .map(|value| value.to_string()),
        ),
        (
            "RCLAW_APK_INSTALL_FIRST_INSTALL_MS",
            launch
                .apk_first_install_time_ms
                .map(|value| value.to_string()),
        ),
    ];
    for (key, value) in pairs {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
}

fn validate_skill_configs(configs: &HashMap<String, String>) -> Result<()> {
    if configs.len() > SKILL_CONFIG_MAX_COUNT {
        return Err(anyhow!(
            "skill 配置文件数量超过上限 {SKILL_CONFIG_MAX_COUNT}"
        ));
    }
    let mut total = 0usize;
    for (relative, content) in configs {
        validate_skill_config_relative_path(relative)?;
        if content.len() > SKILL_CONFIG_MAX_BYTES {
            return Err(anyhow!("skill 配置文件超过 1 MiB: {relative}"));
        }
        total = total
            .checked_add(content.len())
            .ok_or_else(|| anyhow!("skill 配置总大小溢出"))?;
        if total > SKILL_CONFIG_TOTAL_MAX_BYTES {
            return Err(anyhow!("skill 配置总大小超过 8 MiB"));
        }
    }
    Ok(())
}

fn validate_skill_config_relative_path(relative: &str) -> Result<()> {
    if relative.is_empty()
        || relative.contains('\\')
        || !relative
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-'))
    {
        return Err(anyhow!("skill 配置路径包含非法字符: {relative}"));
    }
    let path = Path::new(relative);
    let components: Vec<_> = path.components().collect();
    if components.len() < 2
        || components
            .iter()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(anyhow!(
            "skill 配置路径必须位于具体 skill 目录内: {relative}"
        ));
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if !matches!(
        file_name,
        ".env" | "config.env" | "config.toml" | "config.json"
    ) {
        return Err(anyhow!("不支持的 skill 配置文件名: {relative}"));
    }
    Ok(())
}

fn validate_approved_skill_scripts(scripts: &HashMap<String, String>) -> Result<()> {
    if scripts.len() > APPROVED_SCRIPT_MAX_COUNT {
        return Err(anyhow!(
            "人工批准的 skill 脚本数量超过上限 {APPROVED_SCRIPT_MAX_COUNT}"
        ));
    }
    for (relative, digest) in scripts {
        let path = Path::new(relative);
        let components: Vec<_> = path.components().collect();
        if relative.is_empty()
            || relative.contains('\\')
            || components.len() < 2
            || components
                .iter()
                .any(|component| !matches!(component, Component::Normal(_)))
            || path.extension().and_then(|value| value.to_str()) != Some("py")
        {
            return Err(anyhow!("人工批准的 skill 脚本路径无效: {relative}"));
        }
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(anyhow!("人工批准的 skill 脚本摘要无效: {relative}"));
        }
    }
    Ok(())
}

fn safe_file_name(configured: &str, fallback: &str) -> String {
    let path = Path::new(configured.trim());
    if configured.trim().is_empty()
        || !matches!(
            path.components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        )
    {
        fallback.into()
    } else {
        configured.trim().into()
    }
}

fn looks_like_foreign_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/'))
        || path.starts_with("\\\\")
}

fn is_android_absolute(path: &Path) -> bool {
    path.is_absolute() || path.as_os_str().to_string_lossy().starts_with('/')
}

fn resolve_private_path(
    root: &Path,
    relative_base: &Path,
    configured: &str,
    fallback: &Path,
) -> PathBuf {
    let configured = configured.trim();
    if configured.is_empty() || looks_like_foreign_absolute(configured) {
        return fallback.to_path_buf();
    }
    let path = Path::new(configured);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return fallback.to_path_buf();
    }
    let candidate = if is_android_absolute(path) {
        path.to_path_buf()
    } else {
        relative_base.join(path)
    };
    if candidate.starts_with(root) {
        candidate
    } else {
        fallback.to_path_buf()
    }
}

#[cfg(target_os = "android")]
fn call_python_bridge(
    script: &Path,
    args_json: &str,
    cwd: &Path,
    env_json: &str,
    timeout_ms: u64,
    limit_bytes: u64,
) -> Result<String> {
    jni_bridge::run_python(script, args_json, cwd, env_json, timeout_ms, limit_bytes)
}

#[cfg(not(target_os = "android"))]
fn call_python_bridge(
    _script: &Path,
    _args_json: &str,
    _cwd: &Path,
    _env_json: &str,
    _timeout_ms: u64,
    _limit_bytes: u64,
) -> Result<String> {
    Err(anyhow!("APK embedded Python is only available on Android"))
}

/// Rust 侧协作中断（路线 B）：经 Java/Chaquopy 调桥的 `interrupt_main()`，
/// 向主线程注入 KeyboardInterrupt。非 android 宿主为 no-op。
#[cfg(target_os = "android")]
fn interrupt_python_bridge() {
    jni_bridge::interrupt_python()
}

#[cfg(not(target_os = "android"))]
fn interrupt_python_bridge() {}

fn configured_gbrain_call_timeout(config: &ResolvedAndroidConfig) -> Option<Duration> {
    config
        .config
        .mcp
        .servers
        .get("gbrain")
        .filter(|server| {
            server.enabled && server.auto_start.unwrap_or(config.config.mcp.auto_start)
        })
        .map(|server| {
            let seconds = server
                .call_timeout_secs
                .unwrap_or(config.config.mcp.call_timeout_secs)
                .max(1);
            Duration::from_secs(seconds)
        })
}

fn install_bundled_skills(source: &Path, destination: &Path, baseline: &Path) -> Result<()> {
    reject_symlink(source, "APK 内置 skill 目录")?;
    if !source.is_dir() {
        return Err(anyhow!("APK 内置 skill 目录不存在: {}", source.display()));
    }
    prune_stale_bundled_tree(source, destination, baseline)?;
    merge_bundled_tree(source, destination, baseline)
}

fn apply_skill_configs(configs: &HashMap<String, String>, destination: &Path) -> Result<()> {
    validate_skill_configs(configs)?;
    for (relative, content) in configs {
        let target = destination.join(relative);
        reject_symlink_ancestors(destination, &target, "skill 配置路径")?;
        reject_symlink(&target, "skill 配置文件")?;
        let parent = target
            .parent()
            .ok_or_else(|| anyhow!("skill 配置缺少父目录: {relative}"))?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建 skill 配置目录失败: {relative}"))?;
        reject_symlink_ancestors(destination, parent, "skill 配置目录")?;
        let file_name = target
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow!("skill 配置文件名无效: {relative}"))?;
        let temporary = parent.join(format!(".{file_name}.rclaw.tmp"));
        reject_symlink(&temporary, "skill 配置临时文件")?;
        if temporary.exists() {
            if !temporary.is_file() {
                return Err(anyhow!(
                    "skill 配置临时路径不是普通文件: {}",
                    temporary.display()
                ));
            }
            std::fs::remove_file(&temporary)
                .with_context(|| format!("清理 skill 配置临时文件失败: {}", temporary.display()))?;
        }
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("创建 skill 配置临时文件失败: {relative}"))?;
        if let Err(error) = output
            .write_all(content.as_bytes())
            .and_then(|_| output.sync_all())
        {
            drop(output);
            let _ = std::fs::remove_file(&temporary);
            return Err(error).with_context(|| format!("写入 skill 配置失败: {relative}"));
        }
        drop(output);
        // Unix/Android rename atomically replaces an existing file. Windows'
        // std implementation rejects that case, so host-side tests use the
        // best available non-atomic fallback there.
        #[cfg(windows)]
        if target.is_file() {
            std::fs::remove_file(&target)
                .with_context(|| format!("替换 skill 配置文件失败: {relative}"))?;
        }
        std::fs::rename(&temporary, &target)
            .with_context(|| format!("提交 skill 配置失败: {relative}"))?;
    }
    Ok(())
}

fn prune_stale_bundled_tree(source: &Path, destination: &Path, baseline: &Path) -> Result<()> {
    reject_symlink(destination, "skill 目标")?;
    reject_symlink(baseline, "skill 基线")?;
    if !baseline.is_dir() {
        return Ok(());
    }
    let entries = std::fs::read_dir(baseline)
        .with_context(|| format!("读取 APK skill 基线目录失败: {}", baseline.display()))?;
    for entry in entries {
        let entry = entry
            .with_context(|| format!("遍历 APK skill 基线目录失败: {}", baseline.display()))?;
        let baseline_path = entry.path();
        let source_path = source.join(entry.file_name());
        let destination_path = destination.join(entry.file_name());
        reject_symlink(&source_path, "APK skill 资源")?;
        let metadata = std::fs::symlink_metadata(&baseline_path)
            .with_context(|| format!("读取 APK skill 基线条目失败: {}", baseline_path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(anyhow!(
                "APK skill 基线不允许包含符号链接: {}",
                baseline_path.display()
            ));
        }
        if metadata.is_dir() {
            if !source_path.is_dir() {
                prune_stale_bundled_tree(
                    &source_path.join(".removed"),
                    &destination_path,
                    &baseline_path,
                )?;
            } else {
                prune_stale_bundled_tree(&source_path, &destination_path, &baseline_path)?;
            }
            remove_if_empty(&baseline_path)?;
            if !source_path.is_dir() {
                remove_if_empty(&destination_path)?;
            }
        } else if metadata.is_file() && !source_path.is_file() {
            reject_symlink(&destination_path, "skill 目标")?;
            if destination_path.is_file() && files_equal(&destination_path, &baseline_path)? {
                std::fs::remove_file(&destination_path).with_context(|| {
                    format!(
                        "清理过期 APK skill 文件失败: {}",
                        destination_path.display()
                    )
                })?;
            }
            std::fs::remove_file(&baseline_path).with_context(|| {
                format!("清理过期 APK skill 基线失败: {}", baseline_path.display())
            })?;
        }
    }
    Ok(())
}

fn reject_symlink(path: &Path, label: &str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(anyhow!("{label}不允许是符号链接: {}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(anyhow::Error::new(error).context(format!("检查 {label} 失败: {}", path.display())))
        }
    }
}

fn reject_symlink_ancestors(root: &Path, path: &Path, label: &str) -> Result<()> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| anyhow!("{label}超出 app 私有目录: {}", path.display()))?;
    reject_symlink(root, label)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(anyhow!("{label}不允许包含符号链接: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(anyhow::Error::new(error)
                    .context(format!("检查 {label} 路径失败: {}", current.display())))
            }
        }
    }
    Ok(())
}

fn remove_if_empty(path: &Path) -> Result<()> {
    if path.is_dir() {
        let empty = std::fs::read_dir(path)
            .with_context(|| format!("读取 APK skill 目录失败: {}", path.display()))?
            .next()
            .is_none();
        if empty {
            std::fs::remove_dir(path)
                .with_context(|| format!("移除空 APK skill 目录失败: {}", path.display()))?;
        }
    }
    Ok(())
}

fn merge_bundled_tree(source: &Path, destination: &Path, baseline: &Path) -> Result<()> {
    reject_symlink(destination, "skill 目标")?;
    reject_symlink(baseline, "skill 基线")?;
    std::fs::create_dir_all(destination)
        .with_context(|| format!("创建 skill 目标目录失败: {}", destination.display()))?;
    if baseline.exists() && !baseline.is_dir() {
        remove_managed_node(baseline, "skill 基线")?;
    }
    std::fs::create_dir_all(baseline)
        .with_context(|| format!("创建 skill 基线目录失败: {}", baseline.display()))?;
    let entries = std::fs::read_dir(source)
        .with_context(|| format!("读取 APK skill 资源目录失败: {}", source.display()))?;
    for entry in entries {
        let entry =
            entry.with_context(|| format!("遍历 APK skill 资源目录失败: {}", source.display()))?;
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        let baseline_path = baseline.join(entry.file_name());
        reject_symlink(&destination_path, "skill 目标")?;
        reject_symlink(&baseline_path, "skill 基线")?;
        let metadata = std::fs::symlink_metadata(&source_path)
            .with_context(|| format!("读取 APK skill 资源条目失败: {}", source_path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(anyhow!(
                "APK skill 资源不允许包含符号链接: {}",
                source_path.display()
            ));
        }
        if metadata.is_dir() {
            if destination_path.exists() && !destination_path.is_dir() {
                // A user-modified file may occupy a path which became a bundled
                // directory in a newer APK. Preserve the user node and advance
                // only the immutable baseline so future upgrades remain
                // comparable instead of failing create_dir_all at startup.
                replace_baseline_tree(&source_path, &baseline_path)?;
            } else {
                merge_bundled_tree(&source_path, &destination_path, &baseline_path)?;
            }
        } else if metadata.is_file() {
            let may_update = !destination_path.exists()
                || (baseline_path.is_file() && files_equal(&destination_path, &baseline_path)?);
            if may_update {
                std::fs::copy(&source_path, &destination_path).with_context(|| {
                    format!(
                        "安装 APK skill 资源失败: {} -> {}",
                        source_path.display(),
                        destination_path.display()
                    )
                })?;
            }
            if baseline_path.exists() && !baseline_path.is_file() {
                remove_managed_node(&baseline_path, "skill 基线")?;
            }
            std::fs::copy(&source_path, &baseline_path).with_context(|| {
                format!(
                    "更新 APK skill 基线失败: {} -> {}",
                    source_path.display(),
                    baseline_path.display()
                )
            })?;
        }
    }
    Ok(())
}

fn replace_baseline_tree(source: &Path, baseline: &Path) -> Result<()> {
    remove_managed_node(baseline, "skill 基线")?;
    copy_bundled_tree(source, baseline)
}

fn copy_bundled_tree(source: &Path, destination: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(source)
        .with_context(|| format!("读取 APK skill 资源失败: {}", source.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(anyhow!(
            "APK skill 资源不允许包含符号链接: {}",
            source.display()
        ));
    }
    if metadata.is_file() {
        std::fs::copy(source, destination).with_context(|| {
            format!(
                "复制 APK skill 资源失败: {} -> {}",
                source.display(),
                destination.display()
            )
        })?;
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(anyhow!("APK skill 资源类型不受支持: {}", source.display()));
    }

    std::fs::create_dir_all(destination)
        .with_context(|| format!("创建 APK skill 基线目录失败: {}", destination.display()))?;
    let entries = std::fs::read_dir(source)
        .with_context(|| format!("读取 APK skill 资源目录失败: {}", source.display()))?;
    for entry in entries {
        let entry =
            entry.with_context(|| format!("遍历 APK skill 资源目录失败: {}", source.display()))?;
        let source_path = entry.path();
        copy_bundled_tree(&source_path, &destination.join(entry.file_name()))?;
    }
    Ok(())
}

fn remove_managed_node(path: &Path, label: &str) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(
                anyhow::Error::new(error).context(format!("读取 {label} 失败: {}", path.display()))
            )
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(anyhow!("{label}不允许是符号链接: {}", path.display()));
    }
    if metadata.is_file() {
        std::fs::remove_file(path)
            .with_context(|| format!("移除 {label} 失败: {}", path.display()))?;
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(anyhow!("{label}类型不受支持: {}", path.display()));
    }
    let entries = std::fs::read_dir(path)
        .with_context(|| format!("读取 {label} 目录失败: {}", path.display()))?;
    for entry in entries {
        let child = entry
            .with_context(|| format!("遍历 {label} 目录失败: {}", path.display()))?
            .path();
        remove_managed_node(&child, label)?;
    }
    std::fs::remove_dir(path)
        .with_context(|| format!("移除 {label} 目录失败: {}", path.display()))?;
    Ok(())
}

fn files_equal(left: &Path, right: &Path) -> Result<bool> {
    let left_metadata = std::fs::metadata(left)
        .with_context(|| format!("读取 APK skill 文件失败: {}", left.display()))?;
    let right_metadata = std::fs::metadata(right)
        .with_context(|| format!("读取 APK skill 文件失败: {}", right.display()))?;
    if !left_metadata.is_file()
        || !right_metadata.is_file()
        || left_metadata.len() != right_metadata.len()
    {
        return Ok(false);
    }
    let left_bytes = std::fs::read(left)
        .with_context(|| format!("读取 APK skill 文件失败: {}", left.display()))?;
    let right_bytes = std::fs::read(right)
        .with_context(|| format!("读取 APK skill 文件失败: {}", right.display()))?;
    Ok(left_bytes == right_bytes)
}

pub(crate) fn open_gbrain(
    resolved: &mut ResolvedAndroidConfig,
    workspace_dir: &Path,
) -> Result<Option<GBrainTools>> {
    let Some(server) = resolved.config.mcp.servers.get("gbrain").cloned() else {
        replace_gbrain_env(&HashMap::new())?;
        return Ok(None);
    };
    let auto_start = server.auto_start.unwrap_or(resolved.config.mcp.auto_start);
    if !server.enabled || !auto_start {
        replace_gbrain_env(&HashMap::new())?;
        return Ok(None);
    }
    if server.command.is_some() || !server.args.is_empty() || server.cwd.is_some() {
        tracing::info!("APK 使用进程内 gbrain 模块；忽略 MCP command/args/cwd，不启动子进程");
    }

    let mut env = server.env;
    normalize_gbrain_paths(&resolved.files_dir, &mut env);
    for key in [
        "GBRAIN_DIR",
        "GBRAIN_DB_PATH",
        "GBRAIN_KB_STORAGE_DIR",
        "GBRAIN_ARTIFACT_STORAGE_DIR",
        "GBRAIN_LOG_FILE_PATH",
    ] {
        if let Some(path) = env.get(key) {
            reject_symlink_ancestors(
                &resolved.files_dir,
                Path::new(path),
                &format!("gbrain 路径 {key}"),
            )?;
        }
    }
    replace_gbrain_env(&env)?;
    let gbrain_config =
        GBrainConfig::load().map_err(|error| anyhow!("加载内嵌 gbrain 配置失败: {error}"))?;
    let database_path = gbrain_config
        .database_path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| resolved.files_dir.join("gbrain/brain.db"));
    let tools = GBrainTools::open(database_path, workspace_dir, gbrain_config)?;
    tools.register_sync_root(&resolved.files_dir);
    Ok(Some(tools))
}

fn normalize_gbrain_paths(files_dir: &Path, env: &mut HashMap<String, String>) {
    let default_dir = files_dir.join("gbrain");
    let gbrain_dir = env
        .get("GBRAIN_DIR")
        .map(|path| resolve_private_path(files_dir, files_dir, path, &default_dir))
        .unwrap_or(default_dir);
    env.insert(
        "GBRAIN_DIR".into(),
        gbrain_dir.to_string_lossy().into_owned(),
    );

    for (key, fallback) in [
        ("GBRAIN_DB_PATH", gbrain_dir.join("brain.db")),
        ("GBRAIN_KB_STORAGE_DIR", gbrain_dir.join("kb")),
        ("GBRAIN_ARTIFACT_STORAGE_DIR", gbrain_dir.join("artifacts")),
        ("GBRAIN_LOG_FILE_PATH", gbrain_dir.join("logs/gbrain.log")),
    ] {
        let path = env
            .get(key)
            .map(|configured| resolve_private_path(files_dir, &gbrain_dir, configured, &fallback))
            .unwrap_or(fallback);
        env.insert(key.into(), path.to_string_lossy().into_owned());
    }
}

fn replace_gbrain_env(values: &HashMap<String, String>) -> Result<()> {
    // 与子进程「scrub → spawn」互斥（与桌面 gbrain_host::replace_env 同序）。
    let _env_guard = rclaw_tools::env_guard::env_write_guard();
    let mut originals = GBRAIN_ENV_ORIGINALS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| anyhow!("gbrain 环境变量状态锁已中毒"))?;

    for (key, original) in originals.drain() {
        if let Some(value) = original {
            std::env::set_var(key, value);
        } else {
            std::env::remove_var(key);
        }
    }

    // 先登记子进程 denylist 再写环境（与桌面 gbrain_host 同一策略：内嵌凭据
    // 不随 shell / stdio MCP / 技能脚本等子进程扩散；显式声明的 env 仍生效）。
    let applied: Vec<String> = values
        .keys()
        .filter(|key| is_gbrain_env_name(key))
        .cloned()
        .collect();
    rclaw_tools::env_guard::set_child_env_denylist(applied);

    for (key, value) in values {
        if !is_gbrain_env_name(key) {
            tracing::warn!(name = %key, "内嵌 gbrain 已忽略非 GBRAIN_* 环境变量");
            continue;
        }
        if value.contains('\0') {
            return Err(anyhow!("gbrain 环境变量 {key} 包含 NUL 字符"));
        }
        originals.insert(key.clone(), std::env::var_os(key));
        std::env::set_var(key, value);
    }
    Ok(())
}

fn is_gbrain_env_name(name: &str) -> bool {
    name.starts_with("GBRAIN_")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}

#[cfg(target_os = "android")]
pub mod jni_bridge {
    //! 单 .so 宿主面（阶段 4）：`Java_ai_rclaw_app_*` JNI 导出已上移到
    //! `rclaw-desktop` 的 `android_host` 模块；这里只保留桥执行所需的
    //! JavaVM / PythonRuntime 全局引用与 JNI 调用内核。

    use anyhow::{anyhow, Context, Result};
    use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
    use jni::{JNIEnv, JavaVM};
    use serde_json::Value;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};

    pub(super) static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();
    static PYTHON_BRIDGE: OnceLock<Mutex<Option<GlobalRef>>> = OnceLock::new();
    /// NativeBridge 类的全局引用：attached 原生线程上 FindClass 走系统类加载器，
    /// 找不到应用类（真机 FATAL：ClassNotFoundException → 进程被杀）。类引用
    /// 必须在 Java 线程上下文（nativeStart 导出）缓存一次，之后所有 JNI 调用取缓存。
    static NATIVE_BRIDGE_CLASS: OnceLock<GlobalRef> = OnceLock::new();

    /// Java 线程上下文调用（nativeStart）：缓存 NativeBridge 类。
    pub fn cache_native_bridge_class(env: &mut JNIEnv<'_>) -> Result<()> {
        if NATIVE_BRIDGE_CLASS.get().is_some() {
            return Ok(());
        }
        let class = env
            .find_class("ai/rclaw/app/NativeBridge")
            .context("找不到 NativeBridge 类")?;
        let global = env
            .new_global_ref(&class)
            .context("缓存 NativeBridge 类引用失败")?;
        let _ = NATIVE_BRIDGE_CLASS.set(global);
        Ok(())
    }

    /// 取 NativeBridge 类：优先全局缓存；兜底 find_class（仅 Java 线程上下文可用，
    /// 失败时清掉挂起异常避免跨界 FATAL）。
    pub(super) fn native_bridge_class<'local>(env: &mut JNIEnv<'local>) -> Result<JClass<'local>> {
        if let Some(global) = NATIVE_BRIDGE_CLASS.get() {
            // 从全局引用建本地引用（JObject 无 Clone；NewLocalRef 一次 JNI 调用，
            // 相对系统调用可忽略）。
            let obj = env.new_local_ref(global.as_obj())?;
            return Ok(JClass::from(obj));
        }
        let class = env
            .find_class("ai/rclaw/app/NativeBridge")
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("NativeBridge 类不可达（缓存未建立且当前非 Java 线程上下文）: {error}")
            })?;
        Ok(class)
    }

    /// 记录 JavaVM（单 .so 下由 `android_host` 在 `nativeStart` 经
    /// `JNIEnv::get_java_vm` 取得并注入；不再依赖 `JNI_OnLoad`）。
    pub fn set_java_vm(vm: JavaVM) {
        let _ = JAVA_VM.set(vm);
    }

    pub fn set_python_bridge(env: &JNIEnv<'_>, bridge: JObject<'_>) -> Result<()> {
        let global = env
            .new_global_ref(bridge)
            .context("创建 PythonRuntime JNI 全局引用失败")?;
        *PYTHON_BRIDGE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .map_err(|_| anyhow!("PythonRuntime JNI 状态锁已中毒"))? = Some(global);
        Ok(())
    }

    pub(super) fn run_python(
        script: &Path,
        args_json: &str,
        cwd: &Path,
        env_json: &str,
        timeout_ms: u64,
        limit_bytes: u64,
    ) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let bridge = PYTHON_BRIDGE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .map_err(|_| anyhow!("PythonRuntime JNI 状态锁已中毒"))?
            .clone()
            .ok_or_else(|| anyhow!("PythonRuntime 尚未注册"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加 Python skill 线程到 JavaVM 失败")?;
        let script = env.new_string(script.to_string_lossy().as_ref())?;
        let args = env.new_string(args_json)?;
        let cwd = env.new_string(cwd.to_string_lossy().as_ref())?;
        let env_json = env.new_string(env_json)?;
        let script_object = JObject::from(script);
        let args_object = JObject::from(args);
        let cwd_object = JObject::from(cwd);
        let env_object = JObject::from(env_json);
        let value = match env.call_method(
            bridge.as_obj(),
            "runScript",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;JJ)Ljava/lang/String;",
            &[
                JValue::Object(&script_object),
                JValue::Object(&args_object),
                JValue::Object(&cwd_object),
                JValue::Object(&env_object),
                JValue::Long(timeout_ms as i64),
                JValue::Long(limit_bytes as i64),
            ],
        ) {
            Ok(value) => value,
            Err(error) => {
                // Convert Java/Chaquopy startup failures into a normal tool
                // error. A pending JNI exception must be cleared before this
                // attached Rust worker can safely make another JNI call.
                let _ = env.exception_clear();
                return Err(anyhow!("调用 APK Python runtime 失败: {error}"));
            }
        }
        .l()?;
        let value = JString::from(value);
        let result = env.get_string(&value)?.to_string_lossy().into_owned();
        Ok(result)
    }

    /// 系统浏览器打开链接：调 NativeBridge.openUrl（Java 静态方法，内部用
    /// init 时持有的 application context 起 ACTION_VIEW intent）。
    pub(super) fn open_url(url: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加打开链接线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jurl = env.new_string(url)?;
        let result = env
            .call_static_method(
                class,
                "openUrl",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&JObject::from(jurl))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.openUrl 失败: {error}")
            })?;
        // Java 侧返回 false（无 context / Activity 启动失败）不能当成功吞掉，
        // 否则 GUI 表现为"点了没反应且无报错"。
        if !result.z().unwrap_or(false) {
            return Err(anyhow!("系统未受理打开链接请求（无可用浏览器或链接非法）"));
        }
        Ok(())
    }

    /// 独立文档任务窗：调 NativeBridge.startDocTask（Java 静态方法，经 appContext
    /// 以 NEW_TASK + NEW_DOCUMENT 拉起 DocTaskActivity）。Java 侧返回 "ok" 或
    /// "error:..."；失败必须带回错误串，不能静默吞掉。
    pub(super) fn start_doc_task(
        display: &str,
        path: &str,
        payload: &str,
        theme: &str,
        doc_key: &str,
        meta_path: &str,
    ) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加文档任务线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jdisplay = env.new_string(display)?;
        let jpath = env.new_string(path)?;
        let jpayload = env.new_string(payload)?;
        let jtheme = env.new_string(theme)?;
        let jdockey = env.new_string(doc_key)?;
        let jmetapath = env.new_string(meta_path)?;
        let value = env
            .call_static_method(
                class,
                "startDocTask",
                "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                &[
                    JValue::Object(&JObject::from(jdisplay)),
                    JValue::Object(&JObject::from(jpath)),
                    JValue::Object(&JObject::from(jpayload)),
                    JValue::Object(&JObject::from(jtheme)),
                    JValue::Object(&JObject::from(jdockey)),
                    JValue::Object(&JObject::from(jmetapath)),
                ],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.startDocTask 失败: {error}")
            })?;
        let object = value.l()?;
        let text = jstring_to_string(&mut env, object)?;
        if text == "ok" {
            Ok(())
        } else {
            Err(anyhow!("启动文档任务窗失败: {text}"))
        }
    }

    /// 应用内更新：调 NativeBridge.installUpdate 拉起系统安装器（FileProvider
    /// content URI + ACTION_VIEW，FLAG_NEW_TASK——从非 Activity 上下文启动必需）。
    pub(super) fn install_update(apk_abs: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加安装更新线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jpath = env.new_string(apk_abs)?;
        let result = env
            .call_static_method(
                class,
                "installUpdate",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.installUpdate 失败: {error}")
            })?;
        if !result.z().unwrap_or(false) {
            return Err(anyhow!(
                "系统未受理安装请求（文件缺失或需先授予「安装未知应用」权限）"
            ));
        }
        Ok(())
    }

    /// 应用内更新预检：调 NativeBridge.verifyUpdateApk（签名/包名/versionCode
    /// 比对在 Java 侧用 PackageManager 完成，这里只透传结果字符串）。
    pub(super) fn verify_update_apk(apk_abs: &str) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加更新预检线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jpath = env.new_string(apk_abs)?;
        let result = env
            .call_static_method(
                class,
                "verifyUpdateApk",
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.verifyUpdateApk 失败: {error}")
            })?;
        let value = result
            .l()
            .map_err(|error| anyhow!("读取 NativeBridge.verifyUpdateApk 返回值失败: {error}"))?;
        let value = JString::from(value);
        // 块尾表达式里的临时（JavaStr 的 ControlFlow drop 时序）会让 `value`
        // 显得活不过本块——先落局部变量再返回（rustc E0597 建议）。
        let text = env.get_string(&value)?.to_string_lossy().into_owned();
        Ok(text)
    }

    /// 前台服务通知状态更新（Rust android_status 推送 → NativeBridge。
    /// updateRuntimeStatus → RClawService.applyRuntimeStatus）。
    pub(super) fn update_runtime_status(text: &str, busy: bool) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加状态推送线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jtext = env.new_string(text)?;
        env.call_static_method(
            class,
            "updateRuntimeStatus",
            "(Ljava/lang/String;Z)V",
            &[
                JValue::Object(&JObject::from(jtext)),
                JValue::Bool(if busy { 1 } else { 0 }),
            ],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            anyhow!("调用 NativeBridge.updateRuntimeStatus 失败: {error}")
        })?;
        Ok(())
    }

    /// turn 收尾提醒通知（NativeBridge.notifyTurnDone，独立「任务完成」通道）。
    pub(super) fn notify_turn_done(
        channel: &str,
        chat_id: &str,
        record_id: i64,
        reply_id: i64,
        text: &str,
    ) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加完成通知线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jchannel = env.new_string(channel)?;
        let jchat = env.new_string(chat_id)?;
        let jtext = env.new_string(text)?;
        env.call_static_method(
            class,
            "notifyTurnDone",
            "(Ljava/lang/String;Ljava/lang/String;JJLjava/lang/String;)V",
            &[
                JValue::Object(&jchannel),
                JValue::Object(&jchat),
                JValue::Long(record_id),
                JValue::Long(reply_id),
                JValue::Object(&jtext),
            ],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            anyhow!("调用 NativeBridge.notifyTurnDone 失败: {error}")
        })?;
        Ok(())
    }

    pub(super) fn cancel_turn_done(chat_id: &str, record_id: i64, reply_id: i64) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm.attach_current_thread().context("附加通知撤销线程失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let chat = env.new_string(chat_id)?;
        env.call_static_method(
            class,
            "cancelTurnDone",
            "(Ljava/lang/String;JJ)V",
            &[
                JValue::Object(&chat),
                JValue::Long(record_id),
                JValue::Long(reply_id),
            ],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            anyhow!("调用 NativeBridge.cancelTurnDone 失败: {error}")
        })?;
        Ok(())
    }

    pub(super) fn take_done_chat() -> Result<Option<String>> {
        let value = call_static_string("takeDoneChat", "()Ljava/lang/String;", &[])?;
        Ok((!value.is_empty()).then_some(value))
    }

    /// ask_user 待应答通知（NativeBridge.notifyAskUser，独立「提问确认」通道）。
    /// 每问独立通知 ID（questionId 散列），点开进应用；正文为通用文案（不回显题面）。
    pub(super) fn notify_ask_user(question_id: &str, title: &str, body: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加 ask_user 通知线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jid = env.new_string(question_id)?;
        let jtitle = env.new_string(title)?;
        let jbody = env.new_string(body)?;
        env.call_static_method(
            class,
            "notifyAskUser",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
            &[
                JValue::Object(&JObject::from(jid)),
                JValue::Object(&JObject::from(jtitle)),
                JValue::Object(&JObject::from(jbody)),
            ],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            anyhow!("调用 NativeBridge.notifyAskUser 失败: {error}")
        })?;
        Ok(())
    }

    /// 撤销一条 ask_user 通知（终态时调用；Java 侧按 questionId 散列取消）。
    pub(super) fn cancel_ask_user_notification(question_id: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加 ask_user 撤销线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jid = env.new_string(question_id)?;
        env.call_static_method(
            class,
            "cancelAskUser",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&JObject::from(jid))],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            anyhow!("调用 NativeBridge.cancelAskUser 失败: {error}")
        })?;
        Ok(())
    }

    /// 清理全部 ask_user 通知（runtime 启动时清进程死亡残留）。
    pub(super) fn cancel_all_ask_user_notifications() -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加 ask_user 清理线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        env.call_static_method(class, "cancelAllAskUser", "()V", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.cancelAllAskUser 失败: {error}")
            })?;
        Ok(())
    }

    /// CDP 浏览器会话：确保长驻调试 WebView 在跑，返回 pid + 真实视口（拼
    /// DevTools socket 名 webview_devtools_remote_<pid>）。阻塞至就绪（至多 15s）。
    pub(super) fn browser_session_start() -> Result<super::BrowserSessionInfo> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加 CDP 浏览器线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let result = env
            .call_static_method(class, "browserSessionStart", "()Ljava/lang/String;", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.browserSessionStart 失败: {error}")
            })?
            .l()?;
        let value = JString::from(result);
        let payload = env.get_string(&value)?.to_string_lossy().into_owned();
        parse_session_reply(&payload)
    }

    /// start/attach/detach 共用的 JSON 应答解析：ok=false 带错误串。
    fn parse_session_reply(payload: &str) -> Result<super::BrowserSessionInfo> {
        let reply: serde_json::Value = serde_json::from_str(payload)
            .map_err(|e| anyhow!("解析会话应答失败: {e}（原文: {payload}）"))?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(anyhow!(
                "CDP 浏览器会话操作失败: {}",
                reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("未知原因")
            ));
        }
        Ok(super::BrowserSessionInfo {
            pid: reply
                .get("pid")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("会话应答缺少 pid"))? as u32,
            epoch: reply.get("epoch").and_then(Value::as_u64).unwrap_or(0) as u32,
            width: reply.get("width").and_then(Value::as_i64).unwrap_or(0),
            height: reply.get("height").and_then(Value::as_i64).unwrap_or(0),
            dpr: reply.get("dpr").and_then(Value::as_f64).unwrap_or(1.0),
        })
    }

    /// CDP 浏览器悬浮窗：展开面板并挂载 WebView（风控页人工过码入口）。
    pub(super) fn browser_overlay_expand() -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加悬浮窗线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let result = env
            .call_static_method(class, "browserOverlayExpand", "()Ljava/lang/String;", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.browserOverlayExpand 失败: {error}")
            })?
            .l()?;
        let value = JString::from(result);
        let payload = env.get_string(&value)?.to_string_lossy().into_owned();
        let reply: serde_json::Value = serde_json::from_str(&payload)
            .map_err(|e| anyhow!("解析悬浮窗应答失败: {e}（原文: {payload}）"))?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(anyhow!(
                "悬浮窗展开失败: {}",
                reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("未知原因")
            ));
        }
        Ok(())
    }

    /// CDP 浏览器悬浮窗：展开面板并导航到指定 http(s) URL（聊天链接默认
    /// 应用内打开；复用地址栏同一导航通路）。
    pub(super) fn browser_overlay_open_url(url: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加悬浮窗线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jurl = env
            .new_string(url)
            .map_err(|e| anyhow!("创建 jstring 失败: {e}"))?;
        let result = env
            .call_static_method(
                class,
                "browserOverlayOpenUrl",
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[(&jurl).into()],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.browserOverlayOpenUrl 失败: {error}")
            })?
            .l()?;
        let value = JString::from(result);
        let payload = env.get_string(&value)?.to_string_lossy().into_owned();
        let reply: serde_json::Value = serde_json::from_str(&payload)
            .map_err(|e| anyhow!("解析悬浮窗应答失败: {e}（原文: {payload}）"))?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(anyhow!(
                "悬浮窗打开链接失败: {}",
                reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("未知原因")
            ));
        }
        Ok(())
    }

    /// CDP 浏览器悬浮窗：收起为气泡（WebView 摘回离屏）。
    pub(super) fn browser_overlay_collapse() -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加悬浮窗线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let result = env
            .call_static_method(class, "browserOverlayCollapse", "()Ljava/lang/String;", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.browserOverlayCollapse 失败: {error}")
            })?
            .l()?;
        let value = JString::from(result);
        let payload = env.get_string(&value)?.to_string_lossy().into_owned();
        let reply: serde_json::Value = serde_json::from_str(&payload)
            .map_err(|e| anyhow!("解析悬浮窗应答失败: {e}（原文: {payload}）"))?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(anyhow!(
                "悬浮窗收起失败: {}",
                reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("未知原因")
            ));
        }
        Ok(())
    }

    /// CDP 浏览器悬浮窗：摘窗（WebView 回离屏，不销毁会话）。
    pub(super) fn browser_overlay_dismiss() -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加悬浮窗线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let result = env
            .call_static_method(class, "browserOverlayDismiss", "()Ljava/lang/String;", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.browserOverlayDismiss 失败: {error}")
            })?
            .l()?;
        let value = JString::from(result);
        let payload = env.get_string(&value)?.to_string_lossy().into_owned();
        let reply: serde_json::Value = serde_json::from_str(&payload)
            .map_err(|e| anyhow!("解析悬浮窗应答失败: {e}（原文: {payload}）"))?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(anyhow!(
                "悬浮窗关闭失败: {}",
                reply
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("未知原因")
            ));
        }
        Ok(())
    }

    /// WebView 当前是否挂在悬浮窗面板里（截图分流查询）。
    pub(super) fn browser_overlay_attached() -> Result<bool> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加悬浮窗查询线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let result = env
            .call_static_method(class, "browserOverlayAttached", "()Z", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.browserOverlayAttached 失败: {error}")
            })?;
        Ok(result.z().unwrap_or(false))
    }

    /// Google 风控页命中：高优通知 + 尽力自动展开悬浮窗（失败由 Java 侧吞掉记
    /// 日志，不阻断 park 等待）。
    pub(super) fn notify_captcha_detected(url: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加过码通知线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jurl = env.new_string(url)?;
        env.call_static_method(
            class,
            "notifyCaptchaDetected",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&JObject::from(jurl))],
        )
        .map_err(|error| {
            let _ = env.exception_clear();
            anyhow!("调用 NativeBridge.notifyCaptchaDetected 失败: {error}")
        })?;
        Ok(())
    }

    /// CDP 浏览器会话：销毁长驻 WebView（browser_close 工具）。
    pub(super) fn browser_session_stop() -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加 CDP 浏览器线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        env.call_static_method(class, "browserSessionStop", "()Z", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.browserSessionStop 失败: {error}")
            })?;
        Ok(())
    }

    /// CDP 浏览器会话：离屏截图到 PNG（View.draw 软件位图，不走 CDP——离屏
    /// WebView 无合成器帧）。阻塞至绘制完成（至多 20s）。
    pub(super) fn browser_session_screenshot(abs_path: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加 CDP 浏览器线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jpath = env.new_string(abs_path)?;
        let result = env
            .call_static_method(
                class,
                "browserSessionScreenshot",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.browserSessionScreenshot 失败: {error}")
            })?;
        if !result.z().unwrap_or(false) {
            return Err(anyhow!("截图失败（会话未启动或文件不可写）"));
        }
        Ok(())
    }

    /// 应用 GUI 是否在前台（MainActivity onResume/onPause 维护的标志）。
    pub(super) fn app_foreground() -> Result<bool> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加前台查询线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let result = env
            .call_static_method(class, "isAppForeground", "()Z", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.isAppForeground 失败: {error}")
            })?;
        Ok(result.z().unwrap_or(true))
    }

    /// 会话内点开工作区媒体：调 NativeBridge.openMedia（FileProvider 只读 URI
    ///  → 系统播放器/查看器）。
    pub(super) fn open_media(relative_path: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加打开媒体线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jpath = env.new_string(relative_path)?;
        let result = env
            .call_static_method(
                class,
                "openMedia",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.openMedia 失败: {error}")
            })?;
        if !result.z().unwrap_or(false) {
            return Err(anyhow!("系统未受理打开媒体请求（文件不存在或无可用应用）"));
        }
        Ok(())
    }

    /// 转发媒体到其它应用：NativeBridge.shareFile（ACTION_SEND + FileProvider
    /// 只读 URI → 系统分享面板，微信/QQ 等接收）。
    pub(super) fn share_file(relative_path: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加转发线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jpath = env.new_string(relative_path)?;
        let result = env
            .call_static_method(
                class,
                "shareFile",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.shareFile 失败: {error}")
            })?;
        if !result.z().unwrap_or(false) {
            return Err(anyhow!("系统未受理转发请求（文件不存在或无可用应用）"));
        }
        Ok(())
    }

    /// 项目工作目录文件的系统打开：暂存副本在 files 目录下
    /// （NativeBridge.openMediaUnderFiles，FileProvider config_root 覆盖）。
    pub(super) fn open_media_under_files(rel_under_files: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加打开媒体线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jpath = env.new_string(rel_under_files)?;
        let result = env
            .call_static_method(
                class,
                "openMediaUnderFiles",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.openMediaUnderFiles 失败: {error}")
            })?;
        if !result.z().unwrap_or(false) {
            return Err(anyhow!("系统未受理打开请求（暂存副本不存在或无可用应用）"));
        }
        Ok(())
    }

    /// 受控外部编辑快照：暂存副本在 files 目录下，以 ACTION_EDIT + 读写授权
    /// 交给系统编辑器（无编辑器时 NativeBridge 内回退只读 ACTION_VIEW）。
    pub(super) fn open_media_editable_under_files(rel_under_files: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加打开编辑快照线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jpath = env.new_string(rel_under_files)?;
        let result = env
            .call_static_method(
                class,
                "openMediaEditableUnderFiles",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.openMediaEditableUnderFiles 失败: {error}")
            })?;
        if !result.z().unwrap_or(false) {
            return Err(anyhow!(
                "系统未受理打开编辑快照请求（快照不存在或无可用应用）"
            ));
        }
        Ok(())
    }

    /// 项目工作目录文件的系统转发（NativeBridge.shareFileUnderFiles）。
    pub(super) fn share_file_under_files(rel_under_files: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加转发线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jpath = env.new_string(rel_under_files)?;
        let result = env
            .call_static_method(
                class,
                "shareFileUnderFiles",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.shareFileUnderFiles 失败: {error}")
            })?;
        if !result.z().unwrap_or(false) {
            return Err(anyhow!("系统未受理转发请求（暂存副本不存在或无可用应用）"));
        }
        Ok(())
    }

    /// 文档保存到系统下载目录（MediaStore.Downloads）。返回值约定同 saveToGallery。
    pub(super) fn save_to_downloads(abs_path: &str) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加保存线程到 JavaVM 失败")?;
        let class = native_bridge_class(&mut env)?;
        let jpath = env.new_string(abs_path)?;
        let value = env
            .call_static_method(
                class,
                "saveToDownloads",
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.saveToDownloads 失败: {error}")
            })?;
        let object = value.l()?;
        jstring_to_string(&mut env, object)
    }

    /// 纯文本分享到其它应用（微信/QQ 收为聊天文字）。
    pub(super) fn share_text(title: &str, text: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加分享线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jtitle = env.new_string(title)?;
        let jtext = env.new_string(text)?;
        let result = env
            .call_static_method(
                class,
                "shareText",
                "(Ljava/lang/String;Ljava/lang/String;)Z",
                &[
                    JValue::Object(&JObject::from(jtitle)),
                    JValue::Object(&JObject::from(jtext)),
                ],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.shareText 失败: {error}")
            })?;
        if !result.z().unwrap_or(false) {
            return Err(anyhow!("系统未受理分享请求（无可用分享目标）"));
        }
        Ok(())
    }

    /// 读系统剪贴板落盘到 dest_dir。返回 "ok:<文件名>" / "empty" / "error:<原因>"。
    pub(super) fn read_clipboard_to_file(dest_dir: &str) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加剪贴板线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jdir = env.new_string(dest_dir)?;
        let value = env
            .call_static_method(
                class,
                "readClipboardToFile",
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[JValue::Object(&JObject::from(jdir))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.readClipboardToFile 失败: {error}")
            })?;
        let object = value.l()?;
        jstring_to_string(&mut env, object)
    }

    /// 把文件以 FileProvider URI 写入系统剪贴板（文件管理器可粘贴）。
    pub(super) fn copy_file_to_clipboard(abs_path: &str) -> Result<()> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加剪贴板线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jpath = env.new_string(abs_path)?;
        let result = env
            .call_static_method(
                class,
                "copyFileToClipboard",
                "(Ljava/lang/String;)Z",
                &[JValue::Object(&JObject::from(jpath))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.copyFileToClipboard 失败: {error}")
            })?;
        if !result.z().unwrap_or(false) {
            return Err(anyhow!("写入系统剪贴板失败"));
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 采集（拍照/录视频/录音）与 whisper：NativeBridge 静态方法直调。
    // 错误消息在 Java 侧已字符串化（"error:<原因>"），这里透传给命令层。
    // ------------------------------------------------------------------

    /// JObject(JString) → Rust String（get_string 的借用期只在本函数内结束）。
    pub(super) fn jstring_to_string(env: &mut JNIEnv, object: JObject) -> Result<String> {
        let string = JString::from(object);
        let java_str = env.get_string(&string)?;
        Ok(java_str.into())
    }

    /// 单参数 String→String 的静态调用（SecureStore 加密/解密）。
    fn call_static_string1(name: &str, arg: &str) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .with_context(|| format!("附加 {name} 线程到 JavaVM 失败"))?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jarg = env.new_string(arg)?;
        let value = env
            .call_static_method(
                class,
                name,
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[JValue::Object(&JObject::from(jarg))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.{name} 失败: {error}")
            })?;
        let object = value
            .l()
            .with_context(|| format!("NativeBridge.{name} 返回值转换失败"))?;
        jstring_to_string(&mut env, object)
    }

    pub(super) fn secure_encrypt(plain: &str) -> Result<String> {
        call_static_string1("secureEncrypt", plain)
    }

    pub(super) fn secure_decrypt(data: &str) -> Result<String> {
        call_static_string1("secureDecrypt", data)
    }

    /// 严格解密（R28-08）：Java 侧解密失败返回 null（经 JNI 为 None）；
    /// 调用本身失败（JNI/类不可达）仍是 Err——结果文件领取据此区分
    /// 「确认无效」与「暂时不可用」。
    pub(super) fn secure_decrypt_strict(data: &str) -> Result<Option<String>> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加 secureDecryptStrict 线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let jarg = env.new_string(data)?;
        let value = env
            .call_static_method(
                class,
                "secureDecryptStrict",
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[JValue::Object(&JObject::from(jarg))],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.secureDecryptStrict 失败: {error}")
            })?;
        let object = value
            .l()
            .with_context(|| "NativeBridge.secureDecryptStrict 返回值转换失败")?;
        if object.is_null() {
            return Ok(None);
        }
        Ok(Some(jstring_to_string(&mut env, object)?))
    }

    fn call_static_string(name: &str, sig: &str, args: &[JValue]) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .with_context(|| format!("附加 {name} 线程到 JavaVM 失败"))?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let value = env
            .call_static_method(class, name, sig, args)
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.{name} 失败: {error}")
            })?;
        let object = value
            .l()
            .with_context(|| format!("NativeBridge.{name} 返回值转换失败"))?;
        jstring_to_string(&mut env, object)
    }

    pub(super) fn capture(kind: &str, request_id: &str) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加采集线程到 JavaVM 失败")?;
        let class = native_bridge_class(&mut env)?;
        let jkind = env.new_string(kind)?;
        let jrequest = env.new_string(request_id)?;
        let value = env
            .call_static_method(
                class,
                "capture",
                "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                &[
                    JValue::Object(&JObject::from(jkind)),
                    JValue::Object(&JObject::from(jrequest)),
                ],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.capture 失败: {error}")
            })?;
        let object = value.l()?;
        jstring_to_string(&mut env, object)
    }

    pub(super) fn record_start(keep_original: bool) -> Result<String> {
        call_static_string(
            "recordStart",
            "(Z)Ljava/lang/String;",
            &[JValue::Bool(keep_original.into())],
        )
    }

    pub(super) fn record_stop() -> Result<String> {
        call_static_string("recordStop", "()Ljava/lang/String;", &[])
    }

    pub(super) fn record_cancel() -> Result<bool> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加线程到 JavaVM 失败")?;
        let class = native_bridge_class(&mut env)?;
        let value = env
            .call_static_method(class, "recordCancel", "()Z", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.recordCancel 失败: {error}")
            })?;
        Ok(value.z()?)
    }

    pub(super) fn record_amplitude() -> Option<i32> {
        let mut env = JAVA_VM.get()?.attach_current_thread().ok()?;
        let class = native_bridge_class(&mut env).ok()?;
        // 连续采样时，及时释放附加线程上的类引用。
        let class = env.auto_local(class);
        let value = env
            .call_static_method(class, "recordAmplitude", "()I", &[])
            .map_err(|_| {
                let _ = env.exception_clear();
            })
            .ok()?;
        value.i().ok()
    }

    pub(super) fn record_haptic() -> Result<bool> {
        call_static_bool("recordHaptic")
    }

    pub(super) fn save_to_gallery(abs_path: &str, kind: &str) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加线程到 JavaVM 失败")?;
        let class = native_bridge_class(&mut env)?;
        let jpath = env.new_string(abs_path)?;
        let jkind = env.new_string(kind)?;
        let value = env
            .call_static_method(
                class,
                "saveToGallery",
                "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                &[
                    JValue::Object(&JObject::from(jpath)),
                    JValue::Object(&JObject::from(jkind)),
                ],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.saveToGallery 失败: {error}")
            })?;
        let object = value.l()?;
        jstring_to_string(&mut env, object)
    }

    pub(super) fn decode_to_wav(audio_abs: &str, wav_abs: &str) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加线程到 JavaVM 失败")?;
        let class = native_bridge_class(&mut env)?;
        let jaudio = env.new_string(audio_abs)?;
        let jwav = env.new_string(wav_abs)?;
        let value = env
            .call_static_method(
                class,
                "decodeToWav",
                "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                &[
                    JValue::Object(&JObject::from(jaudio)),
                    JValue::Object(&JObject::from(jwav)),
                ],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.decodeToWav 失败: {error}")
            })?;
        let object = value.l()?;
        jstring_to_string(&mut env, object)
    }

    pub(super) fn load_whisper_lib() -> Result<bool> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加线程到 JavaVM 失败")?;
        let class = native_bridge_class(&mut env)?;
        let value = env
            .call_static_method(class, "loadWhisperLib", "()Z", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.loadWhisperLib 失败: {error}")
            })?;
        Ok(value.z()?)
    }

    pub(super) fn whisper_transcribe(model: &str, wav: &str, lang: &str) -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加 whisper 线程到 JavaVM 失败")?;
        let class = native_bridge_class(&mut env)?;
        let jmodel = env.new_string(model)?;
        let jwav = env.new_string(wav)?;
        let jlang = env.new_string(lang)?;
        let value = env
            .call_static_method(
                class,
                "whisperTranscribe",
                "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                &[
                    JValue::Object(&JObject::from(jmodel)),
                    JValue::Object(&JObject::from(jwav)),
                    JValue::Object(&JObject::from(jlang)),
                ],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.whisperTranscribe 失败（库未加载或推理崩溃）: {error}")
            })?;
        let object = value.l()?;
        jstring_to_string(&mut env, object)
    }

    pub(super) fn whisper_model_download(urls: &[&str], dest_name: &str) -> Result<bool> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加线程到 JavaVM 失败")?;
        let class = native_bridge_class(&mut env)?;
        let empty = env.new_string("")?;
        let array = env
            .new_object_array(urls.len() as i32, "java/lang/String", empty)
            .context("创建 URL 数组失败")?;
        for (i, url) in urls.iter().enumerate() {
            let jurl = env.new_string(url)?;
            env.set_object_array_element(&array, i as i32, jurl)?;
        }
        let jdest = env.new_string(dest_name)?;
        let value = env
            .call_static_method(
                class,
                "downloadWhisperModel",
                "([Ljava/lang/String;Ljava/lang/String;)Z",
                &[
                    JValue::Object(&JObject::from(array)),
                    JValue::Object(&JObject::from(jdest)),
                ],
            )
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.downloadWhisperModel 失败: {error}")
            })?;
        Ok(value.z()?)
    }

    /// 协作中断（超时处置层 2 的路线 B）：调桥模块的 `interrupt_main()`。
    pub(super) fn interrupt_python() {
        let run = || -> Result<()> {
            let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
            let bridge = PYTHON_BRIDGE
                .get_or_init(|| Mutex::new(None))
                .lock()
                .map_err(|_| anyhow!("PythonRuntime JNI 状态锁已中毒"))?
                .clone()
                .ok_or_else(|| anyhow!("PythonRuntime 尚未注册"))?;
            let mut env = vm
                .attach_current_thread()
                .context("附加中断线程到 JavaVM 失败")?;
            env.call_method(bridge.as_obj(), "interruptScript", "()Z", &[])
                .map_err(|error| {
                    let _ = env.exception_clear();
                    anyhow!("调用 APK Python 中断入口失败: {error}")
                })?;
            Ok(())
        };
        if let Err(error) = run() {
            tracing::warn!(%error, "向 APK Python 运行时注入中断失败（继续按超时处置）");
        }
    }

    pub(super) fn web_login_pid() -> Option<i32> {
        let mut env = JAVA_VM.get()?.attach_current_thread().ok()?;
        let class = native_bridge_class(&mut env).ok()?;
        let value = env
            .call_static_method(class, "webLoginPid", "()I", &[])
            .map_err(|_| {
                let _ = env.exception_clear();
            })
            .ok()?;
        let pid = value.i().ok()?;
        (pid >= 0).then_some(pid)
    }

    // ------------------------------------------------------------------
    // 保活引导（NativeBridge.keepAlive* → KeepAliveGuide），见 crate::keep_alive。
    // ------------------------------------------------------------------

    fn call_static_bool(name: &str) -> Result<bool> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .with_context(|| format!("附加 {name} 线程到 JavaVM 失败"))?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let value = env
            .call_static_method(class, name, "()Z", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.{name} 失败: {error}")
            })?;
        Ok(value.z()?)
    }

    /// 保活状态 JSON（Java 无 application context 时返回 null → 报错而非空串）。
    pub(super) fn keep_alive_status() -> Result<String> {
        let vm = JAVA_VM.get().ok_or_else(|| anyhow!("JavaVM 尚未初始化"))?;
        let mut env = vm
            .attach_current_thread()
            .context("附加保活查询线程到 JavaVM 失败")?;
        let class =
            native_bridge_class(&mut env).map_err(|e| anyhow!("获取 NativeBridge 类失败: {e}"))?;
        let value = env
            .call_static_method(class, "keepAliveStatus", "()Ljava/lang/String;", &[])
            .map_err(|error| {
                let _ = env.exception_clear();
                anyhow!("调用 NativeBridge.keepAliveStatus 失败: {error}")
            })?;
        let object = value.l()?;
        if object.is_null() {
            return Err(anyhow!("应用未就绪（宿主上下文未初始化，稍后重试）"));
        }
        jstring_to_string(&mut env, object)
    }

    pub(super) fn keep_alive_request_battery_whitelist() -> Result<bool> {
        call_static_bool("keepAliveRequestBatteryWhitelist")
    }

    pub(super) fn keep_alive_open_oem_settings() -> Result<bool> {
        call_static_bool("keepAliveOpenOemSettings")
    }

    /// 当前网络是否按流量计费（`ConnectivityManager.isActiveNetworkMetered`），见
    /// [`crate::network_metered`]。
    pub(super) fn network_metered() -> Result<bool> {
        call_static_bool("isNetworkMetered")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn web_login_cold_start_retries_stale_abort_but_not_every_poll() {
        use std::time::{Duration, SystemTime};
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("weblogin-old.abort");
        assert!(foreign_abort_due(&marker, SystemTime::now()));
        fs::write(&marker, "abort=1\n").unwrap();
        let written = fs::metadata(&marker).unwrap().modified().unwrap();
        assert!(!foreign_abort_due(
            &marker,
            written + Duration::from_millis(100)
        ));
        assert!(foreign_abort_due(&marker, written + Duration::from_secs(1)));
    }

    #[test]
    fn web_login_cold_start_distinguishes_reused_pid_from_live_or_unverified_login() {
        let host = std::process::id() as i32;
        let recorded = if host == 1234 { 1235 } else { 1234 };
        assert!(!may_be_login_process(host, None));
        assert!(!may_be_login_process(recorded, Some(0)));
        assert!(!may_be_login_process(recorded, Some(host)));
        assert!(may_be_login_process(recorded, Some(recorded)));
        assert!(may_be_login_process(recorded, None));
    }

    /// 进程级 skill 版本缓存是全局状态：读写它的测试必须串行（测试默认并行）。
    /// 模块级 static，供本文件内所有触碰缓存的测试共用。
    static VERSION_CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_version_cache() -> std::sync::MutexGuard<'static, ()> {
        VERSION_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn runtime_heartbeat_expires_after_stale_threshold() {
        assert!(!heartbeat_is_fresh(1_000, 0));
        assert!(heartbeat_is_fresh(151_000, 1_000));
        assert!(!heartbeat_is_fresh(151_001, 1_000));
        assert!(!heartbeat_is_fresh(999, 1_000));
    }

    #[test]
    fn read_config_file_treats_blank_as_missing_and_does_not_throw() {
        // 磁盘空白（外部进程恰好在 Java 读完后截断）：按缺失处理——启动参数里的
        // 非空 toml_config 继续装配，且绝不写回空白文件（from_toml_purging_legacy
        // 以磁盘内容为 CAS 基线，磁盘已变就放弃写入）。
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rclaw.toml");
        assert!(
            read_config_file(&path).unwrap().is_none(),
            "NotFound → None"
        );
        std::fs::write(&path, "   \r\n\t").unwrap();
        assert!(
            read_config_file(&path).unwrap().is_none(),
            "空白 → None（与缺失同语义），且不抛错"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "   \r\n\t",
            "读取绝不改写文件"
        );
        std::fs::write(&path, "[llm]\nprovider = \"x\"\n").unwrap();
        assert_eq!(
            read_config_file(&path).unwrap(),
            Some("[llm]\nprovider = \"x\"\n".to_string())
        );
    }

    // 断言依赖 POSIX 绝对路径语义（/data/user/0/... 判定与 join 分隔符），
    // Windows 宿主跑不了——私有路径切换在真机（unix）上验证。
    #[test]
    #[cfg(unix)]
    fn complete_app_toml_maps_all_sections_and_switches_to_private_paths() {
        // 本测试会走 resolve_android_config → 读进程级版本缓存；与写缓存的测试串行。
        let _guard = lock_version_cache();
        let toml = r#"
[agent]
base_dir = 'D:\\desktop\\rclaw'
session_compression = true
compression_protect_first = 2
compression_keep_recent = 6
compression_summary_max_tokens = 12000
auto_memory = true
auto_evolve = true
auto_review_tooled = false
auto_review_max_iters = 9
memory_review_nudge_interval = 7
skill_review_nudge_interval = 11

[llm]
provider = "zhipu"
model = "glm-4.5-flash"
stream = true
max_tokens = 8192
max_tool_calls = 24

[[llm.providers]]
name = "zhipu"
base_url = "https://open.bigmodel.cn/api/paas/v4"
api_key = "test-key"
model = "glm-4.5-flash"
auth = "bearer"
reasoning_field = "reasoning_content"
max_tokens_key = "max_tokens"
context_length = 131072
supports_tool_choice = false

[mcp]
auto_start = true
startup_timeout_secs = 19
call_timeout_secs = 31

[mcp.servers.gbrain]
enabled = false
auto_start = true
command = "desktop-gbrain"
args = ["--stdio"]
cwd = 'D:\\desktop\\gbrain'
startup_timeout_secs = 23
call_timeout_secs = 37

[mcp.servers.gbrain.env]
GBRAIN_DIR = 'D:\\desktop\\gbrain-data'
GBRAIN_DB_PATH = 'D:\\desktop\\gbrain-data\\brain.db'
GBRAIN_KB_ENABLED = "true"

[weixin]
enabled = false
token = "wx"
api_base = "https://ilinkai.weixin.qq.com"

[napcat]
enabled = false
ws_url = "ws://127.0.0.1:3001"
access_token = "napcat"
allow_from = "10001"
allow_groups = "20001"
block_from = "10002"
max_from = "123"
group_response_mode = "at_only"
heartbeat_interval_sec = 41
reconnect_delay_sec = 6

[web_search]
enabled = false
order = ["tavily", "zhipu"]
fallback = true
read_top = 2
total_timeout_secs = 47

[web_search.zhipu]
enabled = true
api_key = "web-key"

[web_search.tavily]
enabled = true
api_keys = ["tavily-key"]
max_results = 8
search_depth = "advanced"

[cron]
check_interval_sec = 17

[heartbeat]
interval_sec = 29

[log]
console = true
console_level = "debug"
file = true
file_level = "info"
dir = "custom-logs"
file_name = "agent.log"
"#;
        let launch = AndroidConfig {
            files_dir: "/data/user/0/ai.rclaw.app/files".into(),
            toml_config: Some(toml.into()),
            skill_configs: HashMap::from([(
                "glm-master-skill/config.toml".into(),
                "[zhipu]\napi_key = \"skill-key\"\n".into(),
            )]),
            ..AndroidConfig::default()
        };
        let resolved = resolve_android_config(launch).unwrap();
        assert!(resolved.config.agent.auto_evolve);
        assert_eq!(resolved.config.agent.auto_review_tooled, Some(false));
        assert_eq!(resolved.config.agent.auto_review_max_iters, 9);
        assert_eq!(resolved.config.agent.memory_review_nudge_interval, 7);
        assert_eq!(resolved.config.agent.skill_review_nudge_interval, 11);
        assert_eq!(resolved.config.llm.max_tool_calls, 24);
        assert!(!resolved.config.llm.providers[0].supports_tool_choice);
        assert_eq!(resolved.config.cron.check_interval_sec, 17);
        assert_eq!(resolved.config.heartbeat.interval_sec, 29);
        assert_eq!(resolved.config.web_search.read_top, 2);
        assert_eq!(resolved.config.web_search.total_timeout_secs, 47);
        // 启动迁移把 deepseek 补进显式 order（canonical 顺序在 zhipu 之前），
        // 并补一个默认停用的子表。
        assert_eq!(
            resolved.config.web_search.order,
            vec!["tavily", "deepseek", "zhipu"]
        );
        let deepseek_search = resolved.config.web_search.deepseek.as_ref().unwrap();
        assert!(!deepseek_search.enabled);
        assert_eq!(resolved.config.napcat.allow_from.as_deref(), Some("10001"));
        assert_eq!(
            resolved.config.napcat.allow_groups.as_deref(),
            Some("20001")
        );
        assert_eq!(resolved.config.napcat.block_from.as_deref(), Some("10002"));
        assert_eq!(resolved.config.napcat.heartbeat_interval_sec, 41);
        assert_eq!(resolved.config.napcat.reconnect_delay_sec, 6);
        assert_eq!(
            Path::new(&resolved.config.agent.base_dir),
            Path::new("/data/user/0/ai.rclaw.app/files/rclaw")
        );
        assert_eq!(
            resolved.workspace_dir,
            Path::new(&resolved.config.agent.base_dir)
        );
        assert_eq!(
            Path::new(&resolved.config.log.dir),
            Path::new("/data/user/0/ai.rclaw.app/files/rclaw/custom-logs")
        );
        assert_eq!(resolved.config.log.file_name, "agent.log");
        assert_eq!(
            resolved.skill_configs_dir,
            Path::new("/data/user/0/ai.rclaw.app/no_backup/rclaw-skill-configs")
        );
        assert_eq!(resolved.skill_configs.len(), 1);
        let gbrain = resolved.config.mcp.servers.get("gbrain").unwrap();
        assert!(!gbrain.enabled);
        assert_eq!(
            gbrain.env.get("GBRAIN_KB_ENABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(configured_gbrain_call_timeout(&resolved), None);

        let mut enabled = resolved;
        enabled.config.mcp.auto_start = true;
        {
            let gbrain = enabled.config.mcp.servers.get_mut("gbrain").unwrap();
            gbrain.enabled = true;
            gbrain.auto_start = None;
        }
        // startup_timeout_secs 的映射直接断言（原 configured_startup_timeout
        // 随 v0.2.0 host 线程路径删除，v2 装配不再消费该值）。
        assert_eq!(
            enabled
                .config
                .mcp
                .servers
                .get("gbrain")
                .unwrap()
                .startup_timeout_secs,
            Some(23)
        );
        assert_eq!(
            configured_gbrain_call_timeout(&enabled),
            Some(Duration::from_secs(37))
        );
        enabled
            .config
            .mcp
            .servers
            .get_mut("gbrain")
            .unwrap()
            .auto_start = Some(false);
        assert_eq!(configured_gbrain_call_timeout(&enabled), None);
    }

    #[test]
    fn safe_file_name_accepts_only_one_normal_component() {
        assert_eq!(safe_file_name("agent.log", "rclaw.log"), "agent.log");
        assert_eq!(safe_file_name(".", "rclaw.log"), "rclaw.log");
        assert_eq!(safe_file_name("../agent.log", "rclaw.log"), "rclaw.log");
        assert_eq!(safe_file_name("logs/agent.log", "rclaw.log"), "rclaw.log");
    }

    #[test]
    fn skill_configs_accept_only_known_config_files_and_replace_installed_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("skills");
        fs::create_dir_all(destination.join("demo")).unwrap();
        fs::write(destination.join("demo/config.toml"), "api_key = \"\"\n").unwrap();
        let configs = HashMap::from([(
            "demo/config.toml".to_string(),
            "api_key = \"private\"\n".to_string(),
        )]);
        apply_skill_configs(&configs, &destination).unwrap();
        assert_eq!(
            fs::read_to_string(destination.join("demo/config.toml")).unwrap(),
            "api_key = \"private\"\n"
        );

        for invalid in [
            "config.toml",
            "../config.toml",
            "demo/script.py",
            "demo\\config.toml",
            "/demo/config.toml",
        ] {
            assert!(
                validate_skill_config_relative_path(invalid).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn bundled_skill_merge_updates_pristine_files_and_preserves_user_edits() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let baseline = temp.path().join("baseline");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("pristine.py"), "v1").unwrap();
        fs::write(source.join("custom.py"), "v1").unwrap();
        install_bundled_skills(&source, &destination, &baseline).unwrap();

        fs::write(destination.join("custom.py"), "user edit").unwrap();
        fs::write(source.join("pristine.py"), "v2").unwrap();
        fs::write(source.join("custom.py"), "v2").unwrap();
        install_bundled_skills(&source, &destination, &baseline).unwrap();

        assert_eq!(
            fs::read_to_string(destination.join("pristine.py")).unwrap(),
            "v2"
        );
        assert_eq!(
            fs::read_to_string(destination.join("custom.py")).unwrap(),
            "user edit"
        );
        assert_eq!(
            fs::read_to_string(baseline.join("custom.py")).unwrap(),
            "v2"
        );

        fs::remove_file(source.join("pristine.py")).unwrap();
        fs::remove_file(source.join("custom.py")).unwrap();
        install_bundled_skills(&source, &destination, &baseline).unwrap();
        assert!(!destination.join("pristine.py").exists());
        assert_eq!(
            fs::read_to_string(destination.join("custom.py")).unwrap(),
            "user edit"
        );
        assert!(!baseline.join("pristine.py").exists());
        assert!(!baseline.join("custom.py").exists());
    }

    #[test]
    fn bundled_skill_merge_handles_file_directory_shape_changes() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let baseline = temp.path().join("baseline");
        fs::create_dir_all(&source).unwrap();

        fs::write(source.join("pristine"), "v1").unwrap();
        fs::write(source.join("custom"), "v1").unwrap();
        install_bundled_skills(&source, &destination, &baseline).unwrap();
        fs::write(destination.join("custom"), "user edit").unwrap();

        fs::remove_file(source.join("pristine")).unwrap();
        fs::remove_file(source.join("custom")).unwrap();
        fs::create_dir_all(source.join("pristine")).unwrap();
        fs::create_dir_all(source.join("custom")).unwrap();
        fs::write(source.join("pristine/entry.py"), "v2").unwrap();
        fs::write(source.join("custom/entry.py"), "v2").unwrap();
        install_bundled_skills(&source, &destination, &baseline).unwrap();

        assert_eq!(
            fs::read_to_string(destination.join("pristine/entry.py")).unwrap(),
            "v2"
        );
        assert_eq!(
            fs::read_to_string(destination.join("custom")).unwrap(),
            "user edit"
        );
        assert_eq!(
            fs::read_to_string(baseline.join("custom/entry.py")).unwrap(),
            "v2"
        );

        fs::remove_dir_all(source.join("pristine")).unwrap();
        fs::remove_dir_all(source.join("custom")).unwrap();
        fs::write(source.join("pristine"), "v3").unwrap();
        fs::write(source.join("custom"), "v3").unwrap();
        install_bundled_skills(&source, &destination, &baseline).unwrap();

        assert_eq!(
            fs::read_to_string(destination.join("pristine")).unwrap(),
            "v3"
        );
        assert_eq!(
            fs::read_to_string(destination.join("custom")).unwrap(),
            "user edit"
        );
        assert_eq!(fs::read_to_string(baseline.join("custom")).unwrap(), "v3");
    }
    #[test]
    fn effective_bundled_skills_version_prefers_launch_then_cached() {
        // launch 优先于缓存
        assert_eq!(
            effective_bundled_skills_version(Some("111"), Some("222")),
            Some("111".to_string())
        );
        // launch 为空白时取缓存
        assert_eq!(
            effective_bundled_skills_version(Some("  "), Some("222")),
            Some("222".to_string())
        );
        // 两者皆空 = None
        assert_eq!(effective_bundled_skills_version(Some(""), None), None);
        assert_eq!(effective_bundled_skills_version(None, Some("  ")), None);
        assert_eq!(effective_bundled_skills_version(None, None), None);
    }

    #[test]
    fn bundled_skills_version_cache_overwrites() {
        // 进程级 RwLock：本测试会改全局状态，与其它读缓存的测试串行（测试默认并行）。
        let _guard = lock_version_cache();
        set_bundled_skills_version(Some("100".into()));
        assert_eq!(cached_bundled_skills_version().as_deref(), Some("100"));
        // 空串 = 清除
        set_bundled_skills_version(Some("   ".into()));
        assert_eq!(cached_bundled_skills_version(), None);
        set_bundled_skills_version(Some("200".into()));
        assert_eq!(cached_bundled_skills_version().as_deref(), Some("200"));
        set_bundled_skills_version(None);
        assert_eq!(cached_bundled_skills_version(), None);
    }

    #[test]
    fn android_config_toml_without_version_field_defaults_to_none() {
        // 旧启动 JSON（无 bundled_skills_version）反序列化不受 deny_unknown_fields 影响
        let launch: AndroidConfig = serde_json::from_str(r#"{"files_dir":"/data"}"#).unwrap();
        assert_eq!(launch.bundled_skills_version, None);
        let launch: AndroidConfig =
            serde_json::from_str(r#"{"files_dir":"/data","bundled_skills_version":"42"}"#).unwrap();
        assert_eq!(launch.bundled_skills_version.as_deref(), Some("42"));
    }
}

/// 默认数据根是否可被旧树整体替换：不存在，或只含 R17/R18 遗留的安装见证
/// （没有 state.sqlite、没有会话/记忆/技能等用户状态）。两棵有效树时不动。
/// 安装见证的严格形态：本程序只写这四个字段（`deny_unknown_fields` 拒绝用户
/// 追加内容的自制同名 JSON，R21 P1-03）。
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ApkInstallWitness {
    last_update_time_ms: i64,
    first_install_time_ms: i64,
    source_dir: String,
    package: String,
}

/// 见证文件是否可证实为本程序的安装记录（普通文件 + 小文件 + 四字段自洽）。
fn apk_install_witness_ok(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return false;
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(witness) = serde_json::from_str::<ApkInstallWitness>(&raw) else {
        return false;
    };
    witness.package == "ai.rclaw.app"
        && witness.last_update_time_ms > 0
        && witness.first_install_time_ms > 0
        && witness.last_update_time_ms >= witness.first_install_time_ms
        && !witness.source_dir.is_empty()
        && witness.source_dir.contains("ai.rclaw.app")
}

/// 默认根是否只含**已知的安装见证文件名**（普通文件；不校验内容）。
///
/// 内容校验拆到 [`default_base_has_valid_witness`]：只有半写 `.tmp` 时不能让
/// 调用方误以为「不可搬移 = 用户内容」而继续初始化第二套状态（R22 P1-03）。
fn default_base_known_only(path: &std::path::Path) -> bool {
    if !path.exists() {
        return true;
    }
    if path.join("state.sqlite").exists() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let Ok(file_type) = entry.file_type() else {
            return false;
        };
        // 符号链接不做跟随/删除判断：保留原状（fail closed）。
        if !file_type.is_file() {
            return false;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name != "state.apk_install.json" && name != "state.apk_install.json.tmp" {
            return false;
        }
        // 名称已是已知见证名；内容在 default_base_has_valid_witness 统一校验。
    }
    true
}

/// 默认根里是否有**可证实的最终安装见证**（`state.apk_install.json`）。
///
/// 只有 `.tmp`（半写/未替换）或内容不合法时返回 false：调用方必须 fail closed，
/// 不能继续在默认根装配（R22 P1-03）。
fn default_base_has_valid_witness(path: &std::path::Path) -> bool {
    apk_install_witness_ok(&path.join("state.apk_install.json"))
}

/// 默认根是否是真正空目录（无任何条目）。
fn default_base_is_empty(path: &std::path::Path) -> bool {
    std::fs::read_dir(path)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false)
}

/// 清掉已验证的安装见证空壳：只删已知见证名（最终见证要求内容可证实，`.tmp`
/// 允许半写），再 `remove_dir` 确认已空。
fn clear_default_base_shell(path: &std::path::Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !entry.file_type()?.is_file() {
            return Err(std::io::Error::other("默认根包含非普通文件"));
        }
        if name == "state.apk_install.json" {
            if !apk_install_witness_ok(&entry.path()) {
                return Err(std::io::Error::other("最终安装见证内容不可证实"));
            }
        } else if name != "state.apk_install.json.tmp" {
            return Err(std::io::Error::other("默认根包含未知内容"));
        }
        std::fs::remove_file(entry.path())?;
    }
    // remove_dir 只在目录确已为空时成功；失败 = 期间出现新内容 → 保留原状。
    std::fs::remove_dir(path)
}
