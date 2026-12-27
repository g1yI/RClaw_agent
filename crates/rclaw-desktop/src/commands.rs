//! Tauri command 层：前端与核心之间的唯一通道。
//!
//! 命令面刻意保持最小——对话消息（含斜杠命令）统一走 inbound 总线，
//! 配置类操作（/search 等）复用既有 slash 管道；模型/思考强度走独立的 chat_* 命令。
//! 多会话以 chat_id 区分（同一 desktop 通道，TurnManager 按 (channel, chat_id)
//! 各自维护活动 turn）；归档 = `state.sqlite` 里的 `archived_at` 标记（消息不动）。

use rclaw_tools::files::is_dos_device_name;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::agent::{self, is_valid_chat_id, CHANNEL_DESKTOP};
use crate::home;
use crate::state::AppState;
use crate::wizard::{self, WizardParams};

#[cfg(any(test, all(target_os = "android", feature = "apk-host")))]
mod apk_update;
pub mod documents;
/// 多端同步：设置面板、会话包、配对码与扫码、附件占位（`docs/multi-device-sync.md`）。
pub mod sync;

// ---------------------------------------------------------------------------
// 检查更新：GitHub releases（安卓装 APK、Windows 换单文件 exe，应用内直接
// 下载并触发安装；进度经 update_progress 事件推给前端）。
// ---------------------------------------------------------------------------

/// 仓库 coordinates：releases 以 GitHub Release 发布（tag 形如 v2.5.7）。
/// 注意 /releases/latest 只返回正式 release（不含 prerelease）——CI 每次推送
/// 发布的 nightly 是 prerelease，不参与更新检查；发正式版走「升版本号 + 打
/// 正式 tag」（见 .github/workflows/release.yml 注释）。
const UPDATE_REPO_API: &str = "https://api.github.com/repos/sky6776/RClaw_agent/releases/latest";

/// 检查更新结果。
#[derive(Debug, Serialize)]
pub struct UpdateInfo {
    /// 当前运行版本。
    pub current: String,
    /// 最新发布版本（查询失败为 None）。
    pub latest: Option<String>,
    /// 最新版发布页 URL。
    pub url: Option<String>,
    /// 发布说明（release body，截断到 2000 字符）。
    pub notes: Option<String>,
    /// 查询失败原因（latest 为 None 时给出）。
    pub error: Option<String>,
}

/// `v?x.y.z` → (x, y, z) 数值段（解析失败的段按 0 处理）。
fn parse_version(text: &str) -> Vec<u64> {
    text.trim()
        .trim_start_matches('v')
        .trim_start_matches('V')
        .split('.')
        .map(|part| part.trim().parse().unwrap_or(0))
        .collect()
}

/// 段落数值比较：left > right 返回 Greater。
fn version_cmp(left: &[u64], right: &[u64]) -> std::cmp::Ordering {
    let len = left.len().max(right.len());
    for i in 0..len {
        let l = left.get(i).copied().unwrap_or(0);
        let r = right.get(i).copied().unwrap_or(0);
        if l != r {
            return l.cmp(&r);
        }
    }
    std::cmp::Ordering::Equal
}

/// 查询 GitHub 最新 release 并与当前版本比较。网络失败不报错——返回
/// `error` 字段由前端展示（检查更新是用户主动动作，失败要可见而非静默）。
#[tauri::command]
pub async fn update_check(app: AppHandle) -> Result<UpdateInfo, String> {
    let current = app.package_info().version.to_string();
    let client = reqwest::Client::builder()
        .user_agent(concat!("RClaw/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("HTTP 客户端构建失败: {e}"))?;
    let response = client
        .get(UPDATE_REPO_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            return Ok(UpdateInfo {
                current,
                latest: None,
                url: None,
                notes: None,
                error: Some(format!("网络请求失败: {error}")),
            });
        }
    };
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        // releases/latest 在仓库没有任何 Release 时返回 404——这是正常初期状态。
        return Ok(UpdateInfo {
            current,
            latest: None,
            url: None,
            notes: None,
            error: Some("仓库还没有发布过版本".into()),
        });
    }
    if !response.status().is_success() {
        return Ok(UpdateInfo {
            current,
            latest: None,
            url: None,
            notes: None,
            error: Some(format!("GitHub 返回 {}", response.status())),
        });
    }
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
        html_url: String,
        #[serde(default)]
        body: Option<String>,
    }
    let release: Release = response
        .json()
        .await
        .map_err(|e| format!("解析 release JSON 失败: {e}"))?;
    let latest = release.tag_name.trim_start_matches('v').to_string();
    let has_newer = version_cmp(&parse_version(&latest), &parse_version(&current))
        == std::cmp::Ordering::Greater;
    let mut notes = release.body;
    if let Some(body) = notes.as_mut() {
        // 发布说明是外部输入且多为中文：`String::truncate` 落在多字节字符中间会 panic，
        // 先退到字符边界再截断。
        let mut end = body.len().min(2000);
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        body.truncate(end);
    }
    Ok(UpdateInfo {
        current,
        latest: if has_newer { Some(latest) } else { None },
        url: Some(release.html_url),
        notes,
        error: None,
    })
}

/// 应用内更新对应的发布资产基础名（release.yml 在基础名后追加版本号）：
/// 安卓装 APK，Windows 换单文件 exe。按前缀匹配以兼容旧版不带版本号的文件名。
#[cfg(all(target_os = "android", feature = "apk-host"))]
const UPDATE_ASSET_PREFIX: &str = "RClaw-android-arm64";
#[cfg(all(target_os = "android", feature = "apk-host"))]
const UPDATE_ASSET_EXTENSION: &str = ".apk";
#[cfg(all(target_os = "android", feature = "apk-host"))]
const UPDATE_ASSET_DEST: &str = "RClaw-update.apk";
#[cfg(not(all(target_os = "android", feature = "apk-host")))]
const UPDATE_ASSET_PREFIX: &str = "RClaw-desktop-win64";
#[cfg(not(all(target_os = "android", feature = "apk-host")))]
const UPDATE_ASSET_EXTENSION: &str = ".exe";
#[cfg(not(all(target_os = "android", feature = "apk-host")))]
const UPDATE_ASSET_DEST: &str = "RClaw-update.exe";

/// 下载平台对应的最新版资产并触发安装。安卓把 APK 落到 FileProvider 暴露的
/// files/update/ 下再拉起系统安装器（系统弹窗确认，REQUEST_INSTALL_PACKAGES）；
/// Windows 把 exe 落到临时目录后写自替换脚本（等本进程退出 → 覆盖 → 重启 →
/// 自删）并脱离启动，随后本进程退出。进度经 `update_progress` 事件推送
/// （`{phase:"download"|"install", received, total}`）。
#[tauri::command]
pub async fn update_download_install(app: AppHandle) -> Result<(), String> {
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    let _update = apk_update::begin()?;
    let current = app.package_info().version.to_string();
    let client = reqwest::Client::builder()
        .user_agent(concat!("RClaw/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(30 * 60))
        .build()
        .map_err(|e| format!("HTTP 客户端构建失败: {e}"))?;
    let response = client
        .get(UPDATE_REPO_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("网络请求失败: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("GitHub 返回 {}", response.status()));
    }
    #[derive(serde::Deserialize)]
    struct Asset {
        name: String,
        browser_download_url: String,
        #[serde(default)]
        size: u64,
    }
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
        assets: Vec<Asset>,
    }
    let release: Release = response
        .json()
        .await
        .map_err(|e| format!("解析 release JSON 失败: {e}"))?;
    let latest = release.tag_name.trim_start_matches('v').to_string();
    if version_cmp(&parse_version(&latest), &parse_version(&current)) != std::cmp::Ordering::Greater
    {
        return Err(format!("当前已是最新版本 v{current}"));
    }
    let found = release
        .assets
        .iter()
        .find(|a| {
            a.name.starts_with(UPDATE_ASSET_PREFIX) && a.name.ends_with(UPDATE_ASSET_EXTENSION)
        })
        .ok_or_else(|| {
            format!(
                "最新版 v{latest} 未发布 {UPDATE_ASSET_PREFIX}*{UPDATE_ASSET_EXTENSION} 资产（旧版打包格式？），请前往发布页手动下载"
            )
        })?;
    let asset_url = found.browser_download_url.clone();
    let asset_size = found.size;

    #[cfg(all(target_os = "android", feature = "apk-host"))]
    let dest = {
        let ctx = rclaw_android::host_context()
            .ok_or_else(|| "应用未就绪（宿主上下文未初始化，稍后重试）".to_string())?;
        let dir = ctx.files_dir.join("update");
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("创建更新目录失败: {e}"))?;
        // 仅清理上次的安装包和进程被杀后可能残留的下载临时文件。
        if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name == UPDATE_ASSET_DEST
                    || (name.starts_with("RClaw-update-") && name.ends_with(".part"))
                {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }
        dir.join(UPDATE_ASSET_DEST)
    };
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    let dest = {
        let dir = std::env::temp_dir().join(format!(
            "rclaw-update-{}",
            chrono::Utc::now().timestamp_millis()
        ));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("创建更新目录失败: {e}"))?;
        dir.join(UPDATE_ASSET_DEST)
    };

    download_update_asset(&app, &client, &asset_url, asset_size, &dest).await?;

    let _ = app.emit(
        "update_progress",
        serde_json::json!({ "phase": "install", "received": asset_size, "total": asset_size }),
    );
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        // 系统安装器对「同包名不同签名」只报「软件包与现有软件包存在冲突」，
        // 用户看不出原因（也容易去卸载重装→本地配置全丢）。下载完先在本地
        // 校验签名/包名/versionCode：不通过就删包并返回可操作的中文原因。
        match rclaw_android::verify_update_apk(dest.to_string_lossy().as_ref()) {
            Ok(reason) if reason == "ok" => {}
            Ok(reason) => {
                let _ = tokio::fs::remove_file(&dest).await;
                return Err(reason);
            }
            Err(error) => {
                // 预检通道本身失败（JNI 桥异常等）不阻断：交回系统安装器兜底。
                tracing::warn!("更新包签名预检失败，跳过: {error}");
            }
        }
        rclaw_android::install_update(dest.to_string_lossy().as_ref())
            .map_err(|e| format!("拉起系统安装器失败: {e}"))?;
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        let state = app.state::<AppState>();
        let base = state
            .layout()
            .map(|layout| layout.base)
            .unwrap_or_else(|| state.home.join("agent"));
        spawn_windows_self_update(&dest, &base, &latest)?;
        // 脚本已脱离启动，本进程退出后由它完成换文件 + 重启。
        app.exit(0);
    }
    Ok(())
}

/// 流式下载资产到 `dest` 并推下载进度。
async fn download_update_asset(
    app: &AppHandle,
    client: &reqwest::Client,
    url: &str,
    total: u64,
    dest: &std::path::Path,
) -> Result<(), String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("下载请求失败: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("下载请求返回 {}", response.status()));
    }
    let progress = |received: u64, total: u64| {
        let _ = app.emit(
            "update_progress",
            serde_json::json!({ "phase": "download", "received": received, "total": total }),
        );
    };
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    apk_update::save(response, total, dest, progress).await?;
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    save_desktop_update(response, total, dest, progress).await?;
    Ok(())
}

#[cfg(not(all(target_os = "android", feature = "apk-host")))]
async fn save_desktop_update(
    mut response: reqwest::Response,
    total: u64,
    dest: &std::path::Path,
    progress: impl Fn(u64, u64),
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("创建下载文件失败: {e}"))?;
    let mut received: u64 = 0;
    let step = total / 100 + 1;
    let mut next_emit = step;
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|e| format!("下载中断: {e}"))?;
        let Some(chunk) = chunk else { break };
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("写入下载文件失败: {e}"))?;
        received += chunk.len() as u64;
        if received >= next_emit {
            progress(received, total);
            next_emit = received.saturating_add(step);
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("刷写下载文件失败: {e}"))?;
    if total != 0 && received != total {
        return Err(format!("下载不完整：{received}/{total} 字节"));
    }
    Ok(())
}

/// Windows 自替换：写 cmd 脚本（ASCII 指令 + `chcp 65001` 兼容非 ASCII 路径；
/// 等待用 ping——脚本以 DETACHED 启动无控制台，`timeout /t` 会因无 stdin 失败），
/// 脱离启动后由它等本进程退出 → move 覆盖 → 重启 → 自删。
#[cfg(not(all(target_os = "android", feature = "apk-host")))]
fn spawn_windows_self_update(
    new_exe: &std::path::Path,
    base: &std::path::Path,
    release: &str,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let current = std::env::current_exe().map_err(|e| format!("定位当前程序失败: {e}"))?;
    let image = current
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("rclaw-desktop.exe");
    let script_path = new_exe.with_extension("update.cmd");
    // C2（§8.15，R21 P0-01）：升级交接——绑定规范数据根与本次发布，供新宿主在
    // 停旧扫描之外取得「这次启动来自一次受控升级」的证据。实际停旧/抑制重启由
    // 下面脚本完成：先 taskkill 独立 CLI/服务，再在迁移提交前循环杀死重启。
    let canonical = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
    let handoff_path = canonical.join("state.migration.handoff.json");
    let handoff = serde_json::json!({
        "format": 1,
        "base_dir": canonical.to_string_lossy(),
        "target_version": release,
        "issued_at_ms": chrono::Utc::now().timestamp_millis(),
    })
    .to_string();
    std::fs::write(&handoff_path, handoff).map_err(|e| format!("写升级交接失败: {e}"))?;
    // 完成哨兵 = handoff 被 finalize 消费（删除）。比在 marker JSON 里做子串
    // 匹配可靠：数据根路径可以包含任意文本（R22 P2-01）。
    let handoff_sentinel = handoff_path.clone();
    let script = format!(
        "@echo off\r\nchcp 65001 >nul\r\n:waitpid\r\ntasklist /FI \"PID eq {pid}\" | find /I \"{image}\" >nul\r\nif not errorlevel 1 (\r\n  ping -n 2 127.0.0.1 >nul\r\n  goto waitpid\r\n)\r\ntaskkill /F /IM rclaw.exe /T >nul 2>&1\r\nmove /Y \"{new}\" \"{current}\"\r\nif errorlevel 1 goto done\r\nstart \"\" \"{current}\"\r\nset /a guard=0\r\n:guard\r\nif not exist \"{sentinel}\" goto done\r\nset /a guard+=1\r\nif %guard% GEQ 600 goto done\r\ntaskkill /F /IM rclaw.exe /T >nul 2>&1\r\nping -n 2 127.0.0.1 >nul\r\ngoto guard\r\n:done\r\ndel \"%~f0\"\r\n",
        pid = std::process::id(),
        image = image,
        new = new_exe.display(),
        current = current.display(),
        sentinel = handoff_sentinel.display(),
    );
    std::fs::write(&script_path, script).map_err(|e| format!("写自更新脚本失败: {e}"))?;
    // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP：脱离本进程存活，不弹控制台窗口。
    // 从 scrub 到 spawn 持有 env 读锁，与宿主注入凭据的写锁互斥。
    let _spawn_guard = rclaw_tools::env_guard::spawn_read_guard();
    let mut updater = std::process::Command::new("cmd");
    updater.args([
        "/C",
        "start",
        "",
        &script_path.as_os_str().to_string_lossy(),
    ]);
    // 自更新脚本会拉起新版桌面进程：不带宿主注入的敏感环境变量过去（否则新版
    // 即使配置删除了密钥，仍会从继承环境读到旧值）。
    rclaw_tools::env_guard::scrub_std_command(&mut updater);
    updater
        .creation_flags(0x0000_0008 | 0x0000_0200)
        .spawn()
        .map_err(|e| format!("启动自更新脚本失败: {e}"))?;
    Ok(())
}

/// 用系统方式打开外部链接：Android 经 JNI intent（应用内注册的 context），
/// 桌面 Windows 走 rundll32 url.dll,FileProtocolHandler。
#[tauri::command]
pub async fn open_url(url: String) -> Result<(), String> {
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        rclaw_android::open_url(&url).map_err(|e| format!("打开链接失败: {e}"))
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        // 不经 cmd /c start：cmd 把参数里的 & 当命令分隔符（URL 来自模型输出，
        // 可构造注入）；rundll32 由 CreateProcess 直接收单参数，天然免疫。
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", &url])
            .spawn()
            .map_err(|e| format!("打开链接失败: {e}"))?;
        Ok(())
    }
}

/// 聊天面板链接的默认打开方式：Android 展开应用内浏览器面板并导航（不再
/// 跳系统浏览器，会话上下文不丢）；桌面维持系统浏览器。仅接受 http(s)。
#[tauri::command]
pub async fn browser_open_url(url: String) -> Result<(), String> {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err("仅支持 http(s) 链接".into());
    }
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        rclaw_android::browser_overlay_open_url(&url)
            .map_err(|e| format!("应用内打开链接失败: {e}"))
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", &url])
            .spawn()
            .map_err(|e| format!("打开链接失败: {e}"))?;
        Ok(())
    }
}

/// `get_status` 返回值。
#[derive(Debug, Serialize)]
pub struct StatusDto {
    /// 是否需要首运行向导（rclaw.toml 不存在）。
    pub wizard_needed: bool,
    /// agent 是否已就绪。
    pub agent_ready: bool,
    /// 选中的 provider 名（未启动为 null）。
    pub provider: Option<String>,
    /// 选中的模型名（未启动为 null）。
    pub model: Option<String>,
    /// 用户数据目录（诊断 / 关于页展示）。
    pub home: String,
    /// 最近一次 agent 启动失败的错误文案（前端轮询兜底：error 事件被错过时
    /// 据此从「启动中」转入错误态；None = 无失败记录）。
    pub agent_error: Option<String>,
}

#[tauri::command]
pub async fn get_status(state: State<'_, AppState>) -> Result<StatusDto, String> {
    let (provider, model) = match state.provider_summary() {
        Some((provider, model)) => (Some(provider), model),
        None => (None, None),
    };
    Ok(StatusDto {
        wizard_needed: !home::has_config(&state.home),
        agent_ready: state.provider_summary().is_some(),
        provider,
        model,
        home: state.home.to_string_lossy().replace('\\', "/"),
        agent_error: state
            .start_error
            .read()
            .expect("AppState.start_error 锁未被毒化")
            .clone(),
    })
}

/// 会话模型状态的广播载荷：只更新对应 chat 的窗口，避免 A 会话切换影响 B 的显示。
#[derive(Clone, serde::Serialize)]
struct SessionLlmStateEvent {
    chat_id: String,
    state: rclaw_runtime::LlmState,
}

/// 当前 chat 的默认配置：bot 固定 provider 优先，否则主 provider。
fn session_default_config(
    state: &AppState,
    slash: &rclaw_runtime::SlashRegistry,
    chat_id: &str,
) -> Option<rclaw_llm::ProviderConfig> {
    if let Some((bots, _, _)) = state.bot_components() {
        if let Some(persona) = bots.persona_for_chat("desktop", chat_id) {
            // 与请求使用同一个 live provider 快照，避免「界面显示磁盘新模型、
            // 实际请求仍用启动时 provider」的分叉。
            if let Some(config) = persona
                .provider
                .as_ref()
                .and_then(|provider| provider.config_snapshot())
            {
                return Some(config);
            }
        }
    }
    slash.current_config().ok()
}

/// 会话页「模型 + 思考强度」当前状态。agent 未启动时返回 unsupported（前端隐藏控件）。
#[tauri::command]
pub async fn chat_llm_state(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<rclaw_runtime::LlmState, String> {
    match state.slash() {
        Some(slash) => {
            let fallback = session_default_config(&state, &slash, &chat_id);
            Ok(slash.session_llm_state("desktop", &chat_id, fallback.as_ref()))
        }
        None => Ok(rclaw_runtime::LlmState {
            revision: 0,
            model: rclaw_runtime::ModelState {
                supported: false,
                provider: String::new(),
                model: String::new(),
                models: Vec::new(),
                unavailable_reason: None,
            },
            thinking: rclaw_runtime::ThinkingState::unsupported(String::new(), String::new()),
            search: Default::default(),
        }),
    }
}

/// 切换当前**会话**的模型（输入框底部模型选择器）。
///
/// 只影响该 chat：不写 rclaw.toml、不影响其它会话；bot/grp 会话同样按 chat 独立。
/// `expected_provider` / `expected_model` 由前端在打开菜单时带回，期间被另一窗口
/// 改过就拒绝，避免把旧模型的档位写进新模型。
#[tauri::command]
pub async fn chat_set_model(
    app: AppHandle,
    state: State<'_, AppState>,
    chat_id: String,
    model: String,
    expected_provider: Option<String>,
    expected_model: Option<String>,
    expected_revision: Option<u64>,
) -> Result<rclaw_runtime::LlmState, String> {
    let slash = state
        .slash()
        .ok_or_else(|| "agent 尚未启动，无法切换模型".to_string())?;
    if expected_provider.as_deref().unwrap_or("").trim().is_empty()
        || expected_model.as_deref().unwrap_or("").trim().is_empty()
    {
        return Err("缺少预期模型身份（expected provider/model），请刷新后重试".into());
    }
    let Some(expected_revision) = expected_revision else {
        return Err("缺少预期状态版本（expected revision），请刷新后重试".into());
    };
    let fallback = session_default_config(&state, &slash, &chat_id);
    let event_chat = chat_id.clone();
    let next = run_blocking("切换模型", move || {
        slash.set_session_model_at(
            "desktop",
            &chat_id,
            &model,
            expected_provider.as_deref(),
            expected_model.as_deref(),
            Some(expected_revision),
            fallback.as_ref(),
        )
    })
    .await?;
    let _ = app.emit(
        "llm_state_changed",
        &SessionLlmStateEvent {
            chat_id: event_chat,
            state: next.clone(),
        },
    );
    Ok(next)
}

/// 切换当前会话的思考强度。
#[tauri::command]
pub async fn chat_set_thinking(
    app: AppHandle,
    state: State<'_, AppState>,
    chat_id: String,
    value: String,
    expected_provider: Option<String>,
    expected_model: Option<String>,
    expected_revision: Option<u64>,
) -> Result<rclaw_runtime::LlmState, String> {
    let slash = state
        .slash()
        .ok_or_else(|| "agent 尚未启动，无法修改思考强度".to_string())?;
    if expected_provider.as_deref().unwrap_or("").trim().is_empty()
        || expected_model.as_deref().unwrap_or("").trim().is_empty()
    {
        return Err("缺少预期模型身份（expected provider/model），请刷新后重试".into());
    }
    let Some(expected_revision) = expected_revision else {
        return Err("缺少预期状态版本（expected revision），请刷新后重试".into());
    };
    let fallback = session_default_config(&state, &slash, &chat_id);
    let event_chat = chat_id.clone();
    let next = run_blocking("切换思考强度", move || {
        slash.set_session_thinking_at(
            "desktop",
            &chat_id,
            &value,
            expected_provider.as_deref(),
            expected_model.as_deref(),
            Some(expected_revision),
            fallback.as_ref(),
        )
    })
    .await?;
    let _ = app.emit(
        "llm_state_changed",
        &SessionLlmStateEvent {
            chat_id: event_chat,
            state: next.clone(),
        },
    );
    Ok(next)
}

/// 复制用户数据目录路径到系统剪贴板（状态条单击；复制原始反斜杠路径）。
#[tauri::command]
pub async fn copy_home_path(state: State<'_, AppState>) -> Result<(), String> {
    let text = state.home.to_string_lossy().to_string();
    tauri::async_runtime::spawn_blocking(move || copy_to_clipboard(&text))
        .await
        .map_err(|e| format!("剪贴板任务失败: {e}"))?
}

/// 在系统文件管理器中打开用户数据目录（状态条双击）。
#[tauri::command]
pub async fn open_home_dir(state: State<'_, AppState>) -> Result<(), String> {
    let path = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || open_in_file_manager(&path))
        .await
        .map_err(|e| format!("打开目录任务失败: {e}"))?
}

/// 写系统剪贴板。不为单一入口引入剪贴板插件依赖：
/// - Windows：Win32 剪贴板 API 直放 UTF-16 文本——管道走 clip.exe 会按控制台
///   代码页（中文系统是 GBK）解码字节，非 ASCII 用户名的路径会复制成乱码；
/// - macOS / Linux：复用系统自带 pbcopy / xclip 走管道。
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        copy_to_clipboard_win(text)
    }
    #[cfg(not(windows))]
    {
        copy_to_clipboard_pipe(text)
    }
}

/// Win32 剪贴板写入（`CF_UNICODETEXT`）。
///
/// 所有权规则：`SetClipboardData` 成功后内存移交系统、不得再释放；任何失败
/// 路径都必须 `GlobalFree` + `CloseClipboard`，不留悬空占用。
#[cfg(windows)]
fn copy_to_clipboard_win(text: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

    // UTF-16 含终止 NUL；SetClipboardData 要求 GMEM_MOVEABLE（无零填充）。
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("打开剪贴板失败（可能被其它程序占用）".into());
        }
        let outcome = (|| -> Result<(), String> {
            let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if handle.is_null() {
                return Err("分配剪贴板内存失败".into());
            }
            let dst = GlobalLock(handle);
            if dst.is_null() {
                let _ = GlobalFree(handle);
                return Err("锁定剪贴板内存失败".into());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst.cast::<u16>(), wide.len());
            let _ = GlobalUnlock(handle);
            if EmptyClipboard() == 0 {
                let _ = GlobalFree(handle);
                return Err("清空剪贴板失败".into());
            }
            match SetClipboardData(CF_UNICODETEXT as u32, handle.cast()) {
                ok if !ok.is_null() => Ok(()), // 所有权已移交系统
                _ => {
                    let _ = GlobalFree(handle);
                    Err("写入剪贴板失败".into())
                }
            }
        })();
        let _ = CloseClipboard();
        outcome
    }
}

/// 非 Windows 的管道剪贴板写入（macOS pbcopy / Linux xclip）。
#[cfg(not(windows))]
fn copy_to_clipboard_pipe(text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    let (program, args): (&str, &[&str]) = ("pbcopy", &[]);
    #[cfg(not(target_os = "macos"))]
    let (program, args): (&str, &[&str]) = ("xclip", &["-selection", "clipboard"]);

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 {program} 失败: {e}"))?;
    if let Some(stdin) = child.stdin.as_mut() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| format!("写入剪贴板失败: {e}"))?;
    }
    drop(child.stdin.take()); // 关闭 stdin，工具读到 EOF 后落剪贴板。
    child
        .wait()
        .map(|_| ())
        .map_err(|e| format!("{program} 执行失败: {e}"))
}

/// 用系统文件管理器打开目录（Windows explorer / macOS open / Linux xdg-open）。
/// 不等待退出：explorer 即使成功也返回非零退出码，状态不可靠。
fn open_in_file_manager(path: &std::path::Path) -> Result<(), String> {
    #[cfg(windows)]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";

    std::process::Command::new(program)
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("启动 {program} 失败: {e}"))
}

/// 保存向导配置并启动 agent。配置已存在时拒绝（向导只跑一次）。
#[tauri::command]
#[allow(clippy::too_many_arguments)] // Tauri 命令参数与前端 invoke 参数一一平铺
pub async fn wizard_save(
    app: AppHandle,
    state: State<'_, AppState>,
    provider: String,
    base_url: String,
    model: String,
    api_key: String,
    context_length: u64,
    auto_evolve: bool,
) -> Result<StatusDto, String> {
    let params = WizardParams {
        provider,
        base_url,
        model,
        api_key,
        context_length,
        auto_evolve,
    };
    wizard::write_config(&state.home, &params)?;
    agent::start_agent(app, state.home.clone()).await?;
    get_status(state).await
}

/// 发送一条对话消息到指定会话（以 `/` 开头即斜杠命令，复用既有 slash 管道）。
/// 发送附件时由前端提交的身份（选择时 probe 得到，发送时复核）。
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct AttachmentInput {
    pub rel_path: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub sha256: Option<String>,
}

/// 发送时 UI 所见的选择身份（§18.1 提交条件签票：不匹配不落库、不入队）。
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct SendExpectation {
    pub provider: String,
    pub model: String,
    pub revision: u64,
}

const ATTACHMENT_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// 与暂存同一解析器（R17 P1-03）：签票冻结的有序**外发字段**（name/MIME/size/SHA）。
/// 名称取源路径的 basename、MIME 按同一张扩展名表推导——**不采用客户端声明**，
/// 因为暂存副本时同样忽略声明（`read_workspace_attachment`）；这样票面与实际
/// 副本按构造一致。外层信封 `{"v":2,"items":[...]}` 与运行时同口径。
fn media_description_inputs(list: &[AttachmentInput]) -> String {
    let items: Vec<serde_json::Value> = list
        .iter()
        .map(|attachment| {
            // 与暂存用同一个 OS 路径解析（`base.join(trim).file_name()`）：
            // 反斜杠在 POSIX 平台是普通字符、路径外缘空白会被 trim，字符串
            // 切分与 OS 解析会给出不同 basename（R18 P1-03）。
            let trimmed = attachment.rel_path.trim();
            let name = std::path::Path::new(trimmed)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "attachment".to_string());
            let mime = attachment_mime(&name);
            serde_json::json!({
                "name": name,
                "mime": mime,
                "size": attachment.size,
                // 暂存核对 SHA 是大小写不敏感的，票面统一小写后才能与实际
                // 副本（哈希输出小写）逐字相等（R18 P1-03）。
                "sha256": attachment.sha256.as_deref().map(str::to_ascii_lowercase),
            })
        })
        .collect();
    if items.is_empty() {
        String::new()
    } else {
        rclaw_runtime::web_models::media_signature_envelope(items)
    }
}

/// 票面媒体描述与本次实际副本的外发字段比较（顺序敏感；size 缺省视为未提供，
/// SHA 必须一致——UI 已强制 64 位 hex）。只认 v2 信封（R17 P1-03）：裸数组形态
/// 的旧票一律拒绝。
fn media_signature_matches(expected_json: &str, refs: &[rclaw_core::ContentBlock]) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(expected_json) else {
        return false;
    };
    if value.get("v").and_then(|value| value.as_i64()) != Some(2) {
        return false;
    }
    let Some(expected) = value.get("items").and_then(|value| value.as_array()) else {
        return false;
    };
    let actual: Vec<(String, String, u64, String)> = refs
        .iter()
        .filter_map(|block| match block {
            rclaw_core::ContentBlock::AttachmentRef {
                name,
                mime,
                size,
                sha256,
                ..
            } => Some((name.clone(), mime.clone(), *size, sha256.clone())),
            _ => None,
        })
        .collect();
    if expected.len() != actual.len() {
        return false;
    }
    expected
        .iter()
        .zip(actual.iter())
        .all(|(expected, actual)| {
            expected.get("name").and_then(|value| value.as_str()) == Some(actual.0.as_str())
                && expected.get("mime").and_then(|value| value.as_str()) == Some(actual.1.as_str())
                && expected.get("sha256").and_then(|value| value.as_str())
                    == Some(actual.3.as_str())
                && expected
                    .get("size")
                    .and_then(|value| value.as_u64())
                    .map(|size| size == actual.2)
                    .unwrap_or(true)
        })
}

fn attachment_mime(name: &str) -> String {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// 句柄真实路径（§17.4：不再「先 canonicalize 再 open」，避免两次解析之间的替换）。
#[cfg(windows)]
fn handle_path(file: &std::fs::File) -> Option<std::path::PathBuf> {
    use std::os::windows::io::AsRawHandle;
    extern "system" {
        fn GetFinalPathNameByHandleW(
            file: *mut core::ffi::c_void,
            path: *mut u16,
            len: u32,
            flags: u32,
        ) -> u32;
    }
    let handle = file.as_raw_handle();
    let mut buffer = vec![0u16; 4096];
    let len =
        unsafe { GetFinalPathNameByHandleW(handle, buffer.as_mut_ptr(), buffer.len() as u32, 0) };
    if len == 0 || len as usize >= buffer.len() {
        return None;
    }
    Some(std::path::PathBuf::from(String::from_utf16_lossy(
        &buffer[..len as usize],
    )))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn handle_path(file: &std::fs::File) -> Option<std::path::PathBuf> {
    use std::os::unix::io::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
}

#[cfg(target_os = "macos")]
fn handle_path(file: &std::fs::File) -> Option<std::path::PathBuf> {
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    let mut buffer = [0u8; 4096];
    let rc = unsafe { libc::fcntl(fd, libc::F_GETPATH, buffer.as_mut_ptr()) };
    if rc < 0 {
        return None;
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    Some(std::path::PathBuf::from(
        String::from_utf8_lossy(&buffer[..end]).into_owned(),
    ))
}

#[cfg(not(any(windows, unix)))]
fn handle_path(_file: &std::fs::File) -> Option<std::path::PathBuf> {
    None
}

/// 路径比较键：Windows 去 `\\?\` 前缀并按大小写不敏感比较。
/// 句柄真实路径规范化：去 verbatim 前缀，`\\?\UNC\` 还原为 UNC（R19 P1-08）。
fn normalize_handle_path(path: std::path::PathBuf) -> std::path::PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return std::path::PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return std::path::PathBuf::from(rest);
    }
    path
}

/// 两个路径按 [`path_key`] 口径是否同一条目（Windows：verbatim/UNC 归一 + 大小写折叠）。
fn same_path_key(left: &std::path::Path, right: &std::path::Path) -> bool {
    path_key(left) == path_key(right)
}

/// 平台默认下载目录（Windows USERPROFILE/Downloads；macOS HOME/Downloads；
/// Linux XDG_DOWNLOAD_DIR 或 HOME/Downloads），绝不回落到应用数据目录。
pub(crate) fn downloads_dir(home: &std::path::Path) -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("USERPROFILE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| home.to_path_buf())
            .join("Downloads")
    }
    #[cfg(target_os = "macos")]
    {
        return std::env::var_os("HOME")
            .map(|value| std::path::PathBuf::from(value).join("Downloads"))
            .unwrap_or_else(|| home.join("Downloads"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(dir) = std::env::var_os("XDG_DOWNLOAD_DIR") {
            let path = std::path::PathBuf::from(dir);
            if path.is_absolute() {
                return path;
            }
        }
        return std::env::var_os("HOME")
            .map(|value| std::path::PathBuf::from(value).join("Downloads"))
            .unwrap_or_else(|| home.join("Downloads"));
    }
    #[cfg(not(any(unix, windows)))]
    {
        home.join("Downloads")
    }
}

/// `path` 是否等于 `base` 或在 `base` 之下（按 [`path_key`] 口径、按目录边界判断）。
fn path_key_starts_with(path: &std::path::Path, base: &std::path::Path) -> bool {
    // 按组件比较（Path::starts_with 处理根/尾分隔符/盘符 UNC），避免字符串前缀
    // 把 `C:\foo` 与 `C:\foobar` 或 Unix 反斜杠目录混为一谈（R21 P1-08）。
    std::path::Path::new(&path_key(path)).starts_with(std::path::Path::new(&path_key(base)))
}

fn path_key(path: &std::path::Path) -> String {
    let text = path.to_string_lossy();
    // verbatim 前缀：`\\?\C:\...` 去掉前缀；`\\?\UNC\server\share` 还原成
    // `\\server\share`，否则 base 与句柄路径在 UNC 工作区永远不相等（R19 P1-08）。
    let text = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
    };
    let text = text.as_str();
    if cfg!(windows) {
        // 统一分隔符（`home.join("agent").join("media/cache/…")` 这类相对路径
        // 追加会保留正斜杠，句柄最终路径是反斜杠，不统一会把同一文件误判成
        // 不同路径，codex R2 P1-01）+ Unicode 大小写折叠（NTFS/ReFS 的不区分
        // 大小写不只覆盖 ASCII）。
        text.replace('/', "\\").to_lowercase()
    } else {
        text.to_string()
    }
}

/// 校验工作区边界并读取源文件（**同一句柄**核对真实路径后读取，返回字节/身份）。
fn read_workspace_attachment(
    base: &std::path::Path,
    rel_path: &str,
) -> Result<(Vec<u8>, String, String, String), String> {
    use std::io::Read as _;

    let rel = std::path::Path::new(rel_path.trim());
    if rel.as_os_str().is_empty()
        || rel.is_absolute()
        || rel
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err("附件路径非法".to_string());
    }
    let base_canonical = base
        .canonicalize()
        .map_err(|error| format!("工作区不可用: {error}"))?;
    let requested = base.join(rel);
    let mut file =
        std::fs::File::open(&requested).map_err(|_| format!("附件不存在或不可读: {rel_path}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("读取附件失败: {error}"))?;
    if !metadata.is_file() {
        return Err("附件不是普通文件".to_string());
    }
    if metadata.len() > ATTACHMENT_MAX_BYTES {
        return Err("单个附件不能超过 20 MiB".to_string());
    }
    // 句柄真实路径必须仍在工作区内（符号链接/替换都按真实对象判定）。
    let real = handle_path(&file).ok_or_else(|| "无法核对附件真实路径".to_string())?;
    let base_key = path_key(&base_canonical);
    let real_key = path_key(&real);
    let inside = real_key == base_key
        || real_key
            .strip_prefix(&base_key)
            .map(|rest| rest.starts_with(std::path::MAIN_SEPARATOR) || rest.starts_with('/'))
            .unwrap_or(false);
    if !inside {
        return Err("附件越出工作区".to_string());
    }
    // 附件源也不能是运行时保留对象（R17 P1-08）：把 state.sqlite / marker /
    // 房间文件当附件读进外发内容，等于绕过面板与文件工具的禁令。
    if is_state_db_target(&base_canonical, &real) {
        return Err("附件不能是 RClaw 运行时状态文件".to_string());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    // 从同一句柄限量读取：读取期间文件增长不会造成无界分配。
    std::io::Read::take(&mut file, ATTACHMENT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取附件失败: {error}"))?;
    if bytes.len() as u64 != metadata.len() {
        return Err("附件在读取期间发生变化，请重新选择".to_string());
    }
    let name = requested
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "attachment".to_string());
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(&bytes);
    let sha256: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let mime = attachment_mime(&name);
    Ok((bytes, name, mime, sha256))
}

/// probe：只读一次并返回身份（不落副本）。
#[tauri::command]
pub async fn attachment_probe(
    state: State<'_, AppState>,
    rel_paths: Vec<String>,
) -> Result<Vec<AttachmentInput>, String> {
    let base = state.layout().ok_or("agent 尚未启动")?.base;
    rel_paths
        .into_iter()
        .map(|rel_path| {
            let (bytes, name, mime, sha256) = read_workspace_attachment(&base, &rel_path)?;
            Ok(AttachmentInput {
                rel_path,
                name: Some(name),
                mime: Some(mime),
                size: Some(bytes.len() as u64),
                sha256: Some(sha256),
            })
        })
        .collect()
}

/// 拒绝发送时清理本次暂存的附件副本（只删本次刚写的、真实位于工作区
/// `.attachments/` 下的文件）。
///
/// 删除前对 `base/.attachments` 与目标父目录都做一次 canonicalize 并核对包含关系：
/// 路径里的符号链接/重解析点不能把删除带到工作区之外（B4 的可行部分；
/// 目录句柄级别的固定见 A03）。
fn cleanup_staged_attachments(base: &std::path::Path, refs: &[rclaw_core::ContentBlock]) {
    let Ok(root) = std::fs::canonicalize(base.join(".attachments")) else {
        return;
    };
    for block in refs {
        if let rclaw_core::ContentBlock::AttachmentRef { path, .. } = block {
            if !path.starts_with(".attachments/") || path.split('/').any(|part| part == "..") {
                continue;
            }
            // 逐级句柄删除：Unix 用 unlinkat（不跟随链接），Windows 逐级核对后删（C3）。
            let _ = &root;
            let relative = std::path::Path::new(path);
            let Some(file_name) = relative.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            // 从**工作区根**逐级下钻（`.attachments` 只是普通组件）：根本身也
            // 按句柄核对，不会被换成链接/重解析点（R15-06）。
            if let Some(parent_relative) = relative.parent() {
                if let Ok(chain) =
                    rclaw_tools::files::trusted_dir::DirChain::open(base, parent_relative)
                {
                    let _ = chain.remove(file_name);
                }
            }
        }
    }
}

/// 发送时：再次 probe 核对身份 → 写不可变副本（create_new）→ 校验副本字节。
#[allow(clippy::too_many_arguments)]
fn stage_attachment(
    base: &std::path::Path,
    record_id: i64,
    send_id: &str,
    index: usize,
    vendor: Option<&str>,
    input: &AttachmentInput,
) -> Result<rclaw_core::ContentBlock, String> {
    let _ = record_id; // 会话绑定改在提交后（R18-02）；此参数仅供未来许可扩展。
                       // §17.4/§19.3：没有选择时身份（size+sha256）的输入一律拒绝，杜绝「先读后验」窗口。
    let expected_sha = input
        .sha256
        .as_deref()
        .filter(|sha| sha.len() == 64)
        .ok_or_else(|| "附件缺少选择时的 SHA-256，请重新选择".to_string())?;
    let expected_size = input
        .size
        .ok_or_else(|| "附件缺少选择时的大小，请重新选择".to_string())?;
    let (bytes, name, mime, sha256) = read_workspace_attachment(base, &input.rel_path)?;
    if !expected_sha.eq_ignore_ascii_case(&sha256) {
        return Err(format!("附件「{name}」在选择后被修改，请重新选择"));
    }
    if expected_size != bytes.len() as u64 {
        return Err(format!("附件「{name}」大小已变化，请重新选择"));
    }
    // 副本目录绑定会话记录 + 本次 send_id：不同记录/发送之间不能互相覆盖。
    // 从**工作区根**逐级句柄建链（mkdirat / NtCreateFile 相对解析）：不再
    // create_dir_all + canonicalize 复核——那一先一后正是可被替换的窗口（A03/C3）。
    // 副本叶名由服务端生成（R19-16）：受信目录的公共校验只接受可打印 ASCII，
    // 中文等原文件名只作为附件元数据（`name` 字段），不参与落盘；保留 ASCII
    // 扩展名以便读取侧按扩展名判定媒体类型（不改变分隔符/重解析点检查）。
    let extension = std::path::Path::new(&name)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| {
            !ext.is_empty()
                && ext.len() <= 16
                && ext.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .map(|ext| format!(".{ext}"))
        .unwrap_or_default();
    let safe_name = format!(
        "copy-{}-{}{}",
        chrono::Utc::now().timestamp_millis(),
        rand::random::<u32>(),
        extension
    );
    let parent_relative = std::path::Path::new(".attachments").join(format!("{send_id}/{index}"));
    let chain = rclaw_tools::files::trusted_dir::DirChain::create_dir_chain(base, &parent_relative)
        .map_err(|error| format!("创建附件目录失败: {error}"))?;
    use std::io::Write;
    let mut file = chain
        .create_exclusive(&safe_name)
        .map_err(|error| format!("创建附件副本失败: {error}"))?;
    // 句柄级复核：必须是普通文件（拒绝目录/设备/重解析点）。
    if !file
        .metadata()
        .map(|meta| meta.file_type().is_file())
        .unwrap_or(false)
    {
        let _ = chain.remove(&safe_name);
        return Err("附件副本不是普通文件".to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if let Ok(meta) = file.metadata() {
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                drop(file);
                let _ = chain.remove(&safe_name);
                return Err("附件副本是重解析点".to_string());
            }
        }
    }
    file.write_all(&bytes).map_err(|error| {
        let _ = chain.remove(&safe_name);
        format!("写入附件副本失败: {error}")
    })?;
    // 用同一个句柄回读复核（不按路径重新打开，避免复核对象被替换）。
    use std::io::{Read as _, Seek as _, SeekFrom};
    file.seek(SeekFrom::Start(0)).map_err(|error| {
        let _ = chain.remove(&safe_name);
        format!("复核附件副本失败: {error}")
    })?;
    let mut copied = Vec::with_capacity(bytes.len());
    std::io::Read::take(&mut file, ATTACHMENT_MAX_BYTES + 1)
        .read_to_end(&mut copied)
        .map_err(|error| {
            let _ = chain.remove(&safe_name);
            format!("复核附件副本失败: {error}")
        })?;
    drop(file);
    if copied.len() != bytes.len() {
        let _ = chain.remove(&safe_name);
        return Err("附件副本校验失败，请重新选择".to_string());
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(&copied);
    let copy_sha: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if copy_sha != sha256 {
        let _ = chain.remove(&safe_name);
        return Err("附件副本校验失败，请重新选择".to_string());
    }
    // 路径只按 send_id 绑定（send_id 与票据同事务落库）；record_id 由票据复核。
    let _ = record_id;
    // 读取授权不在此登记（R19-01）：运行时按**持久记录**判定——副本只有随
    // 发送被接受落库后才属于该会话，取消/被拒/跨会话都不可读。
    let rel_path = format!(".attachments/{send_id}/{index}/{safe_name}");
    Ok(rclaw_core::ContentBlock::AttachmentRef {
        path: rel_path,
        name,
        mime,
        size: copied.len() as u64,
        sha256: copy_sha,
        send_id: send_id.to_string(),
        vendor: vendor.unwrap_or("").to_string(),
    })
}

/// 点击发送时签发身份票据：绑定会话行、路由、模型版本与凭据代际。
/// 出队/提交只消费该票据（§17.1/§18.1），排队期间换号或重建会话即失效。
///
/// 锁序（§18.1/§19.1）：Web 路由在 **vendor 闸门 → 会话变更锁 → SQLite** 内冻结
/// 票据；闸门期间只做只读选择身份复核（不回调会重新取厂商锁的 `session_route`/
/// `resolve`）。付费/默认路由无厂商闸门，只走 会话变更锁 → SQLite。
/// 签发结果：票 id 与**服务端唯一** send_id（R19-11）。预览/确认/提交/落库
/// 都只认这一份身份；客户端不能自带或复用。
#[derive(serde::Serialize)]
pub struct SendTicketIssued {
    pub ticket_id: String,
    pub send_id: String,
}

/// C2/UI 分流：只读消息分类（`ordinary | local_only | compact | starts_turn |
/// web_forbidden | pairing_code`）。它只是 UI 分流，不是审批凭据——`send_message`
/// 仍按提交原文自行复核。
#[tauri::command]
pub fn classify_message(text: String) -> String {
    if rclaw_store::redact::contains_pairing_code_in_chat_text(&text) {
        return "pairing_code".to_string();
    }
    match rclaw_runtime::turn::classify_command(&text) {
        rclaw_runtime::turn::CommandClass::Ordinary => "ordinary",
        rclaw_runtime::turn::CommandClass::LocalOnly => "local_only",
        rclaw_runtime::turn::CommandClass::Compact => "compact",
        rclaw_runtime::turn::CommandClass::StartsTurn => "starts_turn",
        rclaw_runtime::turn::CommandClass::WebForbidden => "web_forbidden",
    }
    .to_string()
}

#[tauri::command]
// Tauri 命令参数由前端按名传入，拆 struct 会改变协议面。
#[allow(clippy::too_many_arguments)]
pub async fn send_ticket_issue(
    webview: tauri::Webview,
    state: State<'_, AppState>,
    chat_id: String,
    // 点击时的正文：配对码必须在票据写入之前拦截（R12 P0-1）。
    text: Option<String>,
    expected_record_id: Option<i64>,
    expected: Option<SendExpectation>,
    // 客户端传入的 id 只作提示，服务端一律重新生成（R19-11）。
    _client_send_id: Option<String>,
    // 点击时 UI 看到的附件身份（有序）：服务端冻结为版本化媒体描述（R15 P1-09）。
    attachments: Option<Vec<AttachmentInput>>,
) -> Result<SendTicketIssued, String> {
    if text
        .as_deref()
        .map(rclaw_store::redact::contains_pairing_code_in_chat_text)
        .unwrap_or(false)
    {
        return Err(
            "消息包含多端同步配对码，已拦截；配对码请只在「设置 → 多端同步」中使用".to_string(),
        );
    }
    let slash_owner = state.slash().ok_or("agent 尚未启动")?;
    // C2：先只读识别选择种类。Web 选择在 `session_route` 的规范化/持久化之前
    // 就过硬门禁；付费/默认路由不受免费网页入口限制。
    let identity = slash_owner.session_selection_identity(CHANNEL_DESKTOP, &chat_id)?;
    if matches!(identity, rclaw_runtime::SelectionIdentity::Web { .. }) {
        crate::c2_entry::require_entry(&webview)?;
    }
    // ① 路由解析：Web 选择在这里按当前目录规范化并持久化修正（该步需要厂商锁，
    //    因此必须在厂商闸门之外完成）。
    let route = slash_owner.session_route(CHANNEL_DESKTOP, &chat_id)?;
    // 守卫用的是只读身份；解析出的路由若升级为 Web（守卫后切模型），不得继续签票。
    if matches!(route, rclaw_runtime::SessionRoute::Web { .. })
        && !matches!(identity, rclaw_runtime::SelectionIdentity::Web { .. })
    {
        return Err("模型已切换，消息未发送（请确认当前模型后重试）".to_string());
    }
    // C2：带参 `/workflow` 在 Web 上禁止（设计 v20 §4.1：展开前拒绝）。签票阶段
    // 就拒绝，避免先签票/进入预览再在派发时失败（票据与预览都不产生持久副作用）。
    if matches!(route, rclaw_runtime::SessionRoute::Web { .. })
        && text.as_deref().is_some_and(|text| {
            rclaw_runtime::turn::classify_command(text)
                == rclaw_runtime::turn::CommandClass::WebForbidden
        })
    {
        return Err(
            "工作流命令不能在免费网页模型上运行，请切换到付费模型或去掉 /workflow".to_string(),
        );
    }
    if let Some(expected) = expected.as_ref() {
        let (provider, model) = match &route {
            rclaw_runtime::SessionRoute::Web { model, .. } => {
                (model.vendor().id().to_string(), model.canonical.clone())
            }
            rclaw_runtime::SessionRoute::Paid { config, .. } => {
                (config.name.clone(), config.default_model.clone())
            }
            rclaw_runtime::SessionRoute::Default => {
                slash_owner.live_provider_summary().unwrap_or_default()
            }
        };
        if expected.provider != provider || expected.model != model {
            return Err("模型已切换，消息未发送（请确认当前模型后重试）".to_string());
        }
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let now = chrono::Utc::now().timestamp();
    // 服务端唯一发送身份（R19-11）：两张同文票也不可能共用同一个 send_id。
    let issued_send_id = format!(
        "send-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        rand::random::<u32>()
    );
    let expected_revision = expected.as_ref().map(|expectation| expectation.revision);

    let media = attachments
        .as_deref()
        .map(media_description_inputs)
        .filter(|value| !value.is_empty());
    let ticket = match (&route, &identity) {
        (
            rclaw_runtime::SessionRoute::Web {
                model,
                effort,
                search,
            },
            rclaw_runtime::SelectionIdentity::Web { canonical, .. },
        ) => {
            let vendor = model.vendor();
            let web = slash_owner.web_models().ok_or("免费网页模型未启用")?;
            let want = canonical.clone();
            let want_effort = effort.clone();
            let want_search = *search;
            let identity_frozen = identity.clone();
            let chat = chat_id.clone();
            let slash = slash_owner.clone();
            let web_gate = web.clone();
            // 票面 send_id 由服务端签发（R19-11）：闭包只捕获克隆，返回值仍用原件。
            let ticket_send_id = issued_send_id.clone();
            // 普通会话游客/账号分流（r1-P0-2/7）：Glm 签票按聊天身份（游客可
            // 签票）；其余厂商保持账号闸门。同一闭包两个入口按厂商择一。
            let ticket_closure = move |snapshot: &rclaw_runtime::web_models::PublishedCredential|
                -> Result<crate::state::SendTicket, String> {
                    // 会话变更锁：模型/档位/搜索 setter 与签票互斥。
                    let _freeze = slash.session_mutation_guard()?;
                    if slash.session_selection_identity_locked(CHANNEL_DESKTOP, &chat)?
                        != identity_frozen
                    {
                        return Err("模型已切换，消息未发送（请确认当前模型后重试）".to_string());
                    }
                    let revision = slash.session_revision_of(CHANNEL_DESKTOP, &chat);
                    if let Some(expected) = expected_revision {
                        if expected != revision {
                            return Err(
                                "模型状态已更新，消息未发送（请确认当前模型后重试）".to_string()
                            );
                        }
                    }
                    let model_now = web_gate
                        .resolve_at_fingerprint(&want, &snapshot.fingerprint)
                        .ok_or_else(|| format!("免费模型「{want}」已不可用，请重新选择"))?;
                    if model_now.normalize_effort(want_effort.as_deref()) != want_effort {
                        return Err(
                            "思考档位已更新，消息未发送（请确认当前模型后重试）".to_string()
                        );
                    }
                    if want_search && !model_now.web_search {
                        return Err(
                            "联网搜索能力已撤销，消息未发送（请确认当前模型后重试）".to_string()
                        );
                    }
                    // SQLite：会话行主键必须在同一临界区内复核。
                    let record = session
                        .session_row_id(CHANNEL_DESKTOP, &chat)
                        .map_err(|e| format!("校验会话记录失败：{e}"))?;
                    // 提交代次同临界区冻结（P0-1）：删除事务推进它，create 落库
                    // 事务内核对仍相等——准入查询与落库之间的删除插窗闭合。
                    let commit_epoch = session
                        .web_commit_epoch(CHANNEL_DESKTOP, &chat)
                        .map_err(|e| format!("校验会话记录失败：{e}"))?;
                    Ok(crate::state::SendTicket {
                        chat_id: chat.clone(),
                        record_id: record,
                        provider: vendor.id().to_string(),
                        model: want.clone(),
                        revision,
                        generation: Some(snapshot.generation),
                        route_tag: Some(format!("web:{}:{}", vendor.id(), want)),
                        account_fingerprint: Some(snapshot.fingerprint.clone()),
                        send_id: Some(ticket_send_id),
                        media: media.clone(),
                        commit_epoch,
                        created_at: now,
                    })
                };
            let frozen = if vendor == rclaw_llm::web::WebVendor::Glm {
                web.with_chat_credential_gate(vendor, ticket_closure)
            } else {
                web.with_credential_gate(vendor, ticket_closure)
            };
            match frozen {
                Some(result) => result?,
                None => return Err("登录态正在变更，请稍后重试".to_string()),
            }
        }
        _ => {
            // 付费 / 默认路由：会话变更锁 → SQLite（没有厂商闸门）。
            let _freeze = slash_owner.session_mutation_guard()?;
            if slash_owner.session_selection_identity_locked(CHANNEL_DESKTOP, &chat_id)? != identity
            {
                return Err("模型已切换，消息未发送（请确认当前模型后重试）".to_string());
            }
            let revision = slash_owner.session_revision_of(CHANNEL_DESKTOP, &chat_id);
            if let Some(expected) = expected_revision {
                if expected != revision {
                    return Err("模型状态已更新，消息未发送（请确认当前模型后重试）".to_string());
                }
            }
            let record = session
                .session_row_id(CHANNEL_DESKTOP, &chat_id)
                .map_err(|e| format!("校验会话记录失败：{e}"))?;
            // 提交代次同临界区冻结（P0-1，与 Web 分支同口径）。
            let commit_epoch = session
                .web_commit_epoch(CHANNEL_DESKTOP, &chat_id)
                .map_err(|e| format!("校验会话记录失败：{e}"))?;
            // §4.2：Default 端点身份必须完整（provider/model/paid_route_tag 都可核对），
            // 且三项必须从**同一份 live ProviderConfig** 派生（R15 P2-01）；任一缺失
            // 都拒绝该消息，不允许以「未知端点」继续。
            let (provider, model, route_tag) = match &route {
                rclaw_runtime::SessionRoute::Paid { config, .. } => (
                    config.name.clone(),
                    config.default_model.clone(),
                    Some(rclaw_runtime::SlashRegistry::paid_route_tag(config)),
                ),
                rclaw_runtime::SessionRoute::Web { model, .. } => (
                    model.vendor().id().to_string(),
                    model.canonical.clone(),
                    None,
                ),
                rclaw_runtime::SessionRoute::Default => {
                    let config = slash_owner.live_provider_config().ok_or_else(|| {
                        "当前默认模型端点身份不完整（缺少 provider/model/端点标签），消息未发送；请选择一个明确的模型后重试"
                            .to_string()
                    })?;
                    (
                        config.name.clone(),
                        config.default_model.clone(),
                        Some(rclaw_runtime::SlashRegistry::paid_route_tag(&config)),
                    )
                }
            };
            crate::state::SendTicket {
                chat_id: chat_id.clone(),
                record_id: record,
                provider,
                model,
                revision,
                generation: None,
                route_tag,
                account_fingerprint: None,
                send_id: Some(issued_send_id.clone()),
                media: media.clone(),
                commit_epoch,
                created_at: now,
            }
        }
    };
    // 会话行身份与 UI 所见值一致才签票（锁内已复核，这里比对 UI 的期望值）。
    if ticket.record_id != expected_record_id {
        return Err("会话记录已变化，消息未发送".to_string());
    }
    let id = format!(
        "st-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        rand::random::<u32>()
    );
    if let Ok(mut guard) = state.send_tickets.lock() {
        guard.retain(|_, ticket| now - ticket.created_at <= 600);
        guard.insert(id.clone(), ticket);
    }
    Ok(SendTicketIssued {
        ticket_id: id,
        send_id: issued_send_id,
    })
}

/// 发送等待（presend / 容量预约）的作用域守卫（R14-09/P2）：future 被丢弃
/// （页面关闭/命令取消）时也必然回收待投递登记与暂存附件副本；提交成功移交后
/// `disarm` 解除，正常路径的显式清理保持不变。
struct PendingSendScope {
    pending_sends: std::sync::Arc<crate::state::PendingSends>,
    chat_id: String,
    token: u64,
    base: std::path::PathBuf,
    attachments: std::sync::Arc<std::sync::Mutex<Vec<rclaw_core::ContentBlock>>>,
    web_send_id: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    disarmed: bool,
}

impl Drop for PendingSendScope {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        self.pending_sends.end(&self.chat_id, self.token);
        let refs = self
            .attachments
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        if !refs.is_empty() {
            cleanup_staged_attachments(&self.base, &refs);
        }
        // future 被丢弃 → 提交闸门未跑：Web 票据不存在（签票在闸门内），无需收尾。
        let _ = &self.web_send_id;
    }
}

/// §4.2 票据 lease 的 take 半段：只消费与 peek 时同一张票（send_id + created_at），
/// 重复使用、已被别的提交取走或过期清理后重签都按失效处理。
fn take_send_ticket(
    state: &AppState,
    ticket_id: &str,
    expected: &crate::state::SendTicket,
) -> Result<(), String> {
    let mut guard = state
        .send_tickets
        .lock()
        .map_err(|_| "发送确认已失效，请重新发送".to_string())?;
    // 先比较身份与现时有效期，再移出原值：被替代的票不能被本次失败误删
    // （R15 P1-03）。
    let Some(actual) = guard.get(ticket_id) else {
        return Err("发送确认已失效，请重新发送".to_string());
    };
    if actual.send_id != expected.send_id || actual.created_at != expected.created_at {
        return Err("发送确认已失效，请重新发送".to_string());
    }
    if chrono::Utc::now().timestamp() - actual.created_at > 600 {
        let expired = guard.remove(ticket_id);
        drop(expired);
        return Err("发送确认已失效，请重新发送".to_string());
    }
    guard.remove(ticket_id);
    Ok(())
}

/// 提交事务失败时把仍有效的原票放回（仅当槽位未被别的请求占用）：
/// lease 语义要求「未落库/未入队前不消耗」（§4.2、R15 P1-03）。
fn restore_send_ticket(state: &AppState, ticket_id: &str, ticket: crate::state::SendTicket) {
    if let Ok(mut guard) = state.send_tickets.lock() {
        // 时间检查与回填在同一票锁内（R16 P1-03）。
        if chrono::Utc::now().timestamp() - ticket.created_at > 600 {
            return;
        }
        guard.entry(ticket_id.to_string()).or_insert(ticket);
    }
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn send_message(
    webview: tauri::Webview,
    app: AppHandle,
    state: State<'_, AppState>,
    chat_id: String,
    content: String,
    expected_record_id: Option<i64>,
    attachments: Option<Vec<AttachmentInput>>,
    expected: Option<SendExpectation>,
    send_ticket: Option<String>,
    // 客户端生成的稳定发送 id（Web 票据/登录失效恢复按它配对）。
    client_send_id: Option<String>,
    // 提交关联标识：运行时的拒绝回执原样带回，前端据此结算到对应提交。
    client_ref: Option<String>,
    // 项目工作目录 hint（docs/projects-directory-design.md v3 §3.2）：pending
    // 分组意图的首轮发送携带，随提交闸门后的消息入站；运行时按派生优先消费。
    workspace_hint: Option<String>,
    // hint 的目标项目 id（R3-P1-05）：运行时消费 hint 前复核项目仍活跃——
    // pending 归属的目标被软删后，在途消息不得再按旧 hint 落到原目录。
    workspace_hint_project_id: Option<i64>,
    // hint 冻结时刻的归属版本（R6-P1-01）：必须由 UI 在冻结 hint 时取自缓存并
    // 随消息携带——命令执行时的现读值会晚于冻结、掩盖冻结后的归属变更。
    workspace_hint_version: Option<u64>,
) -> Result<(), String> {
    // typed `/cancel`（精确匹配）走同一条命令时也要撤销在途待投递（后端兜底；前端已把
    // typed `/cancel` 路由到停止入口）。`/cancellation` 之类的正文不算。
    if content.trim() == "/cancel" {
        state.pending_sends.cancel(&chat_id);
    }
    // C2 控制命令前置分类：必须在 `PendingSends::begin`/presend/路由之前完成。
    // 本地命令与 /compact 走控制通道（无票据、无 pending_turns、不创建 Web 发送）。
    // 注意：begin 仍保留在最前（设计 v20 §4.1：承接 typed `/cancel` 的早到撤销），
    // 分类只决定后续派发路径——LocalOnly/Compact 的 `route_candidate` 会被强制为
    // None，绝不会进入 Web 提交/持久票据。
    let command_class = rclaw_runtime::turn::classify_command(&content);
    let guarded_turn = matches!(
        command_class,
        rclaw_runtime::turn::CommandClass::Ordinary
            | rclaw_runtime::turn::CommandClass::StartsTurn
            | rclaw_runtime::turn::CommandClass::WebForbidden
    );
    // 用户「停止」可能早于内容入队：先登记待投递，presend 结束再复核是否已被取消
    // （否则 /cancel 会被 runtime 当成「没有正在运行的任务」，原消息随后照常发出）。
    let (token, cancel_token) = state.pending_sends.begin(&chat_id);
    // 作用域守卫紧跟登记构造（R19-15）：之后任何等待（presend / 记录复核 / 容量
    // 预约）期间 future 被丢弃，都会回收登记与暂存副本。
    let base = match state.layout() {
        Some(layout) => layout.base,
        None => {
            state.pending_sends.end(&chat_id, token);
            return Err("agent 尚未启动".to_string());
        }
    };
    let scope_attachments =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::<rclaw_core::ContentBlock>::new()));
    let scope_web_send_id = std::sync::Arc::new(std::sync::Mutex::<Option<String>>::new(None));
    let mut scope = PendingSendScope {
        pending_sends: state.pending_sends.clone(),
        chat_id: chat_id.clone(),
        token,
        base: base.clone(),
        attachments: scope_attachments.clone(),
        web_send_id: scope_web_send_id.clone(),
        disarmed: false,
    };
    // 普通桌面提交必须带点击时签发的票据（§17.1/§18.1）；只有运行时认识的
    // 本地控制命令（`/cancel`、`/context`…）走独立入口、不需要票。
    if guarded_turn && send_ticket.is_none() {
        state.pending_sends.end(&chat_id, token);
        return Err("缺少发送凭证，请重新发送".to_string());
    }
    // C2：本地控制命令不受免费网页入口门禁影响；Web 选择在 presend（可能写同步）/
    // 附件暂存/票据消费之前守卫；带参 /workflow 在展开前拒绝。
    // 守卫时冻结一次选择种类；派发前再与解析出的路由比较，不允许「守卫时 Paid、
    // 派发时 Web」的切换窗口（§4.2：一次读取冻结，禁止再读升级为 Web）。
    let mut selection_was_web = false;
    if guarded_turn {
        selection_was_web = match state.slash() {
            Some(slash) => match slash.session_selection_identity(CHANNEL_DESKTOP, &chat_id) {
                Ok(identity) => {
                    matches!(identity, rclaw_runtime::SelectionIdentity::Web { .. })
                }
                Err(error) => {
                    state.pending_sends.end(&chat_id, token);
                    return Err(error);
                }
            },
            None => false,
        };
        if selection_was_web {
            let denied = match command_class {
                rclaw_runtime::turn::CommandClass::WebForbidden => Err(
                    "工作流命令不能在免费网页模型上运行，请切换到付费模型或去掉 /workflow"
                        .to_string(),
                ),
                _ => crate::c2_entry::require_entry(&webview),
            };
            if let Err(error) = denied {
                state.pending_sends.end(&chat_id, token);
                return Err(error);
            }
        }
    }
    // 发送前行主键快照：空主键首发（expected=None）在 presend 等待期间，会话可能
    // 被批量清空删除、同键被导入/同步重建（库内快照能取到前端尚未观察到的会话）。
    // 用 presend 前后两次【行主键】快照定性：有→无 = 等待期间被删（拒绝重建）；
    // 有→有但主键不同 = 同键换行（拒绝投旧文本）；无→* = 从未存在（真首发，或
    // 等待期间被同步/导入建行——按空主键放行，交运行时建行或追加）。有主键路径
    // 的原等值校验不变。
    let session_store = state.session();
    let row_before = match session_store.as_ref() {
        Some(session) => {
            let chat = chat_id.clone();
            let session = session.clone();
            match run_blocking("校验会话记录", move || {
                session
                    .session_row_id(CHANNEL_DESKTOP, &chat)
                    .map_err(|e| format!("校验会话记录失败：{e}"))
            })
            .await
            {
                Ok(row) => row,
                Err(e) => {
                    state.pending_sends.end(&chat_id, token);
                    return Err(e);
                }
            }
        }
        None => None,
    };
    // 多端同步：这个会话在别的设备上刚写的内容先拉下来，尽量不分叉。不是每次发送都拉：
    // 同步没开或暂停、会话不参与同步、五秒内刚拉过、斜杠命令、上次访问存储失败都直接
    // 跳过；真要拉的时候最多等 `presend_pull_wait_ms`（默认 1.5 秒），到点照常发送。
    if let Some(engine) = state.sync() {
        engine.presend(CHANNEL_DESKTOP, &chat_id, &content).await;
    }
    if !state.pending_sends.still_wanted(&chat_id, token) {
        state.pending_sends.end(&chat_id, token);
        return Err("发送已取消（消息未发送）".to_string());
    }
    // 空主键首发的投递前复核（快照口径见上方注释）：有→无 = 等待期间被删；有→有
    // 但主键不同 = 同键换行——两种都拒绝，不让普通 turn 的首条/追加写入重建已删
    // 会话或污染换行后的新记录。
    let mut row_now_flat: Option<i64> = None;
    if expected_record_id.is_none() {
        if let Some(session) = session_store.as_ref() {
            let chat = chat_id.clone();
            let session = session.clone();
            let row_now = match run_blocking("校验会话记录", move || {
                session
                    .session_row_id(CHANNEL_DESKTOP, &chat)
                    .map_err(|e| format!("校验会话记录失败：{e}"))
            })
            .await
            {
                Ok(row) => row,
                Err(e) => {
                    state.pending_sends.end(&chat_id, token);
                    return Err(e);
                }
            };
            row_now_flat = row_now;
            match (row_before, row_now) {
                (Some(before), Some(now)) if before != now => {
                    state.pending_sends.end(&chat_id, token);
                    return Err("会话记录已变化，消息未发送".to_string());
                }
                (Some(_), None) => {
                    state.pending_sends.end(&chat_id, token);
                    return Err("会话记录已删除，消息未发送".to_string());
                }
                _ => {}
            }
        }
    }
    // 随消息入站的行身份：有主键用绑定值；空主键用快照二读到的行（无→有 =
    // 等待期间被同步/导入建行，按该行续发并交运行时准入复核）；都没有 = 真首发。
    let carried_record_id = if expected_record_id.is_none() {
        row_now_flat
    } else {
        expected_record_id
    };
    // 等待（presend / 改名）期间同键记录可能被删除或重建：按提交时的记录主键复核，
    // 不把消息投到替代记录上。占位会话（expected=None）不受此限——首条消息会创建记录。
    if let (Some(expected), Some(session)) = (expected_record_id, state.session()) {
        let chat = chat_id.clone();
        let actual = match run_blocking("校验会话记录", move || {
            session
                .session_row_id(CHANNEL_DESKTOP, &chat)
                .map_err(|e| format!("校验会话记录失败：{e}"))
        })
        .await
        {
            Ok(actual) => actual,
            Err(e) => {
                // 提前返回也要清理登记，避免集合泄漏。
                state.pending_sends.end(&chat_id, token);
                return Err(e);
            }
        };
        if actual != Some(expected) {
            state.pending_sends.end(&chat_id, token);
            return Err("会话记录已变化，消息未发送".to_string());
        }
    }
    // 最后一次异步复核（行主键快照 / 等值校验）是可等待阶段，等待中的「停止」
    // 要在交给入站队列之前重新结算，否则取消标记被越过、消息照常发出。
    if !state.pending_sends.still_wanted(&chat_id, token) {
        state.pending_sends.end(&chat_id, token);
        return Err("发送已取消（消息未发送）".to_string());
    }
    // C2（设计 v20 §4.1 第 94/121 行，R2 P1-01）：LocalOnly/Compact 在路由解析、
    // 票据消费与附件暂存之前分流。保存的 Web 选择、凭据缺失或目录规范化都不得
    // 影响本地命令；控制消息不需要票据，也不消费附件。
    if !guarded_turn {
        if attachments.as_ref().is_some_and(|list| !list.is_empty()) {
            state.pending_sends.end(&chat_id, token);
            return Err("本地命令不支持附件".to_string());
        }
        let commit_chat = chat_id.clone();
        let pending_sends = state.pending_sends.clone();
        let session_for_commit = state.session();
        // §4.3 CompactAdmission 的 entry_ok：控制命令（`/compact` 等）也必须在
        // 提交闭包里求真实入口位（R17 P1-02）——此前固定传 false 会让有 Web
        // 来源的手动摘要永远落回本地策略。
        let entry_ok_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entry_ok_for_commit = entry_ok_flag.clone();
        let webview_for_entry = webview.clone();
        // R3 P1-10：控制命令同样要在容量允许、真正提交时复核记录身份——此前的
        // 检查与入队之间记录可能被删除并重建（/compact、/goal clear 按键执行）。
        let commit: Box<dyn FnOnce() -> Result<(), String> + Send> = Box::new(move || {
            if let Some(session) = session_for_commit.as_ref() {
                let actual = session
                    .session_row_id(CHANNEL_DESKTOP, &commit_chat)
                    .map_err(|error| format!("校验会话记录失败：{error}"))?;
                if actual != carried_record_id {
                    return Err("会话记录已变化，消息未发送".to_string());
                }
            }
            entry_ok_for_commit.store(
                crate::c2_entry::require_entry(&webview_for_entry).is_ok(),
                std::sync::atomic::Ordering::SeqCst,
            );
            if !pending_sends.try_commit(&commit_chat, token) {
                return Err(crate::agent::CANCELLED_SEND.to_string());
            }
            Ok(())
        });
        let send_result = crate::agent::send_with_web_send_id(
            &app,
            chat_id.clone(),
            content,
            None,
            Vec::new(),
            None,
            None,
            carried_record_id,
            Some(commit),
            Some(cancel_token),
            false,
            carried_record_id.is_none(),
            entry_ok_flag,
            None,
            None,
            client_ref,
            carried_record_id,
            // 本地控制命令不开 turn，不携带 hint。
            None,
            None,
            None,
        )
        .await;
        scope.disarmed = true;
        state.pending_sends.end(&chat_id, token);
        return send_result;
    }
    // ① 提交冻结（§18.1）：路由解析、期望校验、票据消费与身份复核在同一把会话变更锁内
    //    完成，随后立即释放——附件落盘是文件 I/O，不能把锁跨到 I/O 上。
    let slash_owner = state.slash();
    // 锁序（B1）：路由解析可能读厂商状态，**必须在会话变更锁之外**完成；
    // 锁内的分支只做只读复核（`session_selection_identity` 不取厂商锁）。
    // 这两步失败也必须清理待投递登记（R14-09）：不能用 `?` 直接返回。
    let route_candidate = match slash_owner.as_ref() {
        Some(slash) => match slash.session_route("desktop", &chat_id) {
            Ok(route) => Some(route),
            Err(error) => {
                state.pending_sends.end(&chat_id, token);
                return Err(error);
            }
        },
        None => None,
    };
    // `/goal <目标>` 是 starts_turn：Web 路由下必须有点击时票据，否则伪造页面/
    // 队列可直接创建 Web 发送（§4.1）。
    if matches!(command_class, rclaw_runtime::turn::CommandClass::StartsTurn)
        && selection_was_web
        && send_ticket.is_none()
    {
        state.pending_sends.end(&chat_id, token);
        return Err("该命令需要点击发送（缺少发送凭证），请重新发送".to_string());
    }
    // 守卫之后、派发之前选择可能被切走/切回：解析出的路由是 Web 而守卫时不是
    // Web（或守卫未执行），一律按「模型已切换」中止——否则 Paid 守卫 → 切 Web →
    // 派发会绕过免费网页入口门禁。
    if guarded_turn
        && !selection_was_web
        && matches!(
            route_candidate.as_ref(),
            Some(rclaw_runtime::SessionRoute::Web { .. })
        )
    {
        state.pending_sends.end(&chat_id, token);
        return Err("模型已切换，消息未发送（请确认当前模型后重试）".to_string());
    }
    // 代际也要在会话锁外读：`web.generation` 取厂商锁，锁内取会与
    // 「厂商锁 → 会话锁」的签票/落库形成环（B1）。
    let generation_candidate = match route_candidate.as_ref() {
        Some(rclaw_runtime::SessionRoute::Web { model, .. }) => slash_owner
            .as_ref()
            .and_then(|slash| slash.web_models())
            .map(|web| web.generation(model.vendor())),
        _ => None,
    };
    let identity_candidate = match slash_owner.as_ref() {
        Some(slash) => match slash.session_selection_identity("desktop", &chat_id) {
            Ok(identity) => Some(identity),
            Err(error) => {
                state.pending_sends.end(&chat_id, token);
                return Err(error);
            }
        },
        None => None,
    };
    let submit = (|| -> Result<Option<crate::state::SendTicket>, String> {
        let _freeze = match slash_owner.as_ref() {
            Some(slash) => Some(slash.session_mutation_guard()?),
            None => None,
        };
        // 会话锁内重验原始选择未被并发切换（不取厂商锁）。
        if let (Some(slash), Some(identity)) = (slash_owner.as_ref(), identity_candidate.as_ref()) {
            if slash.session_selection_identity_locked("desktop", &chat_id)? != *identity {
                return Err("模型已切换，消息未发送（请确认当前模型后重试）".to_string());
            }
        }
        // 路由在附件落盘前确定：Web 发送的附件绑定本次 send_id 与厂商（§16.5/§17.4），
        // 非法 Web 选择在写副本之前就拒绝（不留下孤儿副本）。
        let route = &route_candidate;
        // §18.1：提交条件签票——UI 按下发送时所见的选择必须仍是服务端当前选择。
        if let Some(expected) = expected.as_ref() {
            let (provider, model) = match route.as_ref() {
                Some(rclaw_runtime::SessionRoute::Web { model, .. }) => {
                    (model.vendor().id().to_string(), model.canonical.clone())
                }
                Some(rclaw_runtime::SessionRoute::Paid { config, .. }) => {
                    (config.name.clone(), config.default_model.clone())
                }
                _ => slash_owner
                    .as_ref()
                    .and_then(|slash| slash.live_provider_summary())
                    .unwrap_or_default(),
            };
            if expected.provider != provider || expected.model != model {
                return Err("模型已切换，消息未发送（请确认当前模型后重试）".to_string());
            }
            if let Some(slash) = slash_owner.as_ref() {
                if expected.revision != slash.session_revision_of("desktop", &chat_id) {
                    return Err("模型状态已更新，消息未发送（请确认当前模型后重试）".to_string());
                }
            }
        }
        // 点击时签发的票据：先只读 peek + 逐项复核（§4.2 票据 lease），真正
        // take 延后到提交闭包里、落库/入队前最后一刻——校验失败不吞掉票据。
        let mut consumed_ticket: Option<crate::state::SendTicket> = None;
        if let Some(ticket_id) = send_ticket.as_deref() {
            let ticket = state
                .send_tickets
                .lock()
                .ok()
                .and_then(|guard| guard.get(ticket_id).cloned());
            let Some(ticket) = ticket else {
                return Err("发送确认已失效，请重新发送".to_string());
            };
            let now = chrono::Utc::now().timestamp();
            let current_generation = generation_candidate;
            let same_route = match route.as_ref() {
                Some(rclaw_runtime::SessionRoute::Web { model, .. }) => {
                    ticket.provider == model.vendor().id() && ticket.model == model.canonical
                }
                Some(rclaw_runtime::SessionRoute::Paid { config, .. }) => {
                    ticket.provider == config.name && ticket.model == config.default_model
                }
                Some(rclaw_runtime::SessionRoute::Default) | None => slash_owner
                    .as_ref()
                    .and_then(|slash| slash.live_provider_summary())
                    .map(|(provider, model)| ticket.provider == provider && ticket.model == model)
                    .unwrap_or(false),
            };
            let revision_now = slash_owner
                .as_ref()
                .map(|slash| slash.session_revision_of(CHANNEL_DESKTOP, &chat_id))
                .unwrap_or_default();
            // 端点身份也必须与点击时一致（同名同模型换 URL 不能复用原票）。
            let current_route_tag = match route.as_ref() {
                Some(rclaw_runtime::SessionRoute::Web { model, .. }) => {
                    Some(format!("web:{}:{}", model.vendor().id(), model.canonical))
                }
                Some(rclaw_runtime::SessionRoute::Paid { config, .. }) => {
                    Some(rclaw_runtime::SlashRegistry::paid_route_tag(config))
                }
                Some(rclaw_runtime::SessionRoute::Default) | None => slash_owner
                    .as_ref()
                    .and_then(|slash| slash.live_route_tag()),
            };
            if now - ticket.created_at > 600
                || ticket.chat_id != chat_id
                || (ticket.record_id.is_some() && ticket.record_id != expected_record_id)
                || !same_route
                || ticket.revision != revision_now
                || ticket.generation != current_generation
                || (ticket.route_tag.is_some() && ticket.route_tag != current_route_tag)
            {
                return Err("排队期间模型或会话已变化，消息未发送；请重新发送".to_string());
            }
            consumed_ticket = Some(ticket);
        }
        Ok(consumed_ticket)
    })();
    let consumed_ticket = match submit {
        Ok(value) => value,
        Err(error) => {
            state.pending_sends.end(&chat_id, token);
            return Err(error);
        }
    };
    // 本地命令/`/compact`：即使会话保存着 Web 选择，也绝不进入 Web 普通发送
    // （无 web_send_id、无 pending_turns、不创建发送副本）。/compact 的来源准入
    // 由摘要 provider 的 has_web_origin 门单独负责。
    let route_candidate = if guarded_turn { route_candidate } else { None };
    let route = route_candidate;
    let web_vendor = match route.as_ref() {
        Some(rclaw_runtime::SessionRoute::Web { model, .. }) => {
            Some(model.vendor().id().to_string())
        }
        _ => None,
    };
    // 结构化附件：先把源文件读成不可变副本（一次读取 + sha256 + create_new），
    // 之后所有路径（Web/付费/排队重发）都只引用副本。
    let client_send_id = client_send_id.and_then(|id| {
        let trimmed = id.trim().to_string();
        let valid = trimmed.len() >= 12
            && trimmed.len() <= 80
            && trimmed.starts_with("send-")
            && trimmed
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
        valid.then_some(trimmed)
    });
    let staging_send_id = match web_vendor.as_deref() {
        Some(_) => client_send_id.unwrap_or_else(|| {
            format!(
                "send-{}-{}",
                chrono::Utc::now().timestamp_millis(),
                rand::random::<u32>()
            )
        }),
        None => format!(
            "att-{}-{}",
            chrono::Utc::now().timestamp_millis(),
            rand::random::<u32>()
        ),
    };
    // C2 配对码（R16–R19 P0）：整批校验在**任何发送副本写入之前**。正文用与配对
    // 解析同口径（先移除全部空白）的规则；文件名用去空白/去前置边界的专用规则。
    // 命中只回固定提示，不回显候选内容。
    let attachment_name_hits = attachments.as_ref().is_some_and(|inputs| {
        inputs.iter().any(|input| {
            let name = input
                .name
                .as_deref()
                .filter(|name| !name.is_empty())
                .or_else(|| {
                    std::path::Path::new(&input.rel_path)
                        .file_name()
                        .and_then(|name| name.to_str())
                })
                .unwrap_or("");
            rclaw_store::redact::contains_pairing_code_in_filename(name)
        })
    });
    if rclaw_store::redact::contains_pairing_code_in_chat_text(&content) || attachment_name_hits {
        state.pending_sends.end(&chat_id, token);
        return Err(
            "消息包含多端同步配对码，已拦截；配对码请只在「设置 → 多端同步」中使用".to_string(),
        );
    }
    // ② 附件副本（锁外）：一次读取 + sha256 + create_new；之后所有路径都只引用副本。
    let mut attachment_refs: Vec<rclaw_core::ContentBlock> = Vec::new();
    if let Some(inputs) = attachments.as_ref() {
        for (index, input) in inputs.iter().enumerate() {
            match stage_attachment(
                &base,
                expected_record_id.unwrap_or(0),
                &staging_send_id,
                index,
                web_vendor.as_deref(),
                input,
            ) {
                Ok(block) => {
                    // 实际落盘名称再查一次（客户端传入的 name 只是提示）。命中时
                    // 清理本批已创建的副本，保证拒绝后不留任何发送副本。
                    if let rclaw_core::ContentBlock::AttachmentRef { name, .. } = &block {
                        if rclaw_store::redact::contains_pairing_code_in_filename(name) {
                            // 当前副本也要清理：stage_attachment 已写入磁盘。
                            let mut all = attachment_refs.clone();
                            all.push(block.clone());
                            cleanup_staged_attachments(&base, &all);
                            state.pending_sends.end(&chat_id, token);
                            return Err("附件文件名包含多端同步配对码，已拦截；请改名后重新选择"
                                .to_string());
                        }
                    }
                    attachment_refs.push(block.clone());
                    if let Ok(mut staged) = scope_attachments.lock() {
                        staged.push(block);
                    }
                }
                Err(error) => {
                    cleanup_staged_attachments(&base, &attachment_refs);
                    state.pending_sends.end(&chat_id, token);
                    return Err(error);
                }
            }
        }
    }

    // ③ 提交闸门（§18.1 / A01）：下面的闭包在 `send_with_web_send_id` **拿到总线容量
    //    之后、入队之前**执行，中间没有 await。锁序 vendor 闸门 → 会话变更锁 → SQLite；
    //    闸门与锁内只做只读复核（不回调会重新取厂商锁的入口）。
    // §4.3 CompactAdmission 的 entry_ok：由提交闭包在**实际提交边界**写入（求值在
    // 总线容量预约之后），消费方入队前读取（R16 P1-04）。
    let entry_ok_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pending_sends = state.pending_sends.clone();
    let slash_for_commit = slash_owner.clone();
    // Web 持久提交的删除登记裁决句柄（P0-1）：提交点即时询问运行时的删除登记
    //（行域墓碑 / 无绑定门 / 批量清理占位）。
    let lifecycle_for_commit = state.session_lifecycle();
    let app_for_commit = app.clone();
    let webview_for_entry = webview.clone();
    let entry_ok_for_commit = entry_ok_flag.clone();
    // 总线消息上的 Web 票据 id：只有提交闸门成功（票据已落库）后它才会随消息入队。
    // B06：带票时以**票内 send_id**为准——客户端独立改写即拒绝（防同文票借道）。
    let web_send_id = web_vendor.as_deref().map(|_| {
        if let Some(frozen) = consumed_ticket
            .as_ref()
            .and_then(|ticket| ticket.send_id.as_deref())
        {
            if frozen != staging_send_id {
                return Err("发送凭证与提交身份不一致，消息未发送；请重新发送".to_string());
            }
        }
        Ok(staging_send_id.clone())
    });
    let web_send_id = match web_send_id {
        Some(result) => Some(result?),
        None => None,
    };
    let commit: Box<dyn FnOnce() -> Result<(), String> + Send> =
        if let Some(rclaw_runtime::SessionRoute::Web { model, .. }) = route.as_ref() {
            let vendor = model.vendor();
            let canonical = model.canonical.clone();
            // 票面选择身份用**实际生效**的档位/搜索（R19-03）：运行时按目录规范化
            // 后的值执行（无效档位回退默认、无搜索能力按关闭），签票必须同口径，
            // 否则「KV 未写档位 + 目录有默认档位」会让重投把 null 与默认值判成漂移。
            let (route_effort, route_search) = match route.as_ref() {
                Some(rclaw_runtime::SessionRoute::Web { effort, search, .. }) => {
                    (effort.clone(), *search)
                }
                _ => (None, false),
            };
            let ticket = consumed_ticket.clone();
            let ticket_id = send_ticket.clone();
            let chat = chat_id.clone();
            let send_id = staging_send_id.clone();
            let mut message = rclaw_core::Message::plain(rclaw_core::Role::User, content.clone());
            message.content.extend(attachment_refs.iter().cloned());
            let persist_record = ticket
                .as_ref()
                .map(|ticket| ticket.record_id)
                .unwrap_or(expected_record_id);
            Box::new(move || {
                // 票面身份 × 二读身份统一裁决（P1-1 dsh）：绑定行 = 票面行，二读
                // 没有行（票面也无）→ 无绑定首发；二读升出之行 → **升格为绑定行**
                // 提交（require_absent 转 false，create 事务内做行等值核验），不再
                // 按「缺席票遇到行」误拒。唯一拒绝：票面行与二读行不同源（正文可能
                // 落进另一行再被运行时丢弃）。幽灵窗口由 commit_epoch（签票冻结 /
                // 删除事务推进 / 落库同事务核验）闭合。
                let bound = persist_record.or(carried_record_id);
                let require_absent = bound.is_none();
                match (persist_record, carried_record_id) {
                    (Some(ticket_row), Some(carried)) if ticket_row != carried => {
                        return Err("会话记录已变化，消息未发送".to_string());
                    }
                    _ => {}
                }
                // 删除登记即时裁决（P0-1，票面/二读都是「无绑定」时唯一还开着
                // 的窗口）：二读之后同步建行、批删又删掉它、提交点此刻查无行——
                // 缺席复核会通过并建出幽灵行。键仍被删除登记（墓碑/门/清理
                // 占位）拦住就拒绝；agent 未启动视为不可准许。
                match lifecycle_for_commit.as_ref() {
                    Some(lifecycle) => {
                        if !lifecycle.web_commit_admissible(CHANNEL_DESKTOP, &chat, bound) {
                            return Err("会话记录已变化，消息未发送".to_string());
                        }
                    }
                    // agent 未启动：无从核验删除登记，保守拒绝（提交闸门重试路径
                    // 会在启动后重新走完整校验）。
                    None => return Err("agent 尚未启动".to_string()),
                }
                let slash = slash_for_commit.clone().ok_or("agent 尚未启动")?;
                let web = slash.web_models().ok_or("免费网页模型未启用")?;
                let web_gate = web.clone();
                let state = app_for_commit.state::<AppState>();
                // 普通会话游客/账号分流（r1-P0-2/7）：Glm 落库按聊天身份闸门。
                let commit_closure = |snapshot: &rclaw_runtime::web_models::PublishedCredential| {
                    // 会话变更锁：模型/档位/搜索 setter 与落库互斥。
                    let _freeze = slash.session_mutation_guard()?;
                    let identity =
                        slash.session_selection_identity_locked(CHANNEL_DESKTOP, &chat)?;
                    let canonical_now = match &identity {
                        rclaw_runtime::SelectionIdentity::Web { canonical, .. } => {
                            canonical.clone()
                        }
                        _ => String::new(),
                    };
                    if canonical_now != canonical {
                        return Err("提交时模型已变化，消息未发送；请重新发送".to_string());
                    }
                    let revision = slash.session_revision_of(CHANNEL_DESKTOP, &chat);
                    if let Some(ticket) = ticket.as_ref() {
                        if ticket.provider != vendor.id()
                            || ticket.model != canonical
                            || ticket.revision != revision
                            || ticket.generation != Some(snapshot.generation)
                        {
                            return Err(
                                "提交时模型或登录态已变化，消息未发送；请重新发送".to_string()
                            );
                        }
                    }
                    // §8.19：点击时冻结的有序**外发字段**（name/MIME/size/SHA/顺序）
                    // 必须与本次实际副本一致；路径不比较（源路径 vs 副本路径必然不同，
                    // R16 P0-01）。旧票缺描述时有附件必须重新确认；确认后附件被移除
                    // 同样要求重新确认。
                    if let Some(lease) = ticket.as_ref() {
                        let actual_non_empty = message.content.iter().any(|block| {
                            matches!(block, rclaw_core::ContentBlock::AttachmentRef { .. })
                        });
                        match (lease.media.as_deref(), actual_non_empty) {
                            (Some(expected), true)
                                if !media_signature_matches(expected, &message.content) =>
                            {
                                return Err(
                                "附件的名称/MIME/大小与确认时不一致，消息未发送；请重新选择后发送"
                                    .to_string(),
                            );
                            }
                            (None, true) => {
                                return Err(
                                    "附件缺少确认时的媒体见证，消息未发送；请重新发送并确认"
                                        .to_string(),
                                );
                            }
                            (Some(_), false) => {
                                return Err("确认后的附件已被移除，消息未发送；请重新发送并确认"
                                    .to_string());
                            }
                            _ => {}
                        }
                    }
                    // 目录按闸门冻结的账号复核：模型仍在（资格门已删，仅保留存在性）。
                    web_gate
                        .resolve_at_fingerprint(&canonical, &snapshot.fingerprint)
                        .ok_or_else(|| {
                            format!(
                                "免费模型「{}」已不可用，请重新选择",
                                rclaw_store::redact::safe_display_text(&canonical, "未知模型")
                            )
                        })?;
                    // §4.3：在提交边界（容量已取得、纯校验已过）计算入口事实。
                    // 普通 Web 发送要求入口此刻真实成立（Ready）：Closed/Waiting 时
                    // 必须在这里拒绝，不能只采样一个 false 继续取票/落库/入队
                    //（R17 P1-02——删除入口后旧队列项仍能发出去就是绕过）。
                    if let Err(error) = crate::c2_entry::require_entry(&webview_for_entry) {
                        return Err(format!("{error}；消息未发送"));
                    }
                    entry_ok_for_commit.store(true, std::sync::atomic::Ordering::SeqCst);
                    // 会话句柄在校验阶段就取好：take 之后不再有会失败的获取步骤。
                    let session = state.session().ok_or("agent 尚未启动")?;
                    // 取消提交点紧邻取票、位于全部纯校验之后（R16 P1-03）：取消先赢
                    // 则完全不接管票据/持久票；过了这一点只剩「取票 + 落库 + 入队」。
                    if !pending_sends.try_commit(&chat, token) {
                        return Err(crate::agent::CANCELLED_SEND.to_string());
                    }
                    // §4.2 票据 lease：落库前最后一刻 take（必须是 peek 时的同一张票）。
                    if let (Some(ticket_id), Some(lease)) = (ticket_id.as_deref(), ticket.as_ref())
                    {
                        take_send_ticket(state.inner(), ticket_id, lease)?;
                    }
                    let created = session
                        .create_web_send(
                            "desktop",
                            &chat,
                            &message,
                            &rclaw_store::web_store::MessageMeta::user_chat(),
                            &send_id,
                            &canonical,
                            revision,
                            snapshot.generation,
                            bound,
                            require_absent,
                            // 闸门快照就是本次发布的账号身份：票据代际一致即同一账号，
                            // 跨进程重启后靠它证明「还是这个人」（R14-02）。
                            &snapshot.fingerprint,
                            &rclaw_runtime::web_models::attachments_digest(&message.content),
                            // 跨重启见证：正文摘要 + 凭据发布身份（A02）。
                            &rclaw_runtime::web_models::content_digest(&message),
                            &rclaw_runtime::web_models::credential_publish_id(
                                vendor,
                                &snapshot.credential,
                            ),
                            // 选择身份（v11，R18-06）：effort/search 与 canonical 一起冻结。
                            &serde_json::json!({
                                "effort": route_effort,
                                "search": route_search,
                            })
                            .to_string(),
                            // 提交代次核验（P0-1）：票面冻结值与落库同事务比对，
                            // 签票后任何删除事务推进代次都会在这里被拒。
                            ticket.as_ref().map(|lease| lease.commit_epoch).unwrap_or(0),
                            chrono::Utc::now().timestamp(),
                        )
                        .map_err(|error| format!("保存发送失败: {error}"))
                        .map(|_row| ());
                    match created {
                        Ok(()) => Ok(()),
                        Err(error) => {
                            // 事务失败时还没有持久票：仅当槽位未被替代时把原票放回，
                            // 让用户可原样重试（§4.2 lease 回退；R15 P1-03）。
                            if let (Some(ticket_id), Some(lease)) =
                                (ticket_id.as_deref(), ticket.as_ref())
                            {
                                restore_send_ticket(state.inner(), ticket_id, lease.clone());
                            }
                            Err(error)
                        }
                    }
                };
                let gated = if vendor == rclaw_llm::web::WebVendor::Glm {
                    web.with_chat_credential_gate(vendor, commit_closure)
                } else {
                    web.with_credential_gate(vendor, commit_closure)
                };
                match gated {
                    Some(result) => result,
                    None => Err("登录态正在变更，消息未发送；请稍后重试".to_string()),
                }
            })
        } else {
            // 付费 / 默认 / 控制命令：没有持久票据，提交点只推进登记状态。
            // 附件读取授权不在这里登记（R19-01）：运行时按持久记录判定——
            // 只有被接受并落库的发送，其副本才属于该会话（跨会话不可见、
            // 取消/被拒不留许可、重启后历史仍可读）。
            let commit_chat = chat_id.clone();
            let commit_ticket_id = send_ticket.clone();
            let commit_lease = consumed_ticket.clone();
            let entry_ok_for_paid = entry_ok_for_commit.clone();
            let webview_for_paid = webview_for_entry.clone();
            Box::new(move || {
                entry_ok_for_paid.store(
                    crate::c2_entry::require_entry(&webview_for_paid).is_ok(),
                    std::sync::atomic::Ordering::SeqCst,
                );
                if !pending_sends.try_commit(&commit_chat, token) {
                    return Err(crate::agent::CANCELLED_SEND.to_string());
                }
                // §4.2 票据 lease：入队前最后一刻 take（必须是 peek 时的同一张票）。
                if let (Some(ticket_id), Some(lease)) =
                    (commit_ticket_id.as_deref(), commit_lease.as_ref())
                {
                    take_send_ticket(app_for_commit.state::<AppState>().inner(), ticket_id, lease)?;
                }
                Ok(())
            })
        };
    // 投递身份只用票据冻结的那一份（R15 P2-01）：带票时**不再**从 live 回填缺失
    // 字段；票面标签缺失直接失败。无票入口（本地控制命令）才按当前路由生成。
    let route_tag = if let Some(ticket) = consumed_ticket.as_ref() {
        match ticket.route_tag.clone() {
            Some(tag) => Some(tag),
            None => {
                // scope Drop 负责回收登记与暂存副本。
                return Err("发送凭证缺少冻结路由身份，消息未发送；请重新发送".to_string());
            }
        }
    } else {
        match route.as_ref() {
            Some(rclaw_runtime::SessionRoute::Web { model, .. }) => {
                Some(format!("web:{}:{}", model.vendor().id(), model.canonical))
            }
            Some(rclaw_runtime::SessionRoute::Paid { config, .. }) => {
                Some(rclaw_runtime::SlashRegistry::paid_route_tag(config))
            }
            Some(rclaw_runtime::SessionRoute::Default) | None => {
                state.slash().and_then(|slash| slash.live_route_tag())
            }
        }
    };
    // 付费插队/延期入口要用「提交时的会话身份」复核（R7）：把票据冻结的
    // 选择版本与会话记录一并带上。
    let submit_revision = consumed_ticket.as_ref().map(|ticket| ticket.revision);
    let submit_record = consumed_ticket.as_ref().and_then(|ticket| ticket.record_id);
    // 首条消息（票据/期望都无记录）：提交时要求会话不存在（R7/B8 的缺席语义）。
    let submit_record_absent = consumed_ticket
        .as_ref()
        .map(|ticket| ticket.record_id.is_none())
        .unwrap_or(expected_record_id.is_none());
    let send_result = crate::agent::send_with_web_send_id(
        &app,
        chat_id.clone(),
        content,
        web_send_id,
        attachment_refs.clone(),
        route_tag,
        submit_revision,
        submit_record,
        Some(commit),
        Some(cancel_token),
        false,
        submit_record_absent,
        entry_ok_flag,
        None,
        None,
        client_ref,
        carried_record_id,
        workspace_hint,
        workspace_hint_project_id,
        workspace_hint_version,
    )
    .await;
    // 正常返回：守卫 disarm（登记/清理已由上方显式路径处理，R14-09/P2）。
    scope.disarmed = true;
    state.pending_sends.end(&chat_id, token);
    if send_result.is_err() {
        // 闸门返回 Err 时**本请求**没有持久票据（签票在闸门内、成功后同步入队），
        // 只需回收暂存副本。不得按 staging_send_id 做 pending 收口：同一张票可能
        // 已被并发请求成功提交（赢家即将入队），输家拒绝会把赢家的票改成
        // rejected（R15 P0-04）。持久票的收尾只属于成功创建/取得交接的所有者。
        cleanup_staged_attachments(&base, &attachment_refs);
    }
    send_result
}

/// 取消指定会话的 running turn（复用 /cancel 语义：路由层立即回执）。
#[tauri::command]
pub async fn cancel(
    app: AppHandle,
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<(), String> {
    // 还在 presend 里排队的待投递：runtime 此时还没有 turn，/cancel 管不到它，
    // 必须先按会话撤销（见 `PendingSends`）。
    state.pending_sends.cancel(&chat_id);
    agent::send(&app, chat_id, "/cancel".to_string(), None, None).await
}

// ---------------------------------------------------------------------------
// 多会话：列表 / 历史 / 归档 / 恢复
// ---------------------------------------------------------------------------

/// 会话列表条目。
#[derive(Debug, Serialize)]
pub struct ChatDto {
    pub chat_id: String,
    /// `session.id` 行主键：同 chat_id 重建后变化，删除时用来拒绝旧确认。
    pub record_id: i64,
    /// 本机首发建行的提交关联，供错过实时通知的前端补领一次。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// 用户自定义名（存在库里，经 chat_rename 写入，跟着会话同步）优先；
    /// 无自定义名时 = 首条用户消息截断。
    pub title: String,
    /// 最后修改时间（unix 毫秒；每次追加消息时刷新）。
    pub updated_at: u64,
    pub archived: bool,
    /// 是否置顶（chat_pin 写入；置顶排在列表最前，跟着会话同步）。
    pub pinned: bool,
}

/// 会话相关命令都是同步 SQLite 读写（`SessionStore` 单连接 + 互斥锁：正在跑的
/// turn 写事务期间读会排队）。放到阻塞线程池执行，不占 Tauri 异步运行时的工作线程。
async fn run_blocking<T, F>(label: &str, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| format!("{label}任务失败: {e}"))?
}

#[tauri::command]
pub async fn chat_list(state: State<'_, AppState>) -> Result<Vec<ChatDto>, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let layout = state.layout();
    // 查询开始前已有回执的行若不在快照里，说明已删除。查询期间新建的行留待下次。
    let before = state
        .created_sessions
        .lock()
        .ok()
        .and_then(|m| m.keys().copied().max());
    let mut chats = run_blocking("读取会话列表", move || {
        // 用户自定义会话名（存在库里）优先于派生标题。标题、置顶、摘要、派生标题
        // 在同一读事务里取：删除并重建同一 chat_id 时，分几次读会互相串新旧记录。
        let (custom_titles, pins, summaries, derived_titles) = session
            .session_list_snapshot(CHANNEL_DESKTOP)
            .map_err(|e| format!("读取会话列表失败: {e}"))?;
        let mut out = Vec::new();
        for summary in summaries {
            let chat_id = summary.chat_id;
            // Bot Mode：群成员会话（grp-…）是编排内部会话，不进用户会话列表。
            if chat_id.starts_with("grp-") {
                continue;
            }
            let mut derived = derived_titles.get(&chat_id).cloned().unwrap_or_default();
            // Bot Mode：bot 收件箱的首条「用户」消息往往是队友交接信封
            // （Message from 🤖 …），原文当标题不可读；改用 bot 显示名。
            if let Some(name) = rclaw_store::bots::bot_name_for_chat(&chat_id) {
                if let Some(def) = layout
                    .as_ref()
                    .and_then(|layout| rclaw_store::BotStore::new(&layout.base).get(name).ok())
                {
                    derived = format!("🤖 {}", def.title);
                }
            }
            let title = custom_titles.get(&chat_id).cloned().unwrap_or(derived);
            let pinned = pins.contains_key(&chat_id);
            out.push(ChatDto {
                chat_id,
                record_id: summary.row_id,
                created_by: None,
                title,
                updated_at: summary.updated_at.max(0) as u64,
                archived: summary.archived,
                pinned,
            });
        }
        // 置顶优先，其余按最后修改时间倒序。
        out.sort_by_key(|c| (std::cmp::Reverse(c.pinned), std::cmp::Reverse(c.updated_at)));
        Ok(out)
    })
    .await?;
    if let Ok(mut created) = state.created_sessions.lock() {
        attach_creation_receipts(&mut chats, &mut created, before);
    }
    Ok(chats)
}

fn attach_creation_receipts(
    chats: &mut [ChatDto],
    created: &mut std::collections::HashMap<i64, String>,
    before: Option<i64>,
) {
    for chat in chats {
        if created.is_empty() {
            return;
        }
        chat.created_by = created.remove(&chat.record_id);
    }
    if let Some(last) = before {
        created.retain(|&id, _| id > last);
    }
}

/// 重命名会话（双击 / 右键菜单触发行内编辑）。标题去空白后为空 = 恢复自动派生标题。
/// 标题存在库里（`kv`），不动会话记录本身；参与同步的会话，新名字随后传到其他设备。
///
/// `expected_record_id`：界面进入编辑时那一行的记录主键（本地占位为空）。写入事务内
/// 校验「这条会话仍是界面看到的那条」，防止同步删除后同 chat_id 重建的记录被误改。
#[tauri::command]
pub async fn chat_rename(
    state: State<'_, AppState>,
    chat_id: String,
    title: String,
    expected_record_id: Option<i64>,
) -> Result<(), String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    if title.trim().chars().count() > 120 {
        return Err("会话名过长（上限 120 字符）".to_string());
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("重命名会话", move || {
        session
            .set_session_title_checked(CHANNEL_DESKTOP, &chat_id, title.trim(), expected_record_id)
            .map_err(|e| format!("重命名会话失败: {e}"))
    })
    .await?;
    notify_sync_local_change(&state);
    Ok(())
}

/// 会话行主键查询的实现：命令层只做参数注入（非法 id / agent 未启动 / 正常查询
/// 都在这里判定，便于单测；Tauri 命令本身不持有可构造的 State）。
async fn chat_record_id_impl(
    session: Option<rclaw_store::session::SessionStore>,
    chat_id: String,
) -> Result<Option<i64>, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let session = session.ok_or("agent 尚未启动")?;
    run_blocking("查询会话记录", move || {
        session
            .session_row_id(CHANNEL_DESKTOP, &chat_id)
            .map_err(|e| format!("查询会话记录失败：{e}"))
    })
    .await
}

/// 会话行主键（不存在 → `None`）。占位改名竞态的重试用它做**定向**查询；不拉整张
/// 会话列表，避免一次慢 `chat_list` 把同会话后续改名挡在写队列里。
///
/// 命令层只做 `State` 注入与一行转发，**没有独立逻辑，故不单独测试**（Tauri 的
/// `State` 无法在单测里构造）；参数校验/查询/错误文案都在 `chat_record_id_impl`
/// （`chat_record_id_tests` 覆盖 impl、闭包结果与 JoinError）。把逻辑搬回这里前请补测试。
#[tauri::command]
pub async fn chat_record_id(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<Option<i64>, String> {
    chat_record_id_impl(state.session(), chat_id).await
}

/// 置顶 / 取消置顶会话（侧栏右键/长按菜单）。置顶存在库里（`kv`），跟着会话同步；
/// 列表读取侧 pinned 优先排序。行主键必传：本地空占位（还没有落库记录）不可置顶，
/// 同 chat_id 被重建时旧确认也会被拒绝。
#[tauri::command]
pub async fn chat_pin(
    state: State<'_, AppState>,
    chat_id: String,
    pinned: bool,
    expected_record_id: i64,
) -> Result<(), String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("更新会话置顶", move || {
        session
            .set_session_pin_checked(CHANNEL_DESKTOP, &chat_id, pinned, Some(expected_record_id))
            .map_err(|e| format!("更新会话置顶失败: {e}"))
    })
    .await?;
    notify_sync_local_change(&state);
    Ok(())
}

/// 会话的属性（标题、归档、置顶）改了：告诉同步引擎去发布。引擎自己的定期检查只看有没有
/// 新消息，属性的变化要宿主说一声。不阻塞；同步没开时什么都不做。
fn notify_sync_local_change(state: &AppState) {
    if let Some(engine) = state.sync() {
        engine.notify(rclaw_sync::engine::Trigger::LocalChange);
    }
}

// ---------------------------------------------------------------------------
// 侧栏项目分组（docs/projects-sidebar-design.md）。目录路径只在本机生效，
// 所以这里的所有写操作都不触发 notify_sync_local_change。
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
pub struct ProjectMemberDto {
    pub chat_id: String,
    /// 归属提交时捕获的 session 行主键（换代防线）。
    pub record_id: i64,
}

#[derive(serde::Serialize)]
pub struct ProjectDto {
    pub id: i64,
    pub name: String,
    pub position: i64,
    pub pinned: bool,
    pub deleted_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// 项目工作目录（docs/projects-directory-design.md v3 §5；本机数据）。
    pub dir: Option<String>,
    pub members: Vec<ProjectMemberDto>,
}

fn project_dto(p: rclaw_store::project::Project) -> ProjectDto {
    ProjectDto {
        id: p.id,
        name: p.name,
        position: p.position,
        pinned: p.pinned,
        deleted_at: p.deleted_at,
        created_at: p.created_at,
        updated_at: p.updated_at,
        dir: p.dir,
        members: p
            .members
            .into_iter()
            .map(|m| ProjectMemberDto {
                chat_id: m.chat_id,
                record_id: m.record_id,
            })
            .collect(),
    }
}

/// 编辑弹窗的成员变更项（增/删共用；record_id = 编辑时捕获的行主键）。
#[derive(serde::Deserialize)]
pub struct ProjectMemberChange {
    pub chat_id: String,
    pub record_id: i64,
}

fn project_change_to_pair(items: Vec<ProjectMemberChange>) -> Result<Vec<(String, i64)>, String> {
    items
        .into_iter()
        .map(|c| {
            if !is_valid_chat_id(&c.chat_id) {
                return Err(format!("非法会话 id: {}", c.chat_id));
            }
            Ok((c.chat_id, c.record_id))
        })
        .collect()
}

/// 项目列表回包（R7-P2-01）：列表与归属版本表出自**同一读快照**——分两次
/// IPC/两次查询时，期间的移出会让 UI 组合出「旧列表 + 新版本」。
/// R8-P1-01：Tauri 命令**返回值**不做参数那样的 camelCase 转换，必须显式
/// rename——前端按 `membershipVersions` 取用（否则 undefined → 待归属主路径
/// 在 `versions[chatId]` 处 TypeError）。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectListDto {
    pub projects: Vec<ProjectDto>,
    pub membership_versions: std::collections::HashMap<String, u64>,
}

#[tauri::command]
pub async fn project_list(
    state: State<'_, AppState>,
    include_deleted: bool,
) -> Result<ProjectListDto, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("读取项目列表", move || {
        session
            .projects()
            .list_with_membership_versions(include_deleted)
            .map(|(list, versions)| ProjectListDto {
                projects: list.into_iter().map(project_dto).collect(),
                membership_versions: versions,
            })
            .map_err(|e| format!("读取项目列表失败: {e}"))
    })
    .await
}

/// 原生目录选择框（docs/projects-directory-design.md v3 §5 pick_dir）：返回用户
/// 选中的目录路径（未规范化——落库前的存在/禁区校验由 project_create/project_edit
/// 的 validate_project_dir 统一做）。取消 = None。
///
/// Android 不编译 rfd（scoped storage 无路径语义），命令返回 None；UI 侧也按
/// isAndroidDevice 隐藏入口。
#[tauri::command]
pub async fn pick_dir() -> Result<Option<String>, String> {
    #[cfg(target_os = "android")]
    {
        Ok(None)
    }
    #[cfg(not(target_os = "android"))]
    {
        // 对话框必须占住前台焦点，且 rfd 同步阻塞——放阻塞线程池，不占 async 运行时。
        // R12-P1-02：原生路径必须**无损**转成 String——to_string_lossy 会把非法
        // UTF-8 字节折叠成 U+FFFD，两个不同目录（原始字节 vs 合法 U+FFFD 名）
        // 会得到同一保存值，首次保存即可绑到另一个目录。无法无损表示则明确拒绝。
        // R14-P1-01/P1-02：Linux 走 rfd 的 gtk3 后端（Cargo.toml 按目标启用）——
        // 直接返回原生文件名字节，不经 zenity 文本协议/控制台编码转换，尾空白、
        // CR、非 UTF-8 名称都不会在选择器层被改写（非 UTF-8 由 rfd 按取消返回）。
        let picked = run_blocking("选择目录", || {
            match rfd::FileDialog::new()
                .set_title("选择项目工作目录")
                .pick_folder()
            {
                None => Ok(None),
                Some(path) => path.into_os_string().into_string().map(Some).map_err(|_| {
                    "所选目录名称包含无法表示的字符（非 UTF-8），暂不支持".to_string()
                }),
            }
        })
        .await?;
        Ok(picked)
    }
}

#[tauri::command]
pub async fn project_create(
    state: State<'_, AppState>,
    name: String,
    dir: Option<String>,
) -> Result<ProjectDto, String> {
    let name = name.trim().to_string();
    let name = if name.is_empty() {
        "新项目".to_string()
    } else {
        name
    };
    let session = state.session().ok_or("agent 尚未启动")?;
    // 目录校验（canonicalize/exists 是文件系统 I/O）放进同一个阻塞任务
    // （codex r2 P3-07）：网络盘路径不得阻塞 Tauri 的 async worker。
    run_blocking("创建项目", move || {
        let dir = dir.map(|value| validate_project_dir(&value)).transpose()?;
        session
            .projects()
            .create(&name, dir.as_deref())
            .map(project_dto)
            .map_err(|e| format!("创建项目失败: {e}"))
    })
    .await
}

/// 项目目录的命令层校验（docs/projects-directory-design.md v3 §5，codex r2 P1-09）：
/// 存在且是目录、非文件系统根 / home / agent storage 及其祖先与子树、非 sync 保护区；
/// 符号链接 canonicalize 后复检并返回物理路径（UI 展示物理落点）。store 层只守形态。
fn validate_project_dir(raw: &str) -> Result<String, String> {
    use std::path::{Path, PathBuf};
    // R11-P1-02：路径必须按原值使用。trim 会把「末级目录名仅为空白」的选择
    // 扩成父目录（整层同级目录进入默认写入范围），或把尾空白目录绑到另一个
    // 同名目录。首尾空白视为不可无损表示，直接拒绝而不是改写后继续绑定。
    if raw.trim() != raw {
        return Err("项目目录路径首尾含空白字符，无法无损绑定；请重命名目录后再选择".to_string());
    }
    let path = Path::new(raw);
    if path.as_os_str().is_empty() {
        return Err("项目目录不能为空".to_string());
    }
    // 相对路径先拒绝（codex r1 P2-01）：canonicalize 会把它按【进程 cwd】展开成
    // 另一个合法目录——store 校验前必须拦住，落库值只能是用户显式给出的绝对路径。
    if !path.is_absolute() {
        return Err("项目目录必须是绝对路径".to_string());
    }
    // 物理落点（跟随符号链接/junction）：canonicalize 失败 = 不存在。
    let physical: PathBuf = path
        .canonicalize()
        .map_err(|error| format!("项目目录不存在或不可访问: {error}"))?;
    if !physical.is_dir() {
        return Err("项目目录不是文件夹".to_string());
    }
    // 文件系统根 / home：整盘授权面过大（codex r2 P1-09）。
    if physical.parent().is_none() {
        return Err("项目目录不能是文件系统根".to_string());
    }
    // Windows 比较两侧必须同处【物理表示】（codex r1 P0-03）：canonicalize 产物带
    // `\\?\` verbatim 前缀，普通 home/storage 拼接不带——starts_with 的前缀分量
    // 不同会让「home 内 / 存储区重叠」全部漏判。home（及其下的 agent）一并
    // canonicalize 后再比对；canonicalize 失败（目录不存在）时用原值兜底，
    // 但 agent 目录由运行时保证存在。
    let home = crate::home::resolve_home();
    let home_c = home.canonicalize().unwrap_or_else(|_| home.clone());
    if physical == home_c || physical.starts_with(&home_c) {
        // resolve_home() 是 RClaw 数据目录（~/.rclaw / %APPDATA%\RClaw），不是 OS
        // 主目录——文案按实际口径（codex r2 P3-02）。agent 存储子树另有专门检查。
        return Err("项目目录不能位于 RClaw 数据目录内".to_string());
    }
    // agent storage base 及其祖先与子树：防 prompt 注入写 skills/config、防
    // `delete .` 递归删代理存储（codex r2 P1-06/P1-09）。
    // agent storage base：cfg.agent.base_dir 由宿主装配为 <home>/agent
    // （start_agent_inner/assemble_apk_agent 同源），此处按同一规则推导。
    let storage = home_c.join("agent");
    let storage_c = storage.canonicalize().unwrap_or(storage);
    if physical.starts_with(&storage_c) || storage_c.starts_with(&physical) {
        return Err("项目目录不能与代理存储目录重叠".to_string());
    }
    if physical.join("sync").exists() {
        return Err("项目目录不能包含多端同步保护区".to_string());
    }
    // R12-P1-02：物理路径必须无损转成 String（非 UTF-8 直接拒绝）。to_string_lossy
    // 会把非法字节折叠成 U+FFFD——两个不同目录（原始字节 vs 合法 U+FFFD 名）会
    // 得到同一保存值，开轮按保存值解析就会绑到另一个目录。
    let physical_text = physical
        .to_str()
        .ok_or_else(|| "项目目录路径包含无法表示的字符（非 UTF-8），暂不支持".to_string())?;
    Ok(physical_text.replace(std::path::MAIN_SEPARATOR_STR, "/"))
}

/// 目录编辑三态的 IPC 载荷（codex r1 P1-06）：不能用 `Option<Option<String>>`——
/// Tauri 2.11 的 IPC 层把「缺字段」与「JSON null」都交给外层 Option 的
/// `visit_none`，null 到达时无法与 Keep 区分，Clear 不可达。显式 tag 枚举无歧义。
/// pub：tauri::command 的参数类型须对 generate_handler! 宏可见。
#[derive(serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DirEditInput {
    Keep,
    Clear,
    Set { path: String },
}

#[tauri::command]
pub async fn project_edit(
    state: State<'_, AppState>,
    id: i64,
    name: Option<String>,
    added: Vec<ProjectMemberChange>,
    removed: Vec<ProjectMemberChange>,
    dir: Option<DirEditInput>,
) -> Result<ProjectDto, String> {
    // dir 三态（docs §5）：None/Keep = 不动目录（改名/成员编辑）、Clear = 清除、
    // Set = 物理化校验后写入。
    let added = project_change_to_pair(added)?;
    let removed = project_change_to_pair(removed)?;
    let session = state.session().ok_or("agent 尚未启动")?;
    // 返回提交后的项目快照（codex r2 P2-02）：调用方据此立即更新前端项目缓存，
    // 占位登记的目录冻结不再依赖后续 project_list IPC 的成败。Set 分支的目录
    // 物理化校验同样在阻塞任务里做（codex r2 P3-07）。
    run_blocking("编辑项目", move || {
        let dir = match dir {
            None | Some(DirEditInput::Keep) => rclaw_store::project::DirEdit::Keep,
            Some(DirEditInput::Clear) => rclaw_store::project::DirEdit::Clear,
            Some(DirEditInput::Set { path }) => {
                let physical = validate_project_dir(&path)?;
                rclaw_store::project::DirEdit::Set(physical)
            }
        };
        // edit 随提交返回完整快照（含成员，R3-P1-04）：不再提交后单独 get——
        // 那次读失败会把「已生效的编辑」误判成未生效，且旧 get 不带成员，
        // 回包覆盖缓存会清空正式成员。
        session
            .projects()
            .edit(id, name.as_deref(), &added, &removed, dir)
            .map(project_dto)
            .map_err(|e| format!("编辑项目失败: {e}"))
    })
    .await
}

#[tauri::command]
pub async fn project_pin(state: State<'_, AppState>, id: i64, pinned: bool) -> Result<(), String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("更新项目置顶", move || {
        session
            .projects()
            .pin(id, pinned)
            .map_err(|e| format!("更新项目置顶失败: {e}"))
    })
    .await
}

#[tauri::command]
pub async fn project_delete(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("删除项目", move || {
        session
            .projects()
            .delete(id)
            .map_err(|e| format!("删除项目失败: {e}"))
    })
    .await
}

#[tauri::command]
pub async fn project_restore(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("恢复项目", move || {
        session
            .projects()
            .restore(id)
            .map_err(|e| format!("恢复项目失败: {e}"))
    })
    .await
}

#[tauri::command]
pub async fn project_unmember_from(
    state: State<'_, AppState>,
    project_id: i64,
    chat_id: String,
    expected_record_id: i64,
) -> Result<bool, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("条件移除项目归属", move || {
        session
            .projects()
            .remove_member_from(project_id, CHANNEL_DESKTOP, &chat_id, expected_record_id)
            .map_err(|e| format!("移出项目失败: {e}"))
    })
    .await
}

#[tauri::command]
pub async fn project_reorder(state: State<'_, AppState>, ids: Vec<i64>) -> Result<(), String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("项目排序", move || {
        session
            .projects()
            .reorder(&ids)
            .map_err(|e| format!("项目排序失败: {e}"))
    })
    .await
}

#[tauri::command]
pub async fn project_set_member(
    state: State<'_, AppState>,
    project_id: Option<i64>,
    chat_id: String,
    expected_record_id: i64,
    expected_source: Option<i64>,
) -> Result<(), String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("移动会话项目归属", move || {
        session
            .projects()
            .set_member(
                project_id,
                CHANNEL_DESKTOP,
                &chat_id,
                expected_record_id,
                expected_source,
            )
            .map_err(|e| format!("移动会话项目归属失败: {e}"))
    })
    .await
}

/// 导出文档渲染 + 落盘的共用尾巴（`export_messages` / `chat_export_full` 同一条
/// 管线）：title 空白兜底「会话导出」并截 60 字；产物写 agent/output/exports/，
/// 返回工作区相对路径（前端经 save_media / share_media 决定去向）。fmt 由调用方校验。
fn write_export_file(
    home: &std::path::Path,
    title: &str,
    fmt: &str,
    messages: Vec<crate::export::ExportMessage>,
) -> Result<String, String> {
    let title = if title.trim().is_empty() {
        "会话导出".to_string()
    } else {
        title.trim().chars().take(60).collect()
    };
    let stamp = chrono::Local::now();
    let agent_root = home.join("agent");
    let rel =
        crate::export::export_rel_path(&title, &stamp.format("%Y%m%d-%H%M%S").to_string(), fmt);
    let bytes = match fmt {
        "docx" => crate::export::render_docx(
            &title,
            &stamp.format("%Y-%m-%d %H:%M").to_string(),
            &messages,
            &agent_root,
        )?,
        "html" => crate::export::render_html(
            &title,
            &stamp.format("%Y-%m-%d %H:%M").to_string(),
            &messages,
            &agent_root,
        )?
        .into_bytes(),
        // md：命令层白名单（is_supported_format）已挡未知格式；这里再显式
        // 兜底，防止未来漏校验时把 markdown 内容写成别的扩展名。
        "md" => crate::export::render_markdown(
            &title,
            &stamp.format("%Y-%m-%d %H:%M").to_string(),
            &messages,
        )
        .into_bytes(),
        other => return Err(format!("不支持的导出格式: {other}")),
    };
    let abs = crate::export::export_abs_path(&agent_root, &rel);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建导出目录失败: {e}"))?;
    }
    // 先写临时文件再原子替换：中断不留半截文档；同秒导出同名时也是完整替换。
    let tmp = abs.with_file_name(format!(
        "{}.tmp",
        abs.file_name().and_then(|n| n.to_str()).unwrap_or("export")
    ));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入导出文件失败: {e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, &abs) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入导出文件失败: {e}"));
    }
    Ok(rel)
}

/// 导出落盘成功后登记进内置文档索引（完整导出与多选导出共用）。
fn register_export_document(
    home: &std::path::Path,
    session: &rclaw_store::session::SessionStore,
    chat_id: &str,
    rel: &str,
    origin_type: &str,
    record_id: Option<i64>,
) {
    let agent_root = home.join("agent");
    let Ok(root) = agent_root.canonicalize() else {
        return;
    };
    let root_key = root.to_string_lossy().into_owned();
    let rel_norm = rel.replace('\\', "/");
    let full = agent_root.join(&rel_norm);
    let full = full.canonicalize().unwrap_or(full);
    let Ok((version, size, modified_at)) = rclaw_store::document::file_version_and_facts(&full)
    else {
        return;
    };
    let name = full
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| rel_norm.clone());
    let ext = rel_norm
        .rsplit('.')
        .next()
        .filter(|_| rel_norm.contains('.'))
        .unwrap_or("")
        .to_ascii_lowercase();
    // 导出快照的会话行身份必须仍有效且非空：来源只绑定已核对的行主键；
    // 缺失或已被删除重建时仍登记文件，但不写可被 nullable join 误配的来源。
    let origin = record_id.and_then(|expected| {
        let current = session
            .session_row_id(CHANNEL_DESKTOP, chat_id)
            .ok()
            .flatten();
        (current == Some(expected)).then(|| rclaw_store::document::NewDocumentOrigin {
            origin_type: origin_type.to_string(),
            channel: CHANNEL_DESKTOP.to_string(),
            chat_id: chat_id.to_string(),
            record_id: Some(expected),
            message_id: None,
            task_id: None,
        })
    });
    if let Err(error) = session.documents().upsert_file(
        &root_key,
        &rel_norm,
        &name,
        &ext,
        size,
        &version,
        modified_at,
        origin.as_ref(),
        true,
    ) {
        tracing::warn!("导出文档登记失败（{rel_norm}）: {error}");
    }
}

/// 导出完整聊天记录为文档（fmt: "md" | "docx" | "html"，docx/html 内嵌会话图片，
/// html 另有折叠块与轮次导航）。
///
/// 读完整 transcript（含被压缩进摘要的消息），与会话页多选导出走同一条
/// 渲染/落盘管线（`history_entries` 同一映射：thinking/status 条目、媒体
/// marker 原样保留，docx 据此内嵌图片）；产物落 output/exports/，前端经
/// save_media / share_media 决定去向。取代旧的 chat_export（返回 Markdown
/// 字符串由前端 Blob 触发下载——安卓 WebView 对该下载原语静默 no-op，用户
/// 表现为点了「没反应」）。
#[tauri::command]
pub async fn chat_export_full(
    state: State<'_, AppState>,
    chat_id: String,
    title: String,
    fmt: String,
    expected_record_id: Option<i64>,
) -> Result<String, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    if !crate::export::is_supported_format(&fmt) {
        return Err(format!("不支持的导出格式: {fmt}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let home = state.home.clone();
    run_blocking("导出聊天记录", move || {
        // 在读取转写快照的同一时点捕获会话行身份；若调用方带来了发起导出时的
        // 原始记录身份，必须在读取前与登记前都仍然匹配（删除/重建后不导出旧选择）。
        let current_record_id = session
            .session_row_id(CHANNEL_DESKTOP, &chat_id)
            .map_err(|e| format!("核对会话记录失败: {e}"))?;
        if let Some(expected) = expected_record_id {
            if current_record_id != Some(expected) {
                return Err("会话记录已变化，已选消息不再导出；请重新导出".to_string());
            }
        }
        let export_record_id = current_record_id;
        let msgs = session
            .load_transcript_export(CHANNEL_DESKTOP, &chat_id)
            .map_err(|e| format!("读取会话失败: {e}"))?;
        let after_record_id = session
            .session_row_id(CHANNEL_DESKTOP, &chat_id)
            .map_err(|e| format!("核对会话记录失败: {e}"))?;
        if after_record_id != export_record_id {
            return Err("会话记录已变化，导出已取消".to_string());
        }
        if msgs.is_empty() {
            return Err(format!("会话 {chat_id} 不存在或没有记录"));
        }
        // 与多选导出同一映射（两处导出口径一致）；导出不消费工具调用侧表
        // （metas 只充实 tool_calls 字段，status 行文案不依赖它），传空表。
        let entries = history_entries(&msgs, &ToolCallMetas::new(), &ModelMetas::new());
        if entries.is_empty() {
            return Err("会话没有可导出的内容".to_string());
        }
        let title = if title.trim().is_empty() {
            extract_title(&session, &chat_id)
        } else {
            title
        };
        let mut messages = entries
            .into_iter()
            .map(|e| crate::export::ExportMessage {
                role: e.role,
                content: e.content,
                ts: e.ts,
                seg_complete: true,
                msg_id: e.id,
                tools: Vec::new(),
                tool_detail_error: None,
            })
            .collect::<Vec<_>>();
        // 工具全量详情仅 HTML 需要（md/docx 维持一行摘要）；查询失败只降级。
        if fmt == "html" {
            let agent_root = home.join("agent");
            attach_html_tool_details(
                &session,
                &chat_id,
                &agent_root,
                &mut messages,
                crate::export::TOOL_TOTAL_MAX_BYTES,
            );
        }
        let rel = write_export_file(&home, &title, &fmt, messages)?;
        register_export_document(&home, &session, &chat_id, &rel, "export", export_record_id);
        Ok(rel)
    })
    .await
}

/// 从会话最早的几条用户消息提取标题：首条非压缩摘要的用户文本，截 60 字符。
fn extract_title(session: &rclaw_store::session::SessionStore, chat_id: &str) -> String {
    // 语义在 store 里（与会话列表快照的派生标题同一实现）。
    session.session_first_user_title(CHANNEL_DESKTOP, chat_id)
}

/// 会话分叉结果。
#[derive(Debug, Serialize)]
pub struct ChatForkDto {
    pub chat_id: String,
    /// 复制进新会话的消息条数（活动视图前缀，含作为普通行保留的摘要正文）。
    pub copied: usize,
    /// 撤销的文件写入条数（0 = 锚点之后没有 checkpointed 写入）。
    pub restored_files: usize,
    /// 执行了文件回滚时 = 明细报告（每文件一行）；回滚失败时 = ⚠️ 警告文案；
    /// `None` = 未执行回滚。
    pub restore_report: Option<String>,
    /// 文件回滚是否失败（分叉本身已成功，历史不回退）。
    pub restore_failed: bool,
}

/// 从任意消息锚点分叉出新会话（ZCode `forkWorkspaceAtMessage` 同源语义）：消息下方的
/// 「分叉」按钮直达这里。一次做完：复制可见历史前缀到新会话 + 自动回滚锚点之后的
/// checkpointed 文件写入 + 子会话「分叉告知」行，全部委托 runtime 的
/// [`rclaw_runtime::ForkHandle::fork_chat`]（与 `/fork` 斜杠命令同一实现，静默门 /
/// bot 拒绝 / 目标 id 生成都收敛在那边）。原会话不动；新会话出现在会话列表。
#[tauri::command]
pub async fn chat_fork(
    state: State<'_, AppState>,
    chat_id: String,
    anchor_message_id: i64,
) -> Result<ChatForkDto, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let fork = state.fork().ok_or("agent 尚未启动")?;
    let outcome = fork
        .fork_chat(CHANNEL_DESKTOP, &chat_id, anchor_message_id)
        .await?;
    Ok(ChatForkDto {
        chat_id: outcome.new_chat_id,
        copied: outcome.copied,
        restored_files: outcome.restored_files,
        restore_report: outcome.restore_report,
        restore_failed: outcome.restore_failed,
    })
}

/// 计划（PlanRun）的一个步骤状态。
#[derive(Debug, Clone, Serialize)]
pub struct PlanStepDto {
    pub id: String,
    /// pending | running | verifying | succeeded | failed | skipped。
    pub status: String,
    /// 步骤任务文本（plan_started 里截断到 80 字符）。
    pub task: String,
    /// 最近一次收尾摘要（截断展示）。
    pub summary: String,
}

/// 一个计划的状态投影（供会话面板 / 消息流的流程步骤卡片轮询）。
#[derive(Debug, Clone, Serialize)]
pub struct PlanDto {
    pub plan_id: String,
    pub name: String,
    /// 计划是否已整体收尾（plan_completed / plan_aborted，或执行者已不在）。
    pub completed: bool,
    /// 执行器未正常收尾：journal 里有 plan_aborted（取消 / 早退 / panic 由守卫补写），
    /// 或流停在进行中但本进程已没有它的执行者（崩溃后重启）。`completed` 同时为 true。
    pub aborted: bool,
    /// 用户暂停中（最后的 plan_paused / plan_resumed|plan_unpaused 事件决定）。
    pub paused: bool,
    /// plan_completed 携带的成功步骤数。
    pub succeeded: Option<u64>,
    /// 最后一条事件的 ts（unix 毫秒），列表按它倒序。
    pub updated_at: i64,
    pub steps: Vec<PlanStepDto>,
}

/// 把一条 plan journal 流的事件投影进 PlanDto（纯函数，可单测）。
///
/// 事件语义：`plan_started` 定步骤全集与名字（兼容旧版 id 数组 / 新版 {id, task}），
/// 同一流上的第二次 started = resume 新一代执行——整体收尾态复位，上一代 succeeded /
/// verifying 的步骤按 resume 语义继承（执行器不重跑也不重报它们）；带
/// `awaiting_verdict` 的 step_finished 投影成 verifying（终局由 `verdict_passed` /
/// `verdict_failed` 判定——直接 ✓ 会把验证否决的目标亮成成功，`verdict_failed` 未耗尽
/// 轮次时目标回 pending 重跑）；`step_skipped` 定 skipped，`step_unverified` 定 failed
/// （验证者不可用时目标终局就是 Failed，执行器侧传染口径一致）；
/// `plan_paused` / `plan_resumed|plan_unpaused` 按事件序翻转暂停态（**必须是独立
/// 分支**——合并进 plan_started 的写法会吞掉 resumed，暂停投影翻不回 false，clippy
/// unreachable_patterns 曾揪出此 bug）；`plan_completed` 定整体收尾（收尾后暂停无意义，
/// 强制清除）。
fn project_plan_events(plan: &mut PlanDto, events: &[(u64, serde_json::Value)]) {
    for (_seq, event) in events {
        // journal 的 ts 是 RFC3339 字符串（plan_event_record 形态）；毫秒 int 只在
        // 手拼事件里出现，一并兼容。解析失败保持上一条的 updated_at。
        let ts = event
            .get("ts")
            .and_then(|value| {
                value
                    .as_str()
                    .and_then(|text| {
                        chrono::DateTime::parse_from_rfc3339(text)
                            .ok()
                            .map(|time| time.timestamp_millis())
                    })
                    .or_else(|| value.as_i64())
            })
            .unwrap_or(0);
        if ts > 0 {
            plan.updated_at = ts;
        }
        match event.get("event").and_then(serde_json::Value::as_str) {
            Some("plan_started") => {
                if let Some(name) = event.get("name").and_then(serde_json::Value::as_str) {
                    plan.name = name.to_string();
                }
                // resume 复用同一 journal 流：新一代执行开始必须复位上一代的整体收尾态。
                plan.completed = false;
                plan.aborted = false;
                plan.succeeded = None;
                plan.paused = false;
                // 兼容两种形态：旧版 steps 为 id 数组，新版为 {id, task} 数组。
                if let Some(steps) = event.get("steps").and_then(serde_json::Value::as_array) {
                    // resume 语义的投影对位：上一代 succeeded 的步骤执行器直接继承
                    // （不重跑、不重发 step_finished），全量归零会让它永远停在 pending；
                    // 等验证者的目标（verifying）同样保留——resume 只补跑验证者。
                    let inherited: std::collections::HashMap<&str, &PlanStepDto> = plan
                        .steps
                        .iter()
                        .filter(|s| s.status == "succeeded" || s.status == "verifying")
                        .map(|s| (s.id.as_str(), s))
                        .collect();
                    plan.steps = steps
                        .iter()
                        .filter_map(|entry| {
                            let mut step = match entry {
                                serde_json::Value::String(id) => PlanStepDto {
                                    id: id.clone(),
                                    status: "pending".into(),
                                    task: String::new(),
                                    summary: String::new(),
                                },
                                serde_json::Value::Object(_) => PlanStepDto {
                                    id: entry
                                        .get("id")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    status: "pending".into(),
                                    task: entry
                                        .get("task")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    summary: String::new(),
                                },
                                _ => return None,
                            };
                            if let Some(prev) = inherited.get(step.id.as_str()) {
                                step.status = prev.status.clone();
                                step.summary = prev.summary.clone();
                            }
                            Some(step)
                        })
                        .collect();
                }
            }
            // resume / 波次边界恢复都不带 steps（清单在 plan_started 里，已装载）；
            // 事件流顺序处理：paused → resumed 按最后一条事件决定投影态。波次边界的
            // 挂起/恢复事件是 plan_unpaused（plan_resumed 是 resume 的代际锚点，
            // open_escalations 据它判定提问归属，二者不可混用）。
            Some("plan_resumed") | Some("plan_unpaused") => {
                if let Some(name) = event.get("name").and_then(serde_json::Value::as_str) {
                    plan.name = name.to_string();
                }
                plan.paused = false;
            }
            // resume 装载（plan_seeded）：执行器给出的【权威】每步状态——succeeded
            // 继承、验证对耗尽保持 failed（与普通失败重跑回 pending 不同，事件流
            // 启发式区分不了）、Verifying 待补跑验证者。照单全收覆盖启发式结果。
            Some("plan_seeded") => {
                if let Some(states) = event.get("states").and_then(serde_json::Value::as_object) {
                    for (id, state) in states {
                        if let Some(label) = state.as_str() {
                            if let Some(step) = plan.steps.iter_mut().find(|s| &s.id == id) {
                                step.status = label.to_string();
                            }
                        }
                    }
                }
            }
            Some("plan_completed") => {
                plan.completed = true;
                plan.succeeded = event.get("succeeded").and_then(serde_json::Value::as_u64);
                // 收尾后不该再有「运行中」：执行器个别路径（波次收尾读 journal 失败）只在
                // 内存里把整波判 skipped、不补步骤事件，投影若保留 running 会永远转圈。
                mark_running_steps_pending(plan);
            }
            // 执行器未正常收尾（取消 / 早退 / panic，由执行器的收尾守卫补写）：整体按
            // 已结束投影，运行中的步骤没有终态——回 pending（resume 会重跑它们）。
            Some("plan_aborted") => {
                plan.completed = true;
                plan.aborted = true;
                mark_running_steps_pending(plan);
            }
            Some("plan_paused") => plan.paused = true,
            // step_started：步骤级「运行中」（终态事件在其后覆盖；重跑重记按序生效）。
            Some("step_started") => {
                if let Some(id) = event.get("step").and_then(serde_json::Value::as_str) {
                    if let Some(step) = plan.steps.iter_mut().find(|s| s.id == id) {
                        step.status = "running".into();
                    }
                }
            }
            Some("step_finished") => {
                let id = event
                    .get("step")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let outcome = event
                    .get("outcome")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let summary = event
                    .get("summary")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if let Some(step) = plan.steps.iter_mut().find(|s| s.id == id) {
                    // 被验证步骤「执行成功、等待 verdict」→ verifying（非终态）。
                    let awaiting = event
                        .get("awaiting_verdict")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true);
                    step.status = if awaiting {
                        "verifying".into()
                    } else {
                        outcome.to_string()
                    };
                    step.summary = summary.chars().take(160).collect();
                }
            }
            // 对抗环 verdict 落到目标头上：pass → succeeded；fail 且轮次耗尽 → failed
            //（验证者自己的 step_finished 只覆盖验证者）；fail 未耗尽 → 目标带着失败
            // 原因回到待跑（执行器会重跑它）。
            Some("verdict_passed") => {
                let id = event
                    .get("target")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if let Some(step) = plan.steps.iter_mut().find(|s| s.id == id) {
                    step.status = "succeeded".into();
                }
            }
            Some("verdict_failed") => {
                let id = event
                    .get("target")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let exhausted =
                    event.get("exhausted").and_then(serde_json::Value::as_bool) == Some(true);
                if let Some(step) = plan.steps.iter_mut().find(|s| s.id == id) {
                    step.status = if exhausted {
                        "failed".into()
                    } else {
                        "pending".into()
                    };
                    let reasons = event
                        .get("reasons")
                        .and_then(serde_json::Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(serde_json::Value::as_str)
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .unwrap_or_default();
                    if !reasons.is_empty() {
                        step.summary = reasons.chars().take(160).collect();
                    }
                }
            }
            Some("step_skipped") => {
                let id = event
                    .get("step")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if let Some(step) = plan.steps.iter_mut().find(|s| s.id == id) {
                    step.status = "skipped".into();
                    step.summary = event
                        .get("reason")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                }
            }
            // 验证者不可用 / 未给出 verdict 的终局：目标按 Failed 收口（与执行器传染
            // 口径一致），投影成 failed 而不是 skipped。
            Some("step_unverified") => {
                let id = event
                    .get("step")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if let Some(step) = plan.steps.iter_mut().find(|s| s.id == id) {
                    step.status = "failed".into();
                    step.summary = event
                        .get("reason")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                }
            }
            _ => {}
        }
    }
    if plan.completed {
        plan.paused = false;
    }
}

/// 执行者已不在：`running` 的步骤没有终态，回 pending（不再转圈；resume 会重跑）。
fn mark_running_steps_pending(plan: &mut PlanDto) {
    for step in &mut plan.steps {
        if step.status == "running" {
            step.status = "pending".into();
        }
    }
}

/// 把「journal 停在进行中、但本进程已没有执行者」的计划投影成已中止：执行器守卫在
/// 取消 / 早退 / panic 时会补 plan_aborted，但进程被杀 / 断电什么都写不了——重启后这些
/// 流若不收口，会永远显示运行中、暂停按钮也还可点。只看本进程（桌面端的 agent 就在
/// 本进程里；CLI 与桌面端共用一个 state.sqlite 本就不支持并发执行）。
fn reconcile_with_executor(plan: &mut PlanDto, active: bool) {
    if plan.completed || active {
        return;
    }
    plan.completed = true;
    plan.aborted = true;
    plan.paused = false;
    mark_running_steps_pending(plan);
}

/// 计划列表的可见性收口：截断只用于【已收尾】的历史（6 条），未收尾（运行中 /
/// 暂停中）的计划全量保留——暂停中的执行器在等恢复标志，一旦被更新的计划挤出
/// 返回窗口，GUI 就再也没有它的「继续」按钮，任务永远挂起。
fn retain_visible_plans(mut plans: Vec<PlanDto>) -> Vec<PlanDto> {
    plans.sort_by_key(|plan| std::cmp::Reverse(plan.updated_at));
    let unfinished: Vec<PlanDto> = plans
        .iter()
        .filter(|plan| !plan.completed)
        .cloned()
        .collect();
    let mut completed: Vec<PlanDto> = plans.into_iter().filter(|p| p.completed).collect();
    completed.truncate(6);
    let mut result = unfinished;
    result.extend(completed);
    result.sort_by_key(|plan| std::cmp::Reverse(plan.updated_at));
    result
}

/// 最近若干个 PlanRun 计划的状态（journal `plan/<plan_id>` 流的只读投影）。
///
/// 步骤状态由事件流推导：`step_finished{outcome}` / `step_skipped{reason}` 定终态，
/// plan_started 的步骤清单定全集，`plan_completed` 定整体收尾。没有 step_started
/// 事件，未定终态的步骤一律显示 pending（执行中的细节由任务面板的子代理列表承担）。
#[tauri::command]
pub async fn plan_status(state: State<'_, AppState>) -> Result<Vec<PlanDto>, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("读取计划状态", move || {
        let journal = session.journal();
        let streams = journal
            .streams(rclaw_store::JOURNAL_PLAN)
            .map_err(|e| e.to_string())?;
        let mut plans: Vec<PlanDto> = Vec::new();
        for stream in streams {
            // 执行者存活性在读事件【前后】各看一次、取或：只在读后看，计划恰好在两次调用之间
            // 正常收尾（plan_completed 落盘 → 守卫释放）时，已读到的事件还没有终态而执行者
            // 已不在，这一轮会被误投影成已中止（步骤回 pending），下一轮才自愈。
            let active_before = rclaw_runtime::plan_is_active(&stream);
            let events = journal
                .load(rclaw_store::JOURNAL_PLAN, &stream)
                .map_err(|e| e.to_string())?;
            if events.is_empty() {
                continue;
            }
            let mut plan = PlanDto {
                plan_id: stream.clone(),
                name: stream.clone(),
                completed: false,
                aborted: false,
                paused: false,
                succeeded: None,
                updated_at: 0,
                steps: Vec::new(),
            };
            project_plan_events(&mut plan, &events);
            let active = active_before || rclaw_runtime::plan_is_active(&stream);
            reconcile_with_executor(&mut plan, active);
            // kv 暂停标志是执行器的唯一权威（波次边界轮询它），【双向】覆盖事件推导：
            // 快速 恢复→暂停 / 暂停→恢复 交错时事件序可能与最终 kv 状态不一致，且
            // executor 可能在 300ms 轮询间隔里错过短暂的标志变化而不补发事件——标志
            // 在=暂停、不在=运行，事件只负责收尾态与步骤状态。
            if !plan.completed {
                let pause_key = rclaw_runtime::plan_pause_key(&stream);
                plan.paused = journal
                    .kv_get(&pause_key)
                    .map(|value| value.is_some())
                    .unwrap_or(false);
            }
            plans.push(plan);
        }
        plans.sort_by_key(|plan| std::cmp::Reverse(plan.updated_at));
        Ok(retain_visible_plans(plans))
    })
    .await
}

/// 回答 `world.run` 的逐命令确认弹窗。
#[tauri::command]
pub async fn workflow_answer_command_confirm(id: String, allowed: bool) -> Result<(), String> {
    if crate::agent::answer_command_confirm(&id, allowed) {
        Ok(())
    } else {
        Err("确认请求已过期".to_string())
    }
}

/// 工作流运行列表（卡片 / hub）。
#[tauri::command]
pub async fn workflow_status() -> Result<serde_json::Value, String> {
    run_blocking(
        "读取工作流状态",
        rclaw_runtime::agent_tools::workflow_api::status,
    )
    .await
}

/// 工作流运行详情（卡片展开 / 产物区）。
#[tauri::command]
pub async fn workflow_detail(
    run_id: String,
    include_effects: Option<bool>,
) -> Result<serde_json::Value, String> {
    let include_effects = include_effects.unwrap_or(false);
    run_blocking("读取工作流详情", move || {
        rclaw_runtime::agent_tools::workflow_api::detail(&run_id, include_effects)
    })
    .await
}

/// 桌面取消（用户来源）。
#[tauri::command]
pub async fn workflow_cancel(run_id: String) -> Result<serde_json::Value, String> {
    rclaw_runtime::agent_tools::workflow_api::cancel(&run_id).await
}

/// 桌面删除一条已结束的运行（从属记录与脚本快照一并删除，结果产物保留）。
#[tauri::command]
pub async fn workflow_delete(run_id: String) -> Result<serde_json::Value, String> {
    run_blocking("删除工作流运行", move || {
        rclaw_runtime::agent_tools::workflow_api::delete(&run_id)
    })
    .await
}

/// 桌面续跑（用户来源；用户取消过的 run 由 UI 代签一次性授权）。
#[tauri::command]
pub async fn workflow_resume(run_id: String) -> Result<serde_json::Value, String> {
    rclaw_runtime::agent_tools::workflow_api::resume(&run_id).await
}

/// 未知 effect 逐项裁决。
#[tauri::command]
pub async fn workflow_confirm_effects(
    run_id: String,
    exec_generation: u32,
    decisions: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let decisions = decisions
        .as_array()
        .cloned()
        .ok_or_else(|| "decisions 必须是数组".to_string())?;
    run_blocking("确认工作流副作用", move || {
        rclaw_runtime::agent_tools::workflow_api::confirm_effects(
            &run_id,
            exec_generation,
            &decisions,
        )
    })
    .await
}

/// 进程树人工确认。
#[tauri::command]
pub async fn workflow_confirm_process_gone(
    run_id: String,
    exec_generation: u32,
    process_ids: Vec<String>,
) -> Result<serde_json::Value, String> {
    run_blocking("确认工作流进程退出", move || {
        rclaw_runtime::agent_tools::workflow_api::confirm_process_gone(
            &run_id,
            exec_generation,
            &process_ids,
        )
    })
    .await
}

/// dead 通知重投。
#[tauri::command]
pub async fn workflow_resend_notification(
    notification_id: String,
) -> Result<serde_json::Value, String> {
    run_blocking("重投工作流通知", move || {
        rclaw_runtime::agent_tools::workflow_api::resend_notification(&notification_id)
    })
    .await
}

/// 确认 amend 可重建（前驱有写 effect 时）。
#[tauri::command]
pub async fn workflow_confirm_amend(run_id: String) -> Result<serde_json::Value, String> {
    run_blocking("确认工作流修订", move || {
        rclaw_runtime::agent_tools::workflow_api::confirm_amend(&run_id)
    })
    .await
}

/// 填充等待中的 hole。
#[tauri::command]
pub async fn workflow_fill_hole(
    run_id: String,
    hole_id: String,
    script_generation: u32,
    script: String,
) -> Result<serde_json::Value, String> {
    rclaw_runtime::agent_tools::workflow_api::fill_hole(
        &run_id,
        &hole_id,
        script_generation,
        &script,
    )
    .await
}

/// 回答运行中 actor 的问题。
#[tauri::command]
pub async fn workflow_resolve_question(
    question_id: String,
    answer: String,
) -> Result<serde_json::Value, String> {
    run_blocking("回答工作流问题", move || {
        rclaw_runtime::agent_tools::workflow_api::resolve_question(&question_id, &answer)
    })
    .await
}

/// ask_user 应答（用户在卡片点选/填写后回传，docs/ask-user-design.md §5）：
/// chat 归属核对 + 答案强校验（失败返回 Err，waiter 保留可改正重试）→ settle。
/// 同步内存投递，不经 run_blocking。
#[tauri::command]
pub async fn ask_user_resolve(
    state: State<'_, AppState>,
    question_id: String,
    chat_id: String,
    record_id: Option<i64>,
    answers: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let runtime = state
        .agent_runtime()
        .ok_or_else(|| "agent 尚未启动".to_string())?;
    let parsed: Vec<rclaw_runtime::agent_tools::AskAnswer> =
        serde_json::from_value(answers).map_err(|error| format!("应答格式不合法: {error}"))?;
    // R11-P2-01：行身份随应答回传——同键换代后的新会话不能应答旧代 waiter。
    runtime.ask_resolve(&question_id, &chat_id, record_id, &parsed)
}

/// ask_user pending 快照（UI 挂载/回前台/重载后重建卡片与徽标）。
#[tauri::command]
pub fn ask_user_pending_list(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let runtime = state
        .agent_runtime()
        .ok_or_else(|| "agent 尚未启动".to_string())?;
    Ok(runtime.ask_pending_list())
}

/// 暂停 / 继续一个 PlanRun 计划（ZCode 任务暂停/继续，第十二轮）：写 kv 暂停标志
/// + 追加 `plan_paused` / `plan_unpaused` 事件。执行器在【波次边界】协作式读取——
/// 当前在飞的步骤跑完、后续波次等待恢复；不影响取消语义（/cancel 照常终止）。
#[tauri::command]
pub async fn plan_pause(
    state: State<'_, AppState>,
    plan_id: String,
    paused: bool,
) -> Result<(), String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let key = rclaw_runtime::plan_pause_key(&plan_id);
    run_blocking("计划暂停/继续", move || {
        let journal = session.journal();
        // kv 里流必须已存在（暂停一个不存在的计划没有意义，明确报错）。
        if !journal
            .exists(rclaw_store::JOURNAL_PLAN, &plan_id)
            .map_err(|e| e.to_string())?
        {
            return Err(format!("计划 '{plan_id}' 不存在（见任务面板 / 步骤卡片里的 plan_id）"));
        }
        // 暂停只对正在执行的计划有意义：已结束 / 已中止的流落了标志没人消费，反而让同
        // id 的下一次 resume 一开跑就停在第一个波次边界。恢复（清标志）不设此门——
        // 清掉残留标志总是安全的。
        if paused && !rclaw_runtime::plan_is_active(&plan_id) {
            return Err(format!(
                "计划 '{plan_id}' 当前没有在执行（已结束或已中止），不能暂停；需要续跑请让 agent 以该 id resume"
            ));
        }
        let (event, write) = if paused {
            (
                "plan_paused",
                journal.kv_set(&key, &serde_json::json!({"at": chrono::Utc::now().timestamp_millis()})),
            )
        } else {
            // 恢复事件是 plan_unpaused——不是 plan_resumed：后者是 resume 的代际锚点
            // （open_escalations 据它判定提问归属），波次边界的恢复不换代，混用会把
            // 挂起前未消费的升级答案误判成「上一代已送达」。
            ("plan_unpaused", journal.kv_delete(&key))
        };
        write.map_err(|e| e.to_string())?;
        journal
            .append(
                rclaw_store::JOURNAL_PLAN,
                &plan_id,
                &serde_json::json!({
                    "ts": chrono::Utc::now().to_rfc3339(),
                    "event": event,
                    "plan_id": plan_id,
                    "source": "ui",
                }),
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
}

/// 历史消息条目（恢复转录用）。
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct HistoryMsgDto {
    /// 消息行 id（state.sqlite 的 message.id；消息下方「分叉到新会话」的锚点）。
    /// 同一行可派生多条（thinking / status / assistant 共享行 id），前端按 (id, role) 去重。
    pub id: i64,
    /// user | assistant | thinking（推理块）| status（工具调用轮）。
    pub role: String,
    pub content: String,
    /// 消息落库时间（unix 秒，与 state.sqlite 的 message.ts / `rclaw_core::Message::ts` 同单位）。
    pub ts: i64,
    /// status 条目（工具调用轮）的结构化调用列表：名称 + 列表级入参 + 侧表事实
    /// （skill / 耗时 / 成败）。前端据此渲染可展开的工具行；展开全文走 `chat_tool_detail`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallDto>>,
    /// assistant 条目的模型信息（`message_model_meta` 侧表）：这条回复由哪个模型
    /// （provider/模型/思考档位/是否联网）产出。旧行 / 侧表缺失 = None，前端不渲染。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_info: Option<ModelInfoDto>,
    /// 本轮 owner user 行 id（thinking / assistant / status 条目）：派生自哪条
    /// user 消息落库的行。前端按它把本轮直播条目定位到对应 user 锚点（快照尾窗 /
    /// 增量批次可能未先产出该 user 行时仍可定位；2026-12-16 dsh r7 P1）。
    /// user 条目自身不携带（行 id 即 owner）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_user_id: Option<i64>,
}

/// assistant 条目的模型信息（与 `message_model_meta` 侧表同构）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelInfoDto {
    /// provider 配置名（付费，如 `deepseek`）或厂商 id（免费网页模型）。
    pub provider: String,
    /// 模型名（付费 = provider 默认模型；免费网页 = 目录展示名）。
    pub model: String,
    /// 思考档位；None = 服务端默认（未显式配置）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// 本轮是否执行过联网搜索。
    pub web_search: bool,
}

/// 列表级工具调用条目（快照 / 增量 / 直播同形：入参按运行时 `brief_input` 裁剪）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ToolCallDto {
    /// `ToolUse.id`（同一行内唯一）。
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
    /// 入参被裁剪过（展开需懒加载全文）。
    pub input_truncated: bool,
    /// Skill 归属（Manifest 专用工具所属 skill / `read` 激活的 skill）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 结果成败；`None` = 侧表无记录（旧行 / 侧表写入失败）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// turn 被取消、该调用没有执行完（链以 aborted 占位结果闭合）。
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub aborted: bool,
}

/// 展开面板的工具链详情（一条 assistant(tool_calls) 行）。
#[derive(Debug, Serialize)]
pub struct ToolChainDetailDto {
    pub msg_id: i64,
    /// 行落库时间（unix 秒）。
    pub ts: i64,
    pub calls: Vec<ToolCallDetailDto>,
}

/// 单条工具调用的全量详情：完整入参 + 结果正文 + 侧表事实 + 文件写入前快照。
#[derive(Debug, Serialize)]
pub struct ToolCallDetailDto {
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 结果（载体缺失时 None）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResultDto>,
    /// write / edit / delete 的写入前文件快照（同链 checkpoint 按路径配对；
    /// None = 本次调用没有记录 checkpoint：未改动、失败、超限或工作区外）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<FileCheckpointDto>,
}

#[derive(Debug, Serialize)]
pub struct ToolResultDto {
    pub content: String,
    pub is_error: bool,
}

#[derive(Debug, Serialize)]
pub struct FileCheckpointDto {
    /// checkpoint 记录的归一化绝对路径。
    pub path: String,
    /// 写入前内容；`None` = 写入前文件不存在（新建）。
    pub before: Option<String>,
    /// 写入后文件不存在（delete）。
    pub deleted: bool,
}

/// 行级快照：尾部条目 + 消费游标（前端增量续读的 `last_seen_row_id`）。
#[derive(Debug, Serialize)]
pub struct ChatHistorySnapshot {
    pub entries: Vec<HistoryMsgDto>,
    /// 读取时会话的最大消息行 id（含被过滤行——它们被游标消费、不再投递）。
    pub cursor: i64,
    /// 首屏窗口（可能）裁掉了更早的行（与 has_older 同值，保留字段兼容旧前端）。
    pub truncated: bool,
    /// 本页最早一条消息的行 id：更早翻页时作为 `before_id`。
    pub oldest_id: i64,
    /// 是否还有更早的可回放行（准确存在性判断）。
    pub has_older: bool,
    /// 会话行主键（`session.id`）：旧页请求用它校验会话代次。
    pub record_id: Option<i64>,
    /// 首屏快照时刻已有阶段进展行被聚合回复吸收隐藏的完整 id 集（codex R10 #64）：
    /// 与快照原子返回，前端据此初始化抑制集合，聚合行在首个 delta 前消失时也能
    /// 识别「释放」并回查被隐藏的行。
    pub suppressed_ids: Vec<i64>,
}

/// 向前翻页结果：更早的一页条目 + 本页下界 + 是否还有更早 + 会话代次。
#[derive(Debug, Serialize)]
pub struct ChatHistoryPage {
    pub entries: Vec<HistoryMsgDto>,
    pub oldest_id: i64,
    pub has_older: bool,
    pub record_id: Option<i64>,
}

/// 行级增量：游标之后新落库的条目 + 新游标。`more` = 本批按条数截断，调用方应立即续拉。
#[derive(Debug, Serialize)]
pub struct ChatHistoryDelta {
    pub entries: Vec<HistoryMsgDto>,
    pub cursor: i64,
    pub more: bool,
    pub record_id: Option<i64>,
    /// 阶段进展行已被聚合回复吸收隐藏：前端据此撤回已装转录中的这些行。
    pub suppressed_ids: Vec<i64>,
}

/// 工具调用侧表：行 id → 该行各 tool_use 的执行期事实。
type ToolCallMetas = std::collections::HashMap<i64, Vec<rclaw_store::ToolCallMetaRecord>>;

/// 模型元数据侧表：行 id → 该回复的模型信息（`message_model_meta`）。
type ModelMetas = std::collections::HashMap<i64, rclaw_store::ModelMetaRecord>;

/// 读取该批消息的模型元数据（侧表批量读；与工具侧表同口径，读失败只降级）。
fn load_model_metas(
    session: &rclaw_store::SessionStore,
    channel: &str,
    chat_id: &str,
    msgs: &[rclaw_core::Message],
) -> ModelMetas {
    let Some(min_id) = msgs.iter().map(|m| m.id).min() else {
        return ModelMetas::new();
    };
    let max_id = msgs.iter().map(|m| m.id).max().unwrap_or(min_id);
    match session.load_model_metas(channel, chat_id, min_id, max_id) {
        Ok(metas) => metas,
        Err(e) => {
            tracing::warn!("读取模型元数据侧表失败（面板退化为不显示模型信息）: {e}");
            ModelMetas::new()
        }
    }
}

/// 给 `history_entries_from` 的批次起始 owner：本批首条消息之前最后一条回放用户
/// 行 id（增量批次落在某轮中间 / 快照尾窗截掉 user 行时仍能定位本轮锚点）。
/// 查询失败只降级为 None（批内 user 行照常更新 owner）。
fn owner_user_before(
    session: &rclaw_store::SessionStore,
    channel: &str,
    chat_id: &str,
    msgs: &[rclaw_core::Message],
) -> Option<i64> {
    let first_id = msgs.first()?.id;
    match session.last_user_row_before(channel, chat_id, first_id) {
        Ok(owner) => owner,
        Err(error) => {
            tracing::warn!("读取批次前 owner user 行失败（窗口归属退化为批内扫描）: {error}");
            None
        }
    }
}

/// 该批消息里 assistant(tool_calls) 行的 id 区间（侧表批量读取用）；无工具行为 None。
fn tool_call_row_range(msgs: &[rclaw_core::Message]) -> Option<(i64, i64)> {
    msgs.iter()
        .filter(|m| m.has_tool_calls())
        .map(|m| m.id)
        .fold(None, |acc, id| match acc {
            None => Some((id, id)),
            Some((lo, hi)) => Some((lo.min(id), hi.max(id))),
        })
}

/// 读取该批消息对应的工具调用侧表（连接上同步执行；无工具行时不查库）。
fn load_tool_call_metas(
    session: &rclaw_store::SessionStore,
    channel: &str,
    chat_id: &str,
    msgs: &[rclaw_core::Message],
) -> ToolCallMetas {
    let Some((lo, hi)) = tool_call_row_range(msgs) else {
        return ToolCallMetas::new();
    };
    match session.load_tool_call_metas(channel, chat_id, lo, hi) {
        Ok(metas) => metas,
        Err(e) => {
            // 侧表只是充实（skill / 耗时 / 成败徽标），读不到不该让历史整体失败。
            tracing::warn!("读取工具调用侧表失败（面板退化为无徽标）: {e}");
            ToolCallMetas::new()
        }
    }
}

/// assistant(tool_calls) 行 → 列表级工具调用条目（入参按运行时同一规则裁剪，直播与
/// 回放同形）。
fn tool_call_dtos(
    msg: &rclaw_core::Message,
    metas: &[rclaw_store::ToolCallMetaRecord],
) -> Vec<ToolCallDto> {
    msg.content
        .iter()
        .filter_map(|b| match b {
            rclaw_core::ContentBlock::ToolUse { id, name, input } => {
                let meta = metas.iter().find(|m| &m.tool_use_id == id);
                let (input, input_truncated) = rclaw_runtime::brief_input(input);
                Some(ToolCallDto {
                    id: id.clone(),
                    name: name.clone(),
                    input,
                    input_truncated,
                    skill: meta.and_then(|m| m.skill.clone()),
                    duration_ms: meta.and_then(|m| m.duration_ms),
                    is_error: meta.map(|m| m.is_error),
                    aborted: meta.is_some_and(|m| m.aborted),
                })
            }
            _ => None,
        })
        .collect()
}

/// transcript 行 → 面板条目（快照与增量共用同一映射，两边口径才不会走散）。
///
/// thinking 条目（Reasoning 块）在两条路径都生成：增量路径必须产出它，turn 收尾的
/// 增量批才能与屏幕上的直播思考块对上并盖章（前端按归一化文本匹配；匹配不上则追加，
/// 宁可偶有重复也不错盖别的轮）。
///
/// status 条目（工具调用轮）同样两条路径都生成，并携带结构化 `tool_calls`：直播视图
/// 里的工具行由运行时 `tool_calls` 事件产生、文案同为「🔧 调用工具: …」，增量批按
/// (文案, 角色) 对位盖章而不是双份；结束事件已盖章的行按 (行 id, 角色) 去重。重载后
/// 的快照没有直播行，它就是工具轮本身。
fn history_entries(
    msgs: &[rclaw_core::Message],
    metas: &ToolCallMetas,
    models: &ModelMetas,
) -> Vec<HistoryMsgDto> {
    history_entries_from(msgs, metas, models, None)
}

/// 与 store 抑制 SQL（codex R10 #56：两参 `trim(..., char(32,9,10,13,11,12))`）
/// 完全等价的 ASCII 空白裁剪：只裁 space、\t、\n、\r、\x0b、\x0c，不裁 Unicode
/// 空白（NBSP / 全角空格等），保证 SQL 过滤与渲染器可展示判定逐字符一致。
fn trim_display_ascii_ws(text: &str) -> &str {
    text.trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{0b}' | '\u{0c}'))
}

/// 桌面历史渲染器的 assistant 可展示判定（codex R9 #44，与 store 抑制 SQL /
/// portable 校验同一口径）：非空 text 或非空 reasoning 或存在 tool_use 才算
/// 可展示；仅 media_url 不产生任何历史条目（前端不渲染该块的聚合消息）。
fn assistant_history_displayable(msg: &rclaw_core::Message) -> bool {
    msg.content.iter().any(|block| match block {
        rclaw_core::ContentBlock::Text { text } => !trim_display_ascii_ws(text).is_empty(),
        rclaw_core::ContentBlock::Reasoning {
            reasoning_content, ..
        } => !trim_display_ascii_ws(reasoning_content).is_empty(),
        rclaw_core::ContentBlock::ToolUse { .. } => true,
        _ => false,
    })
}

/// [`history_entries`] 带「批次首条之前的 owner user 行」：快照尾窗 / 行级增量可能
/// 从一轮中间开始（user 行不在本批 msgs 里），派生条目仍需带上本轮 owner user
/// 行 id，前端窗口匹配才不依赖批次边界（2026-12-16 dsh r7 P1）。
fn history_entries_from(
    msgs: &[rclaw_core::Message],
    metas: &ToolCallMetas,
    models: &ModelMetas,
    prior_user_id: Option<i64>,
) -> Vec<HistoryMsgDto> {
    let mut out = Vec::new();
    let mut owner_user_id = prior_user_id;
    for msg in msgs {
        if msg.is_tool_result_carrier() {
            continue;
        }
        match msg.role {
            rclaw_core::Role::User => {
                let text: String = msg
                    .content
                    .iter()
                    .filter_map(|b| b.as_text())
                    .collect::<Vec<_>>()
                    .join("");
                let t = text.trim();
                let is_summary = t.starts_with("[CONTEXT COMPACTION");
                let attachment_names: Vec<&str> = msg
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        rclaw_core::ContentBlock::AttachmentRef { name, .. } => Some(name.as_str()),
                        _ => None,
                    })
                    .collect();
                // 只有会产出 user 条目的行才成为后续派生条目的 owner：摘要行（压缩
                // 边界占位）与空白正文无附件的行跳过且不更新 owner（2026-12-16
                // dsh r12 P2）。
                if !is_summary && (!t.is_empty() || !attachment_names.is_empty()) {
                    owner_user_id = Some(msg.id);
                }
                if is_summary {
                    continue;
                }
                let content = if attachment_names.is_empty() {
                    if t.is_empty() {
                        continue;
                    }
                    t.to_string()
                } else {
                    // 与前端 sendTo 的直播展示文案一致：原始正文（非空才保留）+
                    // 每个附件一行 `[附件] name`（AttachmentRef.name 与 sendTo 用的
                    // probe name 同源）。纯附件轮由此产出可定位的 user 行（空白正文
                    // 无附件仍跳过），前端可直接按内容对位盖章（dsh r11 P2）。
                    let mut lines: Vec<String> = Vec::with_capacity(attachment_names.len() + 1);
                    if !text.is_empty() {
                        lines.push(text);
                    }
                    for name in attachment_names {
                        lines.push(format!("[附件] {name}"));
                    }
                    lines.join("\n")
                };
                out.push(HistoryMsgDto {
                    id: msg.id,
                    role: "user".into(),
                    content,
                    ts: msg.ts,
                    tool_calls: None,
                    model_info: None,
                    owner_user_id: None,
                });
            }
            rclaw_core::Role::Assistant => {
                // codex R9 #44：纯 media_url 聚合在桌面历史渲染器里不产出任何条目，
                // 与 store 抑制 SQL / portable 校验保持同一可展示口径。
                if !assistant_history_displayable(msg) {
                    continue;
                }
                // 思考块恢复：assistant 行内的 Reasoning 块（工具迭代行与 had_tool_iter
                // 的最终回复行都落库了）映射为 thinking 条目，不做这一步重启后思考块
                // 全丢。不受 with_status 门控：增量路径（chat_history_since）同样要
                // 产出，否则 turn 收尾的增量批无法盖掉屏幕上的直播思考块（会重复）。
                // 同行多个 Reasoning 块聚合成一条（现行构造每行至多一块，防御性拼接）。
                let reasoning: String = msg
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        rclaw_core::ContentBlock::Reasoning {
                            reasoning_content, ..
                        } => {
                            let t = trim_display_ascii_ws(reasoning_content);
                            (!t.is_empty()).then(|| t.to_string())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if !reasoning.is_empty() {
                    out.push(HistoryMsgDto {
                        id: msg.id,
                        role: "thinking".into(),
                        content: reasoning,
                        ts: msg.ts,
                        tool_calls: None,
                        model_info: None,
                        owner_user_id,
                    });
                }
                // 同行顺序 thinking → 正文 → 工具行，与直播一致：工具轮随附的说明文字
                // （intermediate）在 tool_calls_begun 事件之前出站，回放不能把工具行排到
                // 它前面——否则切回会话时同一轮的两种顺序来回跳。前端 `roleRank` 同序。
                let text: String = msg
                    .content
                    .iter()
                    .filter_map(|b| b.as_text())
                    .collect::<Vec<_>>()
                    .join("");
                if !trim_display_ascii_ws(&text).is_empty() {
                    let model_info = models.get(&msg.id).map(|meta| ModelInfoDto {
                        provider: meta.provider.clone(),
                        model: meta.model.clone(),
                        effort: meta.effort.clone(),
                        web_search: meta.web_search,
                    });
                    out.push(HistoryMsgDto {
                        id: msg.id,
                        role: "assistant".into(),
                        content: text,
                        ts: msg.ts,
                        tool_calls: None,
                        model_info,
                        owner_user_id,
                    });
                }
                let tools: Vec<&str> = msg
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        rclaw_core::ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
                        _ => None,
                    })
                    .collect();
                if !tools.is_empty() {
                    let row_metas = metas.get(&msg.id).map(Vec::as_slice).unwrap_or(&[]);
                    out.push(HistoryMsgDto {
                        id: msg.id,
                        role: "status".into(),
                        content: tool_batch_label(&tools),
                        ts: msg.ts,
                        tool_calls: Some(tool_call_dtos(msg, row_metas)),
                        model_info: None,
                        owner_user_id,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// 工具轮 status 条目的文案：直播条目（前端由 `tool_calls` 事件合成）与回放条目必须
/// 逐字一致，增量批才能按 (文案, 角色) 对位盖章。前端 `toolBatchLabel` 同一规则。
fn tool_batch_label(tools: &[&str]) -> String {
    format!("🔧 调用工具: {}", tools.join(", "))
}

/// 展开面板详情：一条 assistant(tool_calls) 行的完整入参 + 结果 + 侧表 + 写入前快照。
/// 事实源全在库里，重启 / 重装后同样可得。
#[tauri::command]
pub async fn chat_tool_detail(
    state: State<'_, AppState>,
    chat_id: String,
    msg_id: i64,
) -> Result<ToolChainDetailDto, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let detail = run_blocking("读取工具调用详情", move || {
        session
            .load_tool_chain_detail(CHANNEL_DESKTOP, &chat_id, msg_id)
            .map_err(|e| e.to_string())
    })
    .await?
    .ok_or_else(|| format!("消息 {msg_id} 不是本会话的工具调用行"))?;
    Ok(tool_chain_detail_dto(msg_id, &detail))
}

fn tool_chain_detail_dto(msg_id: i64, detail: &rclaw_store::ToolChainDetail) -> ToolChainDetailDto {
    let tool_uses: Vec<(&String, &String, &serde_json::Value)> = detail
        .assistant
        .content
        .iter()
        .filter_map(|b| match b {
            rclaw_core::ContentBlock::ToolUse { id, name, input } => Some((id, name, input)),
            _ => None,
        })
        .collect();
    let checkpoints: Vec<&rclaw_store::FileCheckpointRecord> = detail
        .checkpoints
        .iter()
        .filter(|cp| !cp.is_rewind)
        .collect();
    let paired = pair_checkpoints(
        &tool_uses
            .iter()
            .map(|(_, name, input)| (name.as_str(), *input))
            .collect::<Vec<_>>(),
        &checkpoints,
    );
    let calls = tool_uses
        .iter()
        .zip(paired)
        .map(|((id, name, input), checkpoint)| {
            let meta = detail.metas.iter().find(|m| &m.tool_use_id == *id);
            let result = detail
                .results
                .iter()
                .find(|r| &r.tool_use_id == *id)
                .map(|r| ToolResultDto {
                    content: r.content.clone(),
                    is_error: r.is_error,
                });
            ToolCallDetailDto {
                id: (*id).clone(),
                name: (*name).clone(),
                input: (*input).clone(),
                skill: meta.and_then(|m| m.skill.clone()),
                started_ms: meta.and_then(|m| m.started_ms),
                duration_ms: meta.and_then(|m| m.duration_ms),
                result,
                checkpoint: checkpoint.map(|cp| FileCheckpointDto {
                    path: cp.path.clone(),
                    before: cp.before.clone(),
                    deleted: cp.after_hash.is_none(),
                }),
            }
        })
        .collect();
    ToolChainDetailDto {
        msg_id,
        ts: detail.assistant.ts,
        calls,
    }
}

/// HTML 导出装载工具全量详情（仅 fmt=html 调用；md/docx 不查库）：
/// 逐个 status 条目按行 id 查 `load_tool_chain_detail`，cap 在本阶段完成
/// （先截断再挂载，内存峰值不进渲染层）；单条字段总量先算后挂，超出剩余
/// 预算整条只留元信息；任何单条失败只写 tool_detail_error，绝不让整份导出
/// 失败。checkpoint 路径相对化到工作区显示（防转发泄露本机目录）。
///
/// 已知边界：字段级 cap 只限制挂载进导出的文本，`load_tool_chain_detail`
/// 仍会把 DB 里的完整行读进内存——单条几百 MB 的历史 checkpoint 在读取
/// 瞬间仍可能占内存（store 层按需截断属另一项改造，本期不涉及）。
fn attach_html_tool_details(
    session: &rclaw_store::session::SessionStore,
    chat_id: &str,
    agent_root: &std::path::Path,
    messages: &mut [crate::export::ExportMessage],
    tool_total_budget: usize,
) {
    use crate::export::{
        truncate_tool_field, truncate_tool_result, ExportToolCall, ExportToolCheckpoint,
        ExportToolResult, TOOL_CHECKPOINT_MAX_BYTES, TOOL_INPUT_MAX_BYTES, TOOL_RESULT_MAX_BYTES,
    };
    // 根目录 canonicalize 只碰目录（必存在），不碰 checkpoint 文件本身。
    let agent_root_canon = agent_root.canonicalize().ok();
    let mut budget_left = tool_total_budget;
    for msg in messages.iter_mut() {
        if msg.role != "status" {
            continue;
        }
        // 直播未落库（msg_id=0）：拍板的降级说明，不查库、不走旧注记。
        if msg.msg_id <= 0 {
            msg.tool_detail_error = Some("该工具行尚未落库，无法读取完整详情".into());
            continue;
        }
        match session.load_tool_chain_detail(CHANNEL_DESKTOP, chat_id, msg.msg_id) {
            Ok(Some(detail)) => {
                let dto = tool_chain_detail_dto(msg.msg_id, &detail);
                let mut tools = Vec::with_capacity(dto.calls.len());
                for c in &dto.calls {
                    // 预算耗尽短路：不再序列化/截断（不先加载再丢弃）。
                    if budget_left == 0 {
                        tools.push(ExportToolCall {
                            name: c.name.clone(),
                            skill: c.skill.clone(),
                            input: String::new(),
                            duration_ms: c.duration_ms,
                            result: None,
                            checkpoint: None,
                            content_omitted: true,
                        });
                        continue;
                    }
                    let input = serde_json::to_string_pretty(&c.input)
                        .unwrap_or_else(|_| "（入参无法序列化）".to_string());
                    let (input, _) = truncate_tool_field(&input, TOOL_INPUT_MAX_BYTES);
                    let mut used = input.len();
                    let result = if let Some(r) = &c.result {
                        let (content, _) = truncate_tool_result(&r.content, TOOL_RESULT_MAX_BYTES);
                        used += content.len();
                        Some(ExportToolResult {
                            content,
                            is_error: r.is_error,
                        })
                    } else {
                        None
                    };
                    let checkpoint = c.checkpoint.as_ref().map(|cp| {
                        let before = cp.before.as_ref().map(|b| {
                            let (t, _) = truncate_tool_field(b, TOOL_CHECKPOINT_MAX_BYTES);
                            used += t.len();
                            t
                        });
                        ExportToolCheckpoint {
                            path: relativize_tool_path(
                                &cp.path,
                                agent_root,
                                agent_root_canon.as_deref(),
                            ),
                            before,
                            deleted: cp.deleted,
                        }
                    });
                    // 先算后挂：本调用正文超出剩余预算 → 整条只留元信息
                    // （字段 cap 后最坏 2+8+8 MiB，不能让总量冲破安全阀）。
                    if used > budget_left {
                        tools.push(ExportToolCall {
                            name: c.name.clone(),
                            skill: c.skill.clone(),
                            input: String::new(),
                            duration_ms: c.duration_ms,
                            result: None,
                            checkpoint: None,
                            content_omitted: true,
                        });
                        budget_left = 0;
                        continue;
                    }
                    budget_left -= used;
                    tools.push(ExportToolCall {
                        name: c.name.clone(),
                        skill: c.skill.clone(),
                        input,
                        duration_ms: c.duration_ms,
                        result,
                        checkpoint,
                        content_omitted: false,
                    });
                }
                msg.tools = tools;
            }
            Ok(None) => {
                msg.tool_detail_error =
                    Some("未找到工具详情（可能不是工具调用行或已被清理）".into());
            }
            Err(e) => {
                msg.tool_detail_error = Some(format!("读取工具详情失败: {e}"));
            }
        }
    }
}

/// checkpoint 显示路径相对化：词法 strip_prefix（Path 组件语义，防
/// `C:\agent2` 被 `C:\agent` 字符串前缀误剥），不读盘；工作区内剥前缀，
/// 工作区外原样保留。
fn relativize_tool_path(
    path: &str,
    agent_root: &std::path::Path,
    agent_root_canon: Option<&std::path::Path>,
) -> String {
    let p = std::path::Path::new(path);
    if let Ok(rel) = p.strip_prefix(agent_root) {
        return rel.to_string_lossy().into_owned();
    }
    if let Some(canon) = agent_root_canon {
        if let Ok(rel) = p.strip_prefix(canon) {
            return rel.to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

/// write / edit / delete 调用的入参路径（归一化后的全路径）与其「以 `/<入参路径>` 结尾」后缀。
///
/// 与 checkpoint 写入侧 `resolve_like_file_tool` + `display_path` 同一套词法规范化：
/// 去掉 Windows verbatim 前缀（`\\?\` / `\\?\UNC\`），分隔符统一正斜杠，空段 / `.` 丢弃、
/// `..` 回退一级但不越过锚（盘符 `C:`、UNC 的 `//server/share`、POSIX 根——与
/// `PathBuf::pop` 在根上是空操作一致）——否则 `src/./a.rs`、`src/../b.rs`、`C:\work\.\a.rs`
/// 这类入参永远配不上库里折叠后的路径，而它们的 checkpoint 还可能被同链更短后缀的
/// 调用按第二档抢走。绝对前缀只保留给第一档的相等比较。
///
/// 锚判定不分平台：POSIX 上首段恰好形如 `x:` 的相对路径、或 `//server/..` 这类紧跟
/// `..` 的输入会与写入侧折叠结果不同（写入侧在 POSIX 上把它们当普通段弹掉）——属病态
/// 输入，接受其落到第二档后缀 / 无匹配。
fn checkpoint_wanted_path(tool: &str, input: &serde_json::Value) -> Option<(String, String)> {
    if !matches!(tool, "write" | "edit" | "delete") {
        return None;
    }
    let raw = input.get("path").and_then(serde_json::Value::as_str)?;
    let text = raw.replace('\\', "/");
    let text = if let Some(rest) = text.strip_prefix("//?/UNC/") {
        format!("//{rest}")
    } else if let Some(rest) = text.strip_prefix("//?/") {
        rest.to_string()
    } else {
        text
    };
    let unc = text.starts_with("//");
    let is_drive = |segment: &str| {
        segment.len() == 2
            && segment.ends_with(':')
            && segment.starts_with(|ch: char| ch.is_ascii_alphabetic())
    };
    let mut segments: Vec<&str> = Vec::new();
    // 锚段数：UNC 的 server/share 两段、盘符一段；`..` 不弹出锚段。
    let mut anchored = 0usize;
    for segment in text.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.len() > anchored {
                    segments.pop();
                }
            }
            other => {
                segments.push(other);
                if (unc && segments.len() <= 2) || (segments.len() == 1 && is_drive(other)) {
                    anchored = segments.len();
                }
            }
        }
    }
    if segments.is_empty() {
        return None;
    }
    let joined = segments.join("/");
    let suffix = format!("/{joined}");
    let full = if text.starts_with("//") {
        format!("//{joined}")
    } else if text.starts_with('/') {
        suffix.clone()
    } else {
        joined
    };
    Some((full, suffix))
}

/// 把同链 checkpoint 配给 write / edit / delete 调用：checkpoint 记的是归一化绝对路径，
/// 入参可能是相对路径。两档全局配对而不是逐调用贪心：先配「归一化后相等」的，再按
/// 「以 `/<入参路径>` 结尾」配且更长的后缀优先——checkpoint 只在文件确有变化时才记，
/// 同链 `write a.rs`（内容未变、无 checkpoint）+ `write src/a.rs` 时，`…/src/a.rs` 不会
/// 被前者按短后缀抢走、给 write 面板配上别的文件的「写入前」。同档内按调用顺序取（同一
/// 文件多次写入各配一条）。仍无法区分的只剩「同路径两次写入、第一次未改动」：checkpoint
/// 不带 tool_use_id，按调用顺序归第一条。
fn pair_checkpoints<'a>(
    calls: &[(&str, &serde_json::Value)],
    checkpoints: &[&'a rclaw_store::FileCheckpointRecord],
) -> Vec<Option<&'a rclaw_store::FileCheckpointRecord>> {
    let wanted: Vec<Option<(String, String)>> = calls
        .iter()
        .map(|(tool, input)| checkpoint_wanted_path(tool, input))
        .collect();
    let paths: Vec<String> = checkpoints
        .iter()
        .map(|cp| cp.path.replace('\\', "/"))
        .collect();
    let mut assigned: Vec<Option<&'a rclaw_store::FileCheckpointRecord>> = vec![None; calls.len()];
    let mut taken = vec![false; checkpoints.len()];
    // 第一档：归一化后相等。
    for (ci, want) in wanted.iter().enumerate() {
        let Some((full, _)) = want else { continue };
        if let Some(k) = (0..paths.len()).find(|&k| !taken[k] && paths[k] == *full) {
            taken[k] = true;
            assigned[ci] = Some(checkpoints[k]);
        }
    }
    // 第二档：后缀匹配，长后缀优先，同长按调用顺序 / checkpoint 顺序。
    let mut candidates: Vec<(std::cmp::Reverse<usize>, usize, usize)> = Vec::new();
    for (ci, want) in wanted.iter().enumerate() {
        if assigned[ci].is_some() {
            continue;
        }
        let Some((_, suffix)) = want else { continue };
        for (k, path) in paths.iter().enumerate() {
            if !taken[k] && path.ends_with(suffix.as_str()) {
                candidates.push((std::cmp::Reverse(suffix.len()), ci, k));
            }
        }
    }
    candidates.sort_unstable();
    for (_, ci, k) in candidates {
        if assigned[ci].is_none() && !taken[k] {
            taken[k] = true;
            assigned[ci] = Some(checkpoints[k]);
        }
    }
    assigned
}

/// 历史快照：完整 transcript 里最近 200 条可回放行 / 4 MB 映射为条目，附带行级游标。
///
/// 与 `chat_export_full` 同源读 transcript，而不是 provider 可见的压缩视图：压缩是非破坏性的，
/// 回放若按压缩视图渲染，压缩点处会无提示地缺一段中间对话（boundary 行只是摘要，还被
/// 过滤掉）。boundary 行与工具结果载体由 store 在 SQL 层筛掉、不占 200 条的额度（否则
/// 工具密集的会话首屏只剩几条对话）；下面的过滤只是兜底。
///
/// 游标语义见 `rclaw_store::session::ChatSnapshot`：前端存下它，turn 收尾 / 窗口重新
/// 可见时用 [`chat_history_since`] 按游标续读，重连不重拉全量。
#[tauri::command]
pub async fn chat_history(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<ChatHistorySnapshot, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    // 只读，不改库（目标会话可能正有 turn 在追加：进程内共用一条连接、按互斥锁串行，
    // 这里只是排在写事务之后读到一致快照，不与之交错）。
    let session_read = session.clone();
    let chat_id_read = chat_id.clone();
    let (snap, metas, models, prior) = run_blocking("读取会话历史", move || {
        let snap = session_read
            .load_chat_snapshot(CHANNEL_DESKTOP, &chat_id_read, 200, 4 * 1024 * 1024)
            .map_err(|e| e.to_string())?;
        let metas = load_tool_call_metas(
            &session_read,
            CHANNEL_DESKTOP,
            &chat_id_read,
            &snap.messages,
        );
        let models = load_model_metas(
            &session_read,
            CHANNEL_DESKTOP,
            &chat_id_read,
            &snap.messages,
        );
        let prior = owner_user_before(
            &session_read,
            CHANNEL_DESKTOP,
            &chat_id_read,
            &snap.messages,
        );
        Ok((snap, metas, models, prior))
    })
    .await?;
    let mut entries = history_entries_from(&snap.messages, &metas, &models, prior);
    // 只保留最近 80 行，避免长会话首屏过载（游标不受影响：窗口外的旧行已消费）。
    let cut = retain_last_rows(&mut entries, 80);
    let oldest_id = entries
        .iter()
        .map(|entry| entry.id)
        .min()
        .unwrap_or(snap.oldest_id);
    let chat_for_check = chat_id.clone();
    let record_for_check = snap.record_id;
    let has_older = if cut > 0 {
        true
    } else if oldest_id > 0 {
        run_blocking("检查更早会话历史", move || {
            has_visible_history_before(&session, &chat_for_check, record_for_check, oldest_id)
        })
        .await?
    } else {
        false
    };
    Ok(ChatHistorySnapshot {
        entries,
        cursor: snap.cursor,
        truncated: has_older,
        oldest_id,
        has_older,
        record_id: snap.record_id,
        suppressed_ids: snap.suppressed_stage_ids,
    })
}

/// 投影感知的「还有更早可见条目」检查：跳过只被 SQL 过滤放行但界面不显示的行
/// （空白 user、摘要、坏 JSON 等），避免出现假的「还有更早消息」按钮。
fn has_visible_history_before(
    session: &rclaw_store::SessionStore,
    chat_id: &str,
    expected_record_id: Option<i64>,
    before_id: i64,
) -> Result<bool, String> {
    let mut before = before_id;
    for _ in 0..512 {
        let Some(page) = session
            .load_chat_page_before(
                CHANNEL_DESKTOP,
                chat_id,
                expected_record_id,
                before,
                80,
                4 * 1024 * 1024,
            )
            .map_err(|e| e.to_string())?
        else {
            // 会话记录已替换：旧历史的 has_older 结论作废。
            return Ok(false);
        };
        if page.messages.is_empty() {
            // 扫描到坏行/空投影页但边界仍前进：继续看向前扫描，不能把一页空投影
            // 当作「没有更早历史」。
            if page.has_older && page.oldest_id > 0 && page.oldest_id < before {
                before = page.oldest_id;
                continue;
            }
            return Ok(false);
        }
        let metas = load_tool_call_metas(session, CHANNEL_DESKTOP, chat_id, &page.messages);
        let models = load_model_metas(session, CHANNEL_DESKTOP, chat_id, &page.messages);
        let prior = owner_user_before(session, CHANNEL_DESKTOP, chat_id, &page.messages);
        let entries = history_entries_from(&page.messages, &metas, &models, prior);
        if !entries.is_empty() {
            return Ok(true);
        }
        if !page.has_older || page.oldest_id <= 0 || page.oldest_id >= before {
            return Ok(false);
        }
        before = page.oldest_id;
    }
    // 扫描预算用尽：游标已推进但还未确认，保守保留「可能还有更早」让入口可继续
    // 翻页（后续 chat_history_before 从推进后的游标继续扫描），不能武断返回 false
    // 使长串不可见行之后的真实历史永久不可达。
    Ok(true)
}

/// 向前翻页：返回 `before_id` 之前的一页条目（升序）+ 新的下界/是否还有更早。
/// 同一读快照里校验 `expected_record_id`（会话删除/重建后旧页响应作废）；旧页
/// 不改变新消息增量游标。坏行/空投影的页在内部继续向下扫描，避免空页循环。
#[tauri::command]
pub async fn chat_history_before(
    state: State<'_, AppState>,
    chat_id: String,
    expected_record_id: Option<i64>,
    before_id: i64,
) -> Result<ChatHistoryPage, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    if before_id <= 0 {
        return Err(format!("非法游标: {before_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("读取更早会话历史", move || {
        let mut before = before_id;
        let mut last_oldest = before_id;
        let mut last_has_older = false;
        let mut last_record = None;
        for _ in 0..8 {
            let Some(page) = session
                .load_chat_page_before(
                    CHANNEL_DESKTOP,
                    &chat_id,
                    expected_record_id,
                    before,
                    80,
                    4 * 1024 * 1024,
                )
                .map_err(|e| e.to_string())?
            else {
                return Err("会话记录已变化，请重新加载会话".to_string());
            };
            last_oldest = page.oldest_id;
            last_has_older = page.has_older;
            last_record = page.record_id;
            let metas = load_tool_call_metas(&session, CHANNEL_DESKTOP, &chat_id, &page.messages);
            let models = load_model_metas(&session, CHANNEL_DESKTOP, &chat_id, &page.messages);
            let prior = owner_user_before(&session, CHANNEL_DESKTOP, &chat_id, &page.messages);
            let entries = history_entries_from(&page.messages, &metas, &models, prior);
            if !entries.is_empty() {
                // 与首屏同一可见性口径：不能直接把 SQL 的 has_older 暴露给界面
                // （更早行可能全是不可见投影，会造成假的「还有更早」按钮）。
                let has_older = if page.has_older && page.oldest_id > 0 {
                    has_visible_history_before(&session, &chat_id, page.record_id, page.oldest_id)?
                } else {
                    false
                };
                return Ok(ChatHistoryPage {
                    entries,
                    oldest_id: page.oldest_id,
                    has_older,
                    record_id: page.record_id,
                });
            }
            if !page.has_older {
                return Ok(ChatHistoryPage {
                    entries: Vec::new(),
                    oldest_id: page.oldest_id,
                    has_older: false,
                    record_id: page.record_id,
                });
            }
            // 空投影页：扫描边界必须前进，否则停止（绝不空页循环）。
            if page.oldest_id >= before || page.oldest_id <= 0 {
                break;
            }
            before = page.oldest_id;
        }
        // 扫描预算用尽：保留已推进的游标和「可能还有更早」，下一次翻页从这里继续。
        Ok(ChatHistoryPage {
            entries: Vec::new(),
            oldest_id: last_oldest,
            has_older: last_has_older && last_oldest < before_id,
            record_id: last_record,
        })
    })
    .await
}

/// 首屏截断按持久化行计而不按条目计：同一行派生的 thinking / status / 正文条目同进退，
/// 思考 / 工具密集的会话也不会被派生条目挤掉对话本身（按条目截断时 80 条可能只剩
/// 二三十轮对话，且会把一行的思考块留下、正文裁掉）。返回裁掉的条目数。
fn retain_last_rows(entries: &mut Vec<HistoryMsgDto>, rows: usize) -> usize {
    let mut distinct = 0usize;
    let mut last_id: Option<i64> = None;
    let mut cut = 0usize;
    for (i, entry) in entries.iter().enumerate().rev() {
        if last_id != Some(entry.id) {
            last_id = Some(entry.id);
            distinct += 1;
            if distinct > rows {
                cut = i + 1;
                break;
            }
        }
    }
    if cut > 0 && cut < entries.len() {
        // 首屏保留段不得从一轮中间开始：若切点落在助手/思考/状态条目上，
        // 向后推进到该轮之前的用户行（宁可少保留几行，也不截断问答轮次）。
        if let Some(next_user) = entries[cut..]
            .iter()
            .position(|entry| entry.role == "user")
            .map(|offset| cut + offset)
        {
            if next_user < entries.len() {
                cut = next_user;
            }
        }
    }
    entries.drain(..cut);
    cut
}

/// 行级增量：返回 `after`（前端持有的 `last_seen_row_id`）之后新落库的条目 + 新游标。
///
/// 与快照同一套「可回放行 → 条目」映射；不做字节裁剪也不做首屏截断——游标已声明
/// 消费的行不会二次投递，这里丢了就永远丢了（截断只按条数，`more` 提示续拉）。
/// status 条目同样产出（带 `tool_calls`）：直播工具行由前端按 (文案, 角色) 对位盖章、
/// 并用它补齐错过的结束事件（侧表成败 / 耗时），不会双份。
#[tauri::command]
pub async fn chat_history_since(
    state: State<'_, AppState>,
    chat_id: String,
    after: i64,
    expected_record_id: Option<i64>,
) -> Result<ChatHistoryDelta, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    if after < 0 {
        return Err(format!("非法游标: {after}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let (delta, metas, models, prior) = run_blocking("读取会话增量", move || {
        let delta = session
            .load_chat_delta_checked(CHANNEL_DESKTOP, &chat_id, expected_record_id, after, 200)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "会话记录已变化，请重新加载会话".to_string())?;
        let metas = load_tool_call_metas(&session, CHANNEL_DESKTOP, &chat_id, &delta.messages);
        let models = load_model_metas(&session, CHANNEL_DESKTOP, &chat_id, &delta.messages);
        let prior = owner_user_before(&session, CHANNEL_DESKTOP, &chat_id, &delta.messages);
        Ok((delta, metas, models, prior))
    })
    .await?;
    Ok(ChatHistoryDelta {
        entries: history_entries_from(&delta.messages, &metas, &models, prior),
        cursor: delta.cursor,
        more: delta.more,
        record_id: delta.record_id,
        suppressed_ids: delta.suppressed_ids,
    })
}

/// 取回「已释放抑制」的目标阶段行（codex R9 #53）：首屏快照与行级增量在 SQL 层
/// 就把当时仍被抑制的阶段行过滤掉了（`GOAL_STAGE_SUPPRESSED_SQL`），前端既没装
/// 过这些行、增量游标也已越过其行 id——聚合行失效导致抑制集合收缩时，仅靠游标
/// 增量无法追回。这里按行 id 精确回查（[`rclaw_store::session::
/// fetch_stage_rows_by_ids`]：只返回属于该会话行、当前确实可回放、仍带
/// goal_stage 出处的行），并按快照/增量同一套投影转换成历史条目，前端直接插回。
#[tauri::command]
pub async fn goal_stage_released_rows(
    state: State<'_, AppState>,
    session_row_id: i64,
    stage_row_ids: Vec<i64>,
) -> Result<Vec<HistoryMsgDto>, String> {
    if session_row_id <= 0 {
        return Err(format!("非法会话行 id: {session_row_id}"));
    }
    if stage_row_ids.is_empty() {
        return Ok(Vec::new());
    }
    // 收缩恢复一次至多回填一批被释放的阶段行；codex R10 #65：放宽到 portable
    // 合法上限 1024（前端按 ≤512 一批分批请求，避免合法大批释放被拒）。
    if stage_row_ids.len() > 1024 {
        return Err(format!("阶段行数量超限: {}", stage_row_ids.len()));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    run_blocking("取回已释放阶段行", move || {
        let rows =
            rclaw_store::session::fetch_stage_rows_by_ids(&session, session_row_id, &stage_row_ids)
                .map_err(|e| e.to_string())?;
        // 稀疏回查只取阶段行，同一批可能跨过多条未投影的用户消息。
        let chat_id = session
            .list_sessions(Some(CHANNEL_DESKTOP))
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|summary| summary.row_id == session_row_id)
            .map(|summary| summary.chat_id)
            .ok_or_else(|| "会话记录已变化".to_string())?;
        let mut entries = Vec::new();
        for row in &rows {
            let prior = session
                .last_user_row_before(CHANNEL_DESKTOP, &chat_id, row.id)
                .map_err(|error| error.to_string())?;
            let models = session
                .load_model_metas(CHANNEL_DESKTOP, &chat_id, row.id, row.id)
                .map_err(|error| error.to_string())?;
            let metas = if row.has_tool_calls() {
                session
                    .load_tool_call_metas(CHANNEL_DESKTOP, &chat_id, row.id, row.id)
                    .map_err(|error| error.to_string())?
            } else {
                ToolCallMetas::new()
            };
            entries.extend(history_entries_from(
                std::slice::from_ref(row),
                &metas,
                &models,
                prior,
            ));
        }
        if session
            .session_row_id(CHANNEL_DESKTOP, &chat_id)
            .map_err(|error| error.to_string())?
            != Some(session_row_id)
        {
            return Err("会话记录已变化".to_string());
        }
        Ok(entries)
    })
    .await
}

/// 「未保存」消息重试写入结果。
#[derive(Debug, Serialize)]
pub struct RetryPersistDto {
    pub record_id: i64,
    pub message_id: i64,
}

/// 重试写入一条落库失败的消息（docs/chat-history-replay.md）：按提交身份幂等
/// （同一 commit_key 只写一次，返回首次写入的 message_id）；只补写消息行，
/// 不重放模型/工具。待重试载荷保存在 state.sqlite 私有表（工作区工具不可写）。
#[tauri::command]
pub async fn chat_retry_persist(
    state: State<'_, AppState>,
    chat_id: String,
    commit_key: String,
) -> Result<RetryPersistDto, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    if commit_key.is_empty()
        || commit_key.len() > 128
        || !commit_key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err("非法重试标识".to_string());
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let layout = session.layout().clone();
    let key = commit_key.clone();
    let chat = chat_id.clone();
    let result = run_blocking("重试保存未保存消息", move || {
        // 先查幂等账本：上次已提交但响应丢失时，即使待重试载荷已消费也能幂等返回；
        // 账本内校验会话行身份，删除/重建后的旧提交不会被当成功。
        if let Some((record_id, message_id)) = session
            .lookup_persisted_commit(CHANNEL_DESKTOP, &chat, &key)
            .map_err(|e| format!("重试保存失败: {e}"))?
        {
            return Ok(RetryPersistDto {
                record_id,
                message_id,
            });
        }
        let pending = session
            .load_pending_commit(&key)
            .map_err(|e| format!("读取待重试消息失败: {e}"))?
            .ok_or_else(|| "未找到待重试保存的消息（可能已保存或已过期）".to_string())?;
        if pending.channel != CHANNEL_DESKTOP || pending.chat_id != chat {
            return Err("待重试保存的消息与会话不匹配".to_string());
        }
        let (record_id, message_id) = session
            .append_idempotent_commit(
                CHANNEL_DESKTOP,
                &chat,
                &pending.message,
                &key,
                pending.record_id,
                pending.require_absent,
                pending.meta_kind.as_deref(),
                pending.model_meta.as_ref(),
                &pending.payload_sha256,
                pending.tail_message_id,
                &pending.stage_row_ids,
            )
            .map_err(|e| format!("重试保存失败: {e}"))?;
        // codex R8 #13 / R9 #19：成功落库后补记「最终消息 → 文档」来源绑定，但
        // 重试路径只认**注册时随载荷持久化的已验证生产者事实**（可选字段
        // `document_producer_facts`：rel_path + sha256 + 会话行身份），且只绑定
        // assistant 投递——不再现场重算当前项目归属（聊天移到别的项目后按新
        // 项目重算会把 A 树文件绑进来），也不对 user 消息触发绑定；事实缺失/
        // 为空（旧载荷、捕获失败、user 行）一律 fail-closed 不绑定，同名同内容
        // 的替换文件不得凭旧生产者来源继承 provenance。
        if pending.role == "assistant" {
            let facts: Vec<rclaw_runtime::turn::DocumentProducerFact> = pending
                .document_producer_facts
                .as_ref()
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default();
            if !facts.is_empty() {
                let text: String = pending
                    .message
                    .content
                    .iter()
                    .filter_map(|block| block.as_text())
                    .collect::<Vec<_>>()
                    .join("");
                rclaw_runtime::turn::bind_final_message_document_origins_matching(
                    &session,
                    &layout,
                    None,
                    CHANNEL_DESKTOP,
                    &chat,
                    pending.record_id,
                    &text,
                    message_id,
                    &facts,
                );
            }
        }
        Ok(RetryPersistDto {
            record_id,
            message_id,
        })
    })
    .await?;
    notify_sync_local_change(&state);
    Ok(result)
}

/// 归档会话：打 `archived_at` 标记（恢复 = 清除标记）；消息、chat_id 都不动。
#[tauri::command]
pub async fn chat_archive(
    state: State<'_, AppState>,
    chat_id: String,
    expected_record_id: Option<i64>,
) -> Result<(), String> {
    set_chat_archived(&state, chat_id, true, expected_record_id).await
}

/// 恢复归档会话。
#[tauri::command]
pub async fn chat_restore(
    state: State<'_, AppState>,
    chat_id: String,
    expected_record_id: Option<i64>,
) -> Result<(), String> {
    set_chat_archived(&state, chat_id, false, expected_record_id).await
}

async fn set_chat_archived(
    state: &AppState,
    chat_id: String,
    archive: bool,
    expected_record_id: Option<i64>,
) -> Result<(), String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let cascade_chat_id = chat_id.clone();
    run_blocking("更新会话归档状态", move || match expected_record_id {
        Some(expected) => session
            .set_archived_checked(CHANNEL_DESKTOP, &chat_id, archive, Some(expected))
            .map(|_| ())
            .map_err(|e| format!("更新会话归档状态失败: {e}")),
        None => set_session_archived(&session, &chat_id, archive),
    })
    .await?;
    // 归档标记跟着会话同步。
    notify_sync_local_change(state);
    // 归档即清场（与删除同语义）：该会话的后台执行记录（终态）一并从「Agent 状态 /
    // 任务概览」移除；恢复会话不回滚这一步。活任务保留——完成后成为终态记录，可被
    // 清除按钮清走。agent 未启动时不存在执行记录，跳过。
    if archive {
        if let Some(runtime) = state.agent_runtime() {
            let removed = runtime
                .forget_session_executions(CHANNEL_DESKTOP, &cascade_chat_id)
                .await;
            if removed > 0 {
                tracing::info!("已归档会话 {cascade_chat_id}，级联清除 {removed} 条后台执行记录");
            }
        }
    }
    Ok(())
}

/// 归档 / 恢复的核心：只改会话标记，与 Tauri 状态解耦便于测试。
///
/// /clear 会在 UI 列表刷新前删掉会话；会话已不在 = 无事可做，视为成功，
/// 让前端刷新列表清掉幽灵条目，而不是报错把条目卡死。
fn set_session_archived(
    session: &rclaw_store::session::SessionStore,
    chat_id: &str,
    archive: bool,
) -> Result<(), String> {
    session
        .set_archived(CHANNEL_DESKTOP, chat_id, archive)
        .map(|_existed| ())
        .map_err(|e| format!("更新会话归档状态失败: {e}"))
}

/// 同键新身份入口（导入 / 回收站恢复 /「与智能体对话」重开）解除运行时删除标记：
/// 恢复该会话的正常准入（见 [`rclaw_runtime::SessionLifecycle::revive_session`]）。
/// 幂等：未登记过删除时是空操作。
/// 返回是否真的开门：false = 清理占位中 / 行身份核验未过（r47 P1-3/P1-5/
/// P2-1）。三段式在运行时内完成——占位检查+版本快照 → 阻塞池读行 →
/// 复核后开门；读取期间清空完成登记/删除/开门 → 复核失败幂等 false。
/// UI 据此不把该键标成可发送。
#[tauri::command]
pub async fn session_revive_lifecycle(
    state: State<'_, AppState>,
    chat_id: String,
    expected_row: Option<i64>,
) -> Result<bool, String> {
    let lifecycle = state.session_lifecycle().ok_or("agent 尚未启动")?;
    Ok(lifecycle
        .revive_session_desktop(CHANNEL_DESKTOP, &chat_id, expected_row)
        .await)
}

/// 删除会话：删掉会话记录（消息、文件 checkpoint、用量锚点、自定义标题一并级联），
/// 再清掉 agent loop 里该会话的运行期状态（内存 usage 锚点、压缩防抖 / 冷却 / 地板）——
/// 库与内存一起归零，不给同名会话留下旧历史形态的判断。
/// 正在工作的会话由前端拦截（turn 收尾还会向该会话追加）；会话已不在 = 幂等成功。
///
/// 参与多端同步的会话：删除会传到其他设备（§7.5），各设备（包括本机）先留一份在回收站，
/// 保留期内可以恢复。`purge`（「彻底删除」）不留：本机不进回收站，其他设备也直接删掉。
/// 没开同步、或这个会话不参与同步时，两者都是普通的本机删除。
#[tauri::command]
pub async fn chat_delete(
    state: State<'_, AppState>,
    chat_id: String,
    purge: Option<bool>,
    expected_record_id: Option<i64>,
) -> Result<(), String> {
    delete_desktop_chat(
        &state,
        chat_id,
        purge.unwrap_or(false),
        expected_record_id,
        None,
    )
    .await
}

/// 出厂重置先删私聊，再动配置与记忆：会话删除是带行身份校验的原子事务，
/// 失败时不会重置任何配置/记忆；重置在清理守卫仍持有期间执行，避免新 turn 写回。
async fn delete_desktop_chat(
    state: &AppState,
    chat_id: String,
    purge: bool,
    expected_record_id: Option<i64>,
    reset_bot: Option<Box<dyn FnOnce() -> Result<(), String> + Send>>,
) -> Result<(), String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let engine = state.sync().ok_or("agent 尚未启动")?;
    let lifecycle = state.session_lifecycle().ok_or("agent 尚未启动")?;
    let cascade_chat_id = chat_id.clone();
    let deleted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let deleted_in = deleted.clone();
    let result = run_blocking("删除会话", move || {
        // 正在跑的会话不删：turn 收尾会把消息 / 检查点写回刚清空的 chat，变成一个只有
        // 半截历史的「幽灵会话」。后端兜底，不依赖前端是否按运行态禁用了删除按钮。
        // 残余窗口：判定只看 active map，一条已入 inbound 队列、尚未 spawn 成 turn 的消息
        // 看不见，它随后仍会在被删会话上开 turn（新会话、只有本轮历史）。正常 UI 流程里
        // 发送与删除同一会话不会并发；这里不为它持锁跨越整段删除（锁也挡不住队列里的
        // 消息），接受这一窗口。
        // 生命周期守卫（与批量同原语）：busy 判定 / 行域登记 / 删除占同一段
        // 准入互斥——空闲检查与登记之间的「已入站未 spawn」消息窗口关死
        // （cleanup 登记期间 spawn_turn 连停不下来的 cron 都不放行）。
        let Some(guard) = lifecycle.begin_cleanup(CHANNEL_DESKTOP, &chat_id) else {
            return Err("该会话还有正在进行的回复或等待重投的消息，请先停止再删除".into());
        };
        let factory_reset = reset_bot.is_some();
        // 行域登记先于删除：删除意图已确认，并发到达的绑定旧行/未绑定消息被
        // 准入拦下（守卫持有期间 spawn 全拦，登记先落定无窗口）。mark 原子返回
        // 【登记后的完整状态】（行值, 门, 新版本）——失败回滚用整个返回值恢复，
        // 版本比对恰好匹配本登记（r42 报告的 P1-3：登记前版本必然被推进后的
        // 版本比对拒掉）。
        lifecycle.forget_session(CHANNEL_DESKTOP, &chat_id);
        // 单删预登记用失败可撤销变体（r60 P1-1）：None（未知行）作废延迟
        // 开门申请——事务失败回滚时按撤销信息恢复申请（版本守卫保护并发
        // 的新申请）。缓存清理与 mark 拆开两步，语义与 forget_session_deleted
        // 的组合等价。
        let (marked, revoked_deferred, revoked_deferred_free) = lifecycle
            .mark_session_deleted_undoable(CHANNEL_DESKTOP, &chat_id, expected_record_id, true);
        // 经同步引擎删。守卫已由本调用持有：走 bulk-checked 的 caller-holds
        // 变体，引擎不再重复申请同键占用（否则自等两秒必报忙）。记录级前置
        // 条件在删除事务内核对：确认框打开后同 chat_id 可能已重建（同步恢复/
        // 导入），旧确认不能删到新记录。删除失败按快照回滚登记——假墓碑
        // 会封禁仍然存在的会话。
        let outcome = engine
            .delete_session_bulk_checked_opt(
                CHANNEL_DESKTOP,
                &chat_id,
                purge,
                expected_record_id,
                rclaw_store::session::BulkPinGuard::Ignore,
                true,
            )
            .map_err(|e| format!("删除会话失败: {e}"))
            .and_then(|outcome| match outcome {
                rclaw_store::session::BulkOutcome::Applied => Ok(()),
                // 带行绑定的 Missing = 确认后同键重建（保留原「记录已变化」
                // 语义）；无行绑定的 Missing = 未落库占位本就无行——幂等成功
                //（原 delete_session 的 Ok(false) 语义，前端据此摘除占位）。
                rclaw_store::session::BulkOutcome::Missing if expected_record_id.is_some() => {
                    Err("会话记录已变化，请刷新列表后再试".to_string())
                }
                rclaw_store::session::BulkOutcome::Missing => Ok(()),
                other => Err(format!("删除会话失败: {other:?}")),
            });
        if let Err(error) = outcome {
            lifecycle.restore_deleted_mark_with_deferred(
                CHANNEL_DESKTOP,
                &chat_id,
                marked,
                revoked_deferred,
                revoked_deferred_free,
            );
            drop(guard);
            return Err(error);
        }
        deleted_in.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(reset) = reset_bot {
            if let Err(error) = reset() {
                drop(guard);
                if factory_reset {
                    // 私聊已经清空：即使配置/记忆重置失败也把未绑定发送门打开，
                    // 否则后续队友交接/新私聊会被永久拦住直到手动重开会话。
                    if !lifecycle.revive_session_or_defer(CHANNEL_DESKTOP, &chat_id) {
                        tracing::debug!("出厂重置失败后的私聊门已登记延迟重开: {chat_id}");
                    }
                }
                return Err(format!(
                    "私聊已清空，但配置或记忆重置未完成，请重试。{error}"
                ));
            }
        }
        drop(guard);
        if factory_reset {
            // 角色仍在花名册中，允许新的交接消息开启空白私聊；若释放守卫的同一瞬
            // 又被别的清理占位，登记占位释放后自动开门（不要求私聊行仍存在）。
            if !lifecycle.revive_session_or_defer(CHANNEL_DESKTOP, &chat_id) {
                tracing::debug!("出厂重置后的私聊门已登记延迟重开: {chat_id}");
            }
        }
        Ok(())
    })
    .await;
    if deleted.load(std::sync::atomic::Ordering::SeqCst) {
        // 模型级联只清缓存（与批量口径一致）：删除事务已把模型 KV 随会话删掉；
        // 无条件的按键 kv_delete 会误删同键重建记录刚写入的模型选择。
        if let Some(slash) = state.slash() {
            slash.forget_session_model_cached_only(CHANNEL_DESKTOP, &cascade_chat_id);
        }
        // 级联清掉源自该会话的后台执行记录（仅终态；活任务保留，完成后可被「清除历史」清走）。
        // agent 未启动时不存在执行记录，跳过。
        if let Some(runtime) = state.agent_runtime() {
            let removed = runtime
                .forget_session_executions(CHANNEL_DESKTOP, &cascade_chat_id)
                .await;
            if removed > 0 {
                tracing::info!("已删除会话 {cascade_chat_id}，级联清除 {removed} 条后台执行记录");
            }
        }
    }
    result
}

// ---------------------------------------------------------------------------
// 多会话：一键清空 / 归档全部会话（侧栏批量入口）
// ---------------------------------------------------------------------------

/// 批量结果里的一条会话引用：chat_id + 操作当时核对的行主键。前端只对「仍是这
/// 一行」的本地状态做清理，同键重建出来的新记录不继承旧回执的级联。也用作
/// 显式清单模式的入参（用户多选勾删；行主键做删除事务内的一致性校验）。
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ChatsBulkChatRef {
    pub chat_id: String,
    pub record_id: i64,
}

/// 一键清空 / 归档全部会话的结果报告。
#[derive(Debug, Serialize)]
pub struct ChatsBulkReport {
    /// 本次实际归档的会话（action = "archive"）。
    pub archived: Vec<ChatsBulkChatRef>,
    /// 本次实际删除的会话（action = "delete"）。
    pub deleted: Vec<ChatsBulkChatRef>,
    /// 因「正在工作中」跳过的会话数。前端按运行态禁用了批量里的这些会话，这里是
    /// 后端兜底（确认框开着时对方刚好开跑等）。
    pub skipped_busy: usize,
    /// 因「默认不动置顶」跳过的会话数：入口快照之后刚被置顶（同进程操作或同步
    /// 合入），由写事务内置顶守卫拦下。确认框不勾「同时处理置顶」时快照里已置顶
    /// 的会话在入口就被排除，不计入这里。
    pub skipped_pinned: usize,
    /// 因记录已变化（快照之后同 chat_id 被同步重建等，事务内行主键校验不匹配）
    /// 或其他写入失败跳过的会话数；失败原因写日志。
    pub skipped_failed: usize,
}

/// 一键清空 / 归档全部会话（侧栏入口，前端先弹确认框），也支持**显式清单模式**
/// （会话列表多选勾删：`targets` 传用户勾选的会话清单）。
///
/// - `action = "archive"`：把未归档会话移入「已归档」分组（`archived_at` 标记，
///   消息不动、可恢复）。已归档的会话保持不变。
/// - `action = "delete"`：删除会话（全量模式含已归档的）。走单会话删除同一条管线
///   （`chat_delete` → 同步引擎）：参与多端同步的会话删除会传播到其他设备，各端按
///   回收站保留天数留档；批量不提供 purge（「彻底删除」），要逐个删。
/// - `targets = None`（全量模式）：作用于全部会话。`include_pinned = false`（默认）
///   时置顶会话保持不动——确认框的置顶询问默认不勾选；置顶核对在每条的写事务里
///   再做一次（[`BulkPinGuard::NotPinned`]），快照之后刚被置顶的会话同样不动，
///   计入 `skipped_pinned`。
/// - `targets = Some(…)`（显式清单模式）：只作用于用户勾选的清单——置顶与普通都
///   可以勾，勾选即意图，置顶守卫按 [`BulkPinGuard::Ignore`] 执行（不做「默认不动
///   置顶」的过滤与守卫，`include_pinned` 在此模式被忽略）。
/// - 正在工作的会话（活动 turn 未结束）一律跳过：单会话删除/归档此时在前端禁用，
///   批量也不能为一个会话中断整批，跳过数写进报告由前端提示。
///
/// 全量模式的会话清单来自命令入口当场读的库内快照；每条在写入前一刻重核忙碌，
/// 归档/删除的行主键与置顶核对都放进同一写事务。逐条独立：一条失败只跳过它自己。
#[tauri::command]
pub async fn chats_bulk_cleanup(
    state: State<'_, AppState>,
    action: String,
    include_pinned: bool,
    targets: Option<Vec<ChatsBulkChatRef>>,
) -> Result<ChatsBulkReport, String> {
    if action != "archive" && action != "delete" {
        return Err(format!("未知的批量操作: {action}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let lifecycle = state.session_lifecycle().ok_or("agent 尚未启动")?;
    let delete_mode = action == "delete";
    // 删除走同步引擎（回收站 / 删除登记 / 传播），与单会话删除同一条管线；归档
    // 只动 archived_at 标记，不需要引擎。
    let engine = if delete_mode {
        Some(state.sync().ok_or("agent 尚未启动")?)
    } else {
        None
    };
    // 目标清单：显式勾选模式 = 用户多选的清单（校验 id 形态、跳过群编排内部会话），
    // 置顶/普通以勾选为准；全量模式 = 入口当场读的库内快照 + 入口预筛（grp- / 置顶
    // 默认排除 / 归档模式排除已归档）。
    let (worklist, pin_guard) = if let Some(targets) = targets {
        let mut worklist: Vec<(String, i64)> = Vec::new();
        for target in targets {
            if !is_valid_chat_id(&target.chat_id) || target.chat_id.starts_with("grp-") {
                continue;
            }
            worklist.push((target.chat_id, target.record_id));
        }
        (worklist, rclaw_store::session::BulkPinGuard::Ignore)
    } else {
        let snapshot_session = session.clone();
        let (pins, summaries) = run_blocking("读取会话列表", move || {
            let (_titles, pins, summaries, _derived) = snapshot_session
                .session_list_snapshot(CHANNEL_DESKTOP)
                .map_err(|e| format!("读取会话列表失败: {e}"))?;
            Ok((pins, summaries))
        })
        .await?;
        let mut worklist: Vec<(String, i64)> = Vec::new();
        for summary in summaries {
            // Bot Mode：群成员会话（grp-…）是编排内部会话，不进用户会话列表，
            // 批量操作也不碰它们（与 chat_list 同一过滤）。
            if summary.chat_id.starts_with("grp-") {
                continue;
            }
            // 入口预筛：置顶会话默认不动（确认框默认不勾「同时处理置顶」）。
            if !include_pinned && pins.contains_key(&summary.chat_id) {
                continue;
            }
            // 归档只作用于未归档的会话；已归档的保持不变（先于忙碌判定：已归档且
            // 还有活动 turn 的记录不属于本次目标，不算「跳过正在工作」）。
            if !delete_mode && summary.archived {
                continue;
            }
            worklist.push((summary.chat_id, summary.row_id));
        }
        let pin_guard = if include_pinned {
            rclaw_store::session::BulkPinGuard::Ignore
        } else {
            rclaw_store::session::BulkPinGuard::NotPinned
        };
        (worklist, pin_guard)
    };
    let mut report = ChatsBulkReport {
        archived: Vec::new(),
        deleted: Vec::new(),
        skipped_busy: 0,
        skipped_pinned: 0,
        skipped_failed: 0,
    };
    let runtime = state.agent_runtime();
    let slash = state.slash();

    // 逐条：占住会话（清理守卫）→ 写入 → 复核 → 级联 → 立即释放守卫再处理下一条
    // （已完成的目标不拿着登记等排在后面的目标：守卫挂着时该会话的发送会先排队，
    // 每键重投队列有长度上限）。begin_cleanup 与合入同一套登记与锁序，但 busy 判定
    // 覆盖任意活动 turn（含不碰历史的 cron——会话马上要被归档/删除，任何轮次都别
    // 再启动），且登记期间 spawn_turn 连 cron 也不放行：忙碌判定与登记在同一把
    // active 锁里完成，「检查之后、写入之前刚好启动」的窗口从机制上堵死。引擎侧对
    // 同一登记的重复申请必失败（hold_session 空等两秒），故删除走
    // caller_holds_runtime_guard 路径。
    for (chat_id, record_id) in worklist {
        let Some(guard) = lifecycle.begin_cleanup(CHANNEL_DESKTOP, &chat_id) else {
            // 有任何活动 turn（含 cron）/ 已有合入登记 / 有消息在等重投 / 静默门被持有。
            report.skipped_busy += 1;
            continue;
        };
        // 写入（阻塞任务；守卫已挡住新 turn / 合入）。
        let write = {
            let session = session.clone();
            let engine = engine.clone();
            let chat_id = chat_id.clone();
            run_blocking("批量清空/归档会话", move || {
                if delete_mode {
                    engine
                        .as_ref()
                        .ok_or_else(|| "内部错误：删除模式缺少同步引擎".to_string())?
                        .delete_session_bulk_checked(
                            CHANNEL_DESKTOP,
                            &chat_id,
                            false,
                            record_id,
                            pin_guard,
                            true,
                        )
                        .map_err(|e| format!("批量删除会话 {chat_id} 失败: {e}"))
                } else {
                    session
                        .set_archived_bulk_checked(
                            CHANNEL_DESKTOP,
                            &chat_id,
                            true,
                            Some(record_id),
                            pin_guard,
                        )
                        .map_err(|e| format!("批量归档会话 {chat_id} 失败: {e}"))
                }
            })
            .await
        };
        let outcome = match write {
            Ok(outcome) => outcome,
            Err(e) => {
                drop(guard);
                tracing::warn!("{e}");
                report.skipped_failed += 1;
                continue;
            }
        };
        match outcome {
            rclaw_store::session::BulkOutcome::Applied => {
                let entry = ChatsBulkChatRef {
                    chat_id: chat_id.clone(),
                    record_id,
                };
                if delete_mode {
                    report.deleted.push(entry.clone());
                } else {
                    report.archived.push(entry.clone());
                }
                // 级联（与单会话删除/归档同语义）：运行期状态、会话级模型缓存、后台
                // 执行记录（终态；归档也清）。复核仍在这条守卫内做——守卫挡得住
                // 遵守登记的同键重建；会话包导入/回收站恢复不走登记，靠行主键复核
                // 兜底。复核失败只跳过该条并写日志，不影响回执与其它条目。活任务
                // 保留——完成后成为终态记录，可被清除按钮清走。
                let identity = match state.session() {
                    Some(verify) => {
                        let chat_id = chat_id.clone();
                        run_blocking("复核会话记录", move || {
                            verify
                                .session_row_id(CHANNEL_DESKTOP, &chat_id)
                                .map_err(|e| format!("复核会话记录失败: {e}"))
                        })
                        .await
                        .ok()
                    }
                    // agent 已停：不存在执行记录，级联无事可做。
                    None => None,
                };
                let identity_ok = match identity {
                    Some(current) => {
                        if delete_mode {
                            // 删除成功 = 行已不在；还在 = 被同键重建，新记录不继承
                            // 旧回执。
                            current.is_none()
                        } else {
                            // 归档不换行：行主键仍是那一行才级联。
                            current == Some(entry.record_id)
                        }
                    }
                    None => false,
                };
                if !identity_ok {
                    // 级联复核发现同键换代（或复核出错）：删除模式照样登记
                    // 【行域】删除标记（被删行 = 回执里的行主键）——拦住绑定
                    // 旧行的迟到消息。【复核出错（identity=None）时保守关闭首发
                    // 门】：无法确证替换行可接收该代提交；确证换代（读到 R2）
                    // 只登记行域（新行可接收其代提交，门保持开放，其 sessionRevive
                    // 另行开门）。归档不换行，仅记日志（原语义）。
                    if delete_mode {
                        let close_gate = identity.is_none();
                        lifecycle.mark_session_deleted(
                            CHANNEL_DESKTOP,
                            &chat_id,
                            Some(entry.record_id),
                            close_gate,
                        );
                        if !close_gate {
                            // 确证换代（读到存活行）：推进该键无绑定门代
                            // （r59 P1-4）——门全程未关，「关→开」不会发生；
                            // 停放的旧输入（入队于旧行时代）据此在重投比对中
                            // 失效，不跨行投递。复核出错分支关门，旧输入由
                            // 删除准入拒绝、换代复活按「关→开」推进门代。
                            lifecycle.bump_unbound_gate_generation(CHANNEL_DESKTOP, &chat_id);
                        }
                        // 换代也要失效会话级模型 / Web 选择缓存：删除事务已删旧行
                        // kv，但缓存按键命中——不失效会让同键新行继承旧行的 Web
                        // 选择。cached_only 只清缓存并推进 revision，新行自己写的
                        // 模型选择（kv）不受影响。
                        if let Some(slash) = &slash {
                            slash.forget_session_model_cached_only(CHANNEL_DESKTOP, &chat_id);
                        }
                    }
                    tracing::warn!(
                        "批量{}会话 {chat_id} 的级联复核未通过（记录已重建），跳过级联",
                        if delete_mode { "删除" } else { "归档" }
                    );
                } else {
                    if delete_mode {
                        lifecycle.forget_session_deleted(
                            CHANNEL_DESKTOP,
                            &chat_id,
                            Some(entry.record_id),
                        );
                        if let Some(slash) = &slash {
                            // 内存版：删除事务已把模型 kv 随会话删掉，无条件的
                            // kv_delete 会误删同键重建记录刚写入的模型选择。
                            slash.forget_session_model_cached_only(CHANNEL_DESKTOP, &chat_id);
                        }
                    }
                    if let Some(runtime) = &runtime {
                        let removed = runtime
                            .forget_session_executions(CHANNEL_DESKTOP, &chat_id)
                            .await;
                        if removed > 0 {
                            tracing::info!(
                                "批量操作已级联清除会话 {chat_id} 的 {removed} 条后台执行记录"
                            );
                        }
                    }
                }
                drop(guard);
            }
            rclaw_store::session::BulkOutcome::Missing => {
                // 快照之后记录消失或已重建：幂等跳过，与「记录已变化」同账。
                drop(guard);
                report.skipped_failed += 1;
            }
            rclaw_store::session::BulkOutcome::PinBlocked => {
                // 写事务内核对时已置顶：按「默认不动置顶」跳过。
                drop(guard);
                report.skipped_pinned += 1;
            }
            rclaw_store::session::BulkOutcome::AlreadyApplied => {
                // 入口快照之后用户已自己归档（同一行，事务内不改写既有 archived_at）：
                // 目标状态已达成，不算应用也不算跳过。
                drop(guard);
            }
            other => {
                // Superseded：引擎的重试分支在内部消化它，不应浮到这里；防御性
                // 处理为按条跳过。
                drop(guard);
                tracing::warn!("批量会话 {chat_id} 返回了未预期的结果: {other:?}");
                report.skipped_failed += 1;
            }
        }
    }
    // 归档标记的变化要告诉同步引擎去发布（删除路径在引擎里逐会话通知过了）。
    if !delete_mode {
        notify_sync_local_change(&state);
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// 多 agent：后台执行快照
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn agents_list(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let runtime = state.agent_runtime().ok_or("agent 尚未启动")?;
    Ok(runtime.executions_payload().await)
}

/// 清空已终态的后台执行记录（「Agent 状态 / 任务概览」的清除按钮）：只清任务历史（含
/// 子代理自己的 transcript），不影响用户会话；排队/运行/等待中的活任务保留。返回登记
/// 表里清掉的条数。
#[tauri::command]
pub async fn agents_clear_history(state: State<'_, AppState>) -> Result<usize, String> {
    let runtime = state.agent_runtime().ok_or("agent 尚未启动")?;
    Ok(runtime.clear_finished_executions().await)
}

// ---------------------------------------------------------------------------
// 子 agent 执行详情：实时快照 + 完整活动记录（transcript）+ 对话 / 取消
// ---------------------------------------------------------------------------

/// 子 agent 执行 id 的字符集校验：运行时生成的 id = 清洗后的名字（字母数字 / `-` /
/// `_`，可含非 ASCII 字母）+ 微秒时间戳 + 序号，不是会话 id 的 ASCII 子集；这里只拦
/// 明显不是 id 的输入（空 / 超长 / 含分隔符与控制字符），存在性由运行时登记表判定。
fn is_valid_agent_id(agent_id: &str) -> bool {
    !agent_id.is_empty()
        && agent_id.chars().count() <= 96
        && agent_id
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

/// 单条执行的实时详情：完整快照（spec / 进度 / 阶段 / handoff / 错误 / token 用量 /
/// 起止时刻）、尾部事件、可取消 / 可恢复、待读插话数。未知 id（已清除）报错。
#[tauri::command]
pub async fn agent_execution_detail(
    state: State<'_, AppState>,
    agent_id: String,
) -> Result<serde_json::Value, String> {
    if !is_valid_agent_id(&agent_id) {
        return Err(format!("非法子 agent id: {agent_id}"));
    }
    let runtime = state.agent_runtime().ok_or("agent 尚未启动")?;
    runtime
        .execution_detail(&agent_id)
        .await
        .ok_or_else(|| format!("子 agent 执行 {agent_id} 不存在（可能已被清除）"))
}

/// 子 agent 的完整活动记录（transcript）快照：与会话历史同一套投影——user 行（任务
/// 提示 / 用户插话 / 团队消息）、assistant 正文、thinking（Reasoning 块）、status（工具
/// 调用轮，带结构化 `tool_calls`）；游标语义与 [`chat_history`] 相同。
///
/// 记录在会话库通道 `subagent`、chat_id = agent_id（运行时在子代理循环里按前台同形落
/// 库）；尚未落任何行（刚排队）时返回空快照、游标 0。
#[tauri::command]
pub async fn agent_execution_history(
    state: State<'_, AppState>,
    agent_id: String,
) -> Result<ChatHistorySnapshot, String> {
    if !is_valid_agent_id(&agent_id) {
        return Err(format!("非法子 agent id: {agent_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let (snap, metas, models, prior) = run_blocking("读取子 agent 活动记录", move || {
        let snap = session
            .load_chat_snapshot(
                rclaw_runtime::SUBAGENT_CHANNEL,
                &agent_id,
                400,
                4 * 1024 * 1024,
            )
            .map_err(|e| e.to_string())?;
        let metas = load_tool_call_metas(
            &session,
            rclaw_runtime::SUBAGENT_CHANNEL,
            &agent_id,
            &snap.messages,
        );
        let models = load_model_metas(
            &session,
            rclaw_runtime::SUBAGENT_CHANNEL,
            &agent_id,
            &snap.messages,
        );
        let prior = owner_user_before(
            &session,
            rclaw_runtime::SUBAGENT_CHANNEL,
            &agent_id,
            &snap.messages,
        );
        Ok((snap, metas, models, prior))
    })
    .await?;
    let mut entries = history_entries_from(&snap.messages, &metas, &models, prior);
    // 子代理的记录以工具轮为主，首屏窗口比会话放宽（200 行）；更早的行只在游标之前，
    // 详情页不翻页——完整记录的事实源仍在库里。
    let cut = retain_last_rows(&mut entries, 200);
    let oldest_id = entries
        .iter()
        .map(|entry| entry.id)
        .min()
        .unwrap_or(snap.oldest_id);
    let has_older = snap.has_older || cut > 0;
    Ok(ChatHistorySnapshot {
        entries,
        cursor: snap.cursor,
        // 窗口外还有更早的行：首行不一定是任务书（前端据此决定首行标注）。
        truncated: has_older,
        oldest_id,
        has_older,
        record_id: snap.record_id,
        suppressed_ids: snap.suppressed_stage_ids,
    })
}

/// 子 agent 活动记录的行级增量（`agent_exec` 的 `transcript` 事件带来新游标后调用）。
#[tauri::command]
pub async fn agent_execution_history_since(
    state: State<'_, AppState>,
    agent_id: String,
    after: i64,
) -> Result<ChatHistoryDelta, String> {
    if !is_valid_agent_id(&agent_id) {
        return Err(format!("非法子 agent id: {agent_id}"));
    }
    if after < 0 {
        return Err(format!("非法游标: {after}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let (delta, metas, models, prior) =
        run_blocking("读取子 agent 活动记录增量", move || {
            let delta = session
                .load_chat_delta(rclaw_runtime::SUBAGENT_CHANNEL, &agent_id, after, 200)
                .map_err(|e| e.to_string())?;
            let metas = load_tool_call_metas(
                &session,
                rclaw_runtime::SUBAGENT_CHANNEL,
                &agent_id,
                &delta.messages,
            );
            let models = load_model_metas(
                &session,
                rclaw_runtime::SUBAGENT_CHANNEL,
                &agent_id,
                &delta.messages,
            );
            let prior = owner_user_before(
                &session,
                rclaw_runtime::SUBAGENT_CHANNEL,
                &agent_id,
                &delta.messages,
            );
            Ok((delta, metas, models, prior))
        })
        .await?;
    Ok(ChatHistoryDelta {
        entries: history_entries_from(&delta.messages, &metas, &models, prior),
        cursor: delta.cursor,
        more: delta.more,
        record_id: delta.record_id,
        suppressed_ids: delta.suppressed_ids,
    })
}

/// 子 agent 活动记录里一条工具调用行的展开详情（完整入参 + 结果 + 侧表；与
/// [`chat_tool_detail`] 同一读法，只是通道不同）。
#[tauri::command]
pub async fn agent_execution_tool_detail(
    state: State<'_, AppState>,
    agent_id: String,
    msg_id: i64,
) -> Result<ToolChainDetailDto, String> {
    if !is_valid_agent_id(&agent_id) {
        return Err(format!("非法子 agent id: {agent_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let detail = run_blocking("读取子 agent 工具调用详情", move || {
        session
            .load_tool_chain_detail(rclaw_runtime::SUBAGENT_CHANNEL, &agent_id, msg_id)
            .map_err(|e| e.to_string())
    })
    .await?
    .ok_or_else(|| format!("消息 {msg_id} 不是该子 agent 记录里的工具调用行"))?;
    Ok(tool_chain_detail_dto(msg_id, &detail))
}

/// 向正在运行的子 agent 发消息（详情页输入框）：进入该执行的收件箱，子代理在下一个
/// 安全点（模型推理前后）读入并落活动记录；已结束 / 取消中 / 不在本进程运行的拒绝。
#[tauri::command]
pub async fn agent_execution_send(
    state: State<'_, AppState>,
    agent_id: String,
    text: String,
) -> Result<(), String> {
    if !is_valid_agent_id(&agent_id) {
        return Err(format!("非法子 agent id: {agent_id}"));
    }
    let runtime = state.agent_runtime().ok_or("agent 尚未启动")?;
    runtime.post_execution_message(&agent_id, &text).await
}

/// 取消正在运行的子 agent（详情页取消按钮；与 AgentCancel 工具同一路径）。
#[tauri::command]
pub async fn agent_execution_cancel(
    state: State<'_, AppState>,
    agent_id: String,
) -> Result<(), String> {
    if !is_valid_agent_id(&agent_id) {
        return Err(format!("非法子 agent id: {agent_id}"));
    }
    let runtime = state.agent_runtime().ok_or("agent 尚未启动")?;
    runtime
        .request_execution_cancel(&agent_id, "用户在桌面端取消")
        .await
}

// ---------------------------------------------------------------------------
// 状态面板：上下文窗口占用 + 进程内存
// ---------------------------------------------------------------------------

/// 上下文窗口与内存占用快照（右侧任务面板底部「状态」区轮询）。
#[derive(Debug, Serialize)]
pub struct UsageDto {
    /// 会话历史 token 估算（不含 system prompt / 工具 schema）。
    pub history_used: u64,
    /// 请求压力估算（历史 + system prompt + 动态上下文 + 静态工具面）。与自动压缩触发用
    /// 同一个估算器与同一份工具面，但是纯启发式——没有 turn 内记下的真实 usage 锚点
    /// （见 `rclaw_runtime::ContextUsageSnapshot::request_used`），长会话上可能与 `/context`
    /// 的锚定值有出入。
    pub request_used: u64,
    /// 上下文窗口（token）。
    pub context_length: u64,
    /// 进程常驻内存（字节；无法获取的平台为 0）。
    pub rss_bytes: u64,
}

/// 上下文估算槽位：用一把 Mutex 同时保护忙状态、开始时间、代次与真实在途任务数，
/// 检查/接管/释放在同一临界区完成，避免多个原子量分开更新产生的交错。
struct UsageEstimateSlot {
    busy: bool,
    /// 单调时钟起点：墙钟回拨不会推迟接管。
    started: Option<std::time::Instant>,
    generation: u64,
    /// 真实阻塞任务数（含被接管但尚未结束的旧任务），硬上限 2。
    active_tasks: u32,
}

static USAGE_ESTIMATE_SLOT: std::sync::Mutex<UsageEstimateSlot> =
    std::sync::Mutex::new(UsageEstimateSlot {
        busy: false,
        started: None,
        generation: 0,
        active_tasks: 0,
    });

struct UsageEstimateGuard {
    generation: u64,
}

impl UsageEstimateGuard {
    fn acquire() -> Result<Self, String> {
        let mut slot = match USAGE_ESTIMATE_SLOT.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !slot.busy {
            slot.busy = true;
            slot.started = Some(std::time::Instant::now());
            slot.generation = slot.generation.wrapping_add(1);
            slot.active_tasks = slot.active_tasks.saturating_add(1);
            return Ok(Self {
                generation: slot.generation,
            });
        }
        // 旧任务永久挂起（>30s）时允许接管一次；但真实任务硬上限 2，避免每轮
        // 接管都堆积一个阻塞任务。旧任务结束时按代次判断，不会清掉新槽。
        let hung_too_long = slot
            .started
            .map(|started| started.elapsed() > std::time::Duration::from_secs(30))
            .unwrap_or(false);
        if hung_too_long && slot.active_tasks < 2 {
            slot.started = Some(std::time::Instant::now());
            slot.generation = slot.generation.wrapping_add(1);
            slot.active_tasks = slot.active_tasks.saturating_add(1);
            return Ok(Self {
                generation: slot.generation,
            });
        }
        Err("上下文估算仍在进行，请稍后重试".to_string())
    }
}

impl Drop for UsageEstimateGuard {
    fn drop(&mut self) {
        let mut slot = match USAGE_ESTIMATE_SLOT.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if slot.generation == self.generation {
            slot.busy = false;
        }
        slot.active_tasks = slot.active_tasks.saturating_sub(1);
    }
}

#[tauri::command]
pub async fn usage_snapshot(
    state: State<'_, AppState>,
    chat_id: String,
) -> Result<UsageDto, String> {
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let tools = state.tools().ok_or("agent 尚未启动")?;
    let (memory, opts, channels, web_search) = state.usage_inputs().ok_or("agent 尚未启动")?;
    // 估算会扫技能目录 / 读记忆文件（与 insights 同策略放阻塞线程，不卡 UI 桥）。
    // 有界等待：超时先返回可识别错误，前端保留旧快照并稍后重试；守卫随真实任务
    // 结束才释放，保证同时最多一个在途估算。
    let guard = UsageEstimateGuard::acquire()?;
    let task = tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        rclaw_runtime::estimate_context_usage(
            &session,
            &memory,
            &layout,
            &tools,
            &opts,
            &channels,
            web_search.as_deref(),
            CHANNEL_DESKTOP,
            &chat_id,
        )
    });
    let usage = tokio::time::timeout(std::time::Duration::from_secs(20), task)
        .await
        .map_err(|_| "上下文估算超时，稍后重试".to_string())?
        .map_err(|e| format!("上下文估算任务失败: {e}"))??;
    Ok(UsageDto {
        history_used: usage.history_used,
        request_used: usage.request_used,
        context_length: usage.context_length,
        rss_bytes: process_rss_bytes(),
    })
}

/// 当前进程常驻内存。Windows 用 GetProcessMemoryInfo；Linux 读 /proc/self/statm；
/// 其余平台返回 0（面板显示为不可用）。
pub(crate) fn process_rss_bytes() -> u64 {
    #[cfg(windows)]
    {
        // SAFETY: 全部为无副作用的进程信息查询；GetCurrentProcess 返回伪句柄，无需关闭。
        unsafe {
            use windows_sys::Win32::System::ProcessStatus::{
                GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
            };
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let mut counters = PROCESS_MEMORY_COUNTERS {
                cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                PageFaultCount: 0,
                PeakWorkingSetSize: 0,
                WorkingSetSize: 0,
                QuotaPeakPagedPoolUsage: 0,
                QuotaPagedPoolUsage: 0,
                QuotaPeakNonPagedPoolUsage: 0,
                QuotaNonPagedPoolUsage: 0,
                PagefileUsage: 0,
                PeakPagefileUsage: 0,
            };
            let ok = GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters,
                std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            );
            if ok != 0 {
                counters.WorkingSetSize as u64
            } else {
                0
            }
        }
    }
    // Android 同属 Linux 内核：/proc/self/statm 同样可读（此前缺 android cfg
    // 导致移动端状态块内存恒为 0/「—」）。
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // statm 字段：size resident shared …（页为单位）；取第 2 个 resident。
        std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|text| {
                text.split_whitespace()
                    .nth(1)
                    .and_then(|pages| pages.parse::<u64>().ok())
            })
            .map(|pages| pages * 4096)
            .unwrap_or(0)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    {
        0
    }
}

// ---------------------------------------------------------------------------
// 工具面板：列表 + 使能/禁能（禁用立即拦截执行并移出下一 turn 的工具面）
// ---------------------------------------------------------------------------

/// 工具条目。
#[derive(Debug, Serialize)]
pub struct ToolDto {
    pub name: String,
    pub description: String,
    pub enabled: bool,
}

#[tauri::command]
pub async fn tools_list(state: State<'_, AppState>) -> Result<Vec<ToolDto>, String> {
    let tools = state.tools().ok_or("agent 尚未启动")?;
    Ok(tools
        .schemas()
        .iter()
        .map(|s| ToolDto {
            name: s.name.clone(),
            description: s.description.clone(),
            enabled: tools.is_enabled(&s.name),
        })
        .collect())
}

#[tauri::command]
pub async fn set_tool_enabled(
    state: State<'_, AppState>,
    name: String,
    enabled: bool,
) -> Result<(), String> {
    let tools = state.tools().ok_or("agent 尚未启动")?;
    if !tools.set_enabled(&name, enabled) {
        return Err(format!("未知工具: {name}"));
    }
    // 持久化偏好（跨重启保留）。以注册表当前状态为准，避免并发开关互相覆盖。
    let disabled: Vec<String> = tools
        .schemas()
        .iter()
        .filter(|s| !tools.is_enabled(&s.name))
        .map(|s| s.name.clone())
        .collect();
    agent::write_disabled_tools(&state.home, &disabled)
}

// ---------------------------------------------------------------------------
// 技能面板：列表（含归档态）+ 禁能/启用（复用 skill_manage 的 archive/restore）
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn skills_list(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let tools = state.tools().ok_or("agent 尚未启动")?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let result = tools.execute("skills_list", serde_json::json!({})).await;
    if result.is_error {
        return Err(result.content);
    }
    let mut value: serde_json::Value =
        serde_json::from_str(&result.content).map_err(|e| format!("解析技能清单失败: {e}"))?;
    merge_archived_skills(&mut value, &layout.skills_dir);
    // 从别的设备同步来的技能标上来源设备（docs/multi-device-sync.md §8.4）。没开过同步时
    // 是空的；读不出来不影响清单本身。
    if let Some(engine) = state.sync() {
        let origins = run_blocking("读取技能的同步来源", move || {
            engine.skill_origins().map_err(|e| e.to_string())
        })
        .await;
        match origins {
            Ok(origins) => merge_skill_origins(&mut value, &origins),
            Err(error) => tracing::debug!("读取技能的同步来源失败: {error}"),
        }
    }
    Ok(value)
}

/// 给 `{"skills":[...]}` 清单里从别的设备同步来的技能加上 `sync_origin`（来源设备的名字）。
fn merge_skill_origins(value: &mut serde_json::Value, origins: &[(String, String)]) {
    let Some(arr) = value.get_mut("skills").and_then(|s| s.as_array_mut()) else {
        return;
    };
    for skill in arr {
        let origin = skill
            .get("name")
            .and_then(|name| name.as_str())
            .and_then(|name| origins.iter().find(|(skill, _)| skill == name))
            .map(|(_, device)| device.clone());
        if let (Some(device), Some(entry)) = (origin, skill.as_object_mut()) {
            entry.insert("sync_origin".into(), serde_json::Value::String(device));
        }
    }
}

/// 把 lifecycle 元数据里 state=Archived 的技能合并进 `{"skills":[...]}` 清单。
///
/// 工具面只扫 `skills/` 根（归档即移出扫描范围），不合并的话面板上看不到归档技能、
/// 永远无法再启用（restore 走 lifecycle 的 archive_path 元数据，无需目录在位）。
fn merge_archived_skills(value: &mut serde_json::Value, skills_dir: &std::path::Path) {
    let usage = rclaw_tools::SkillUsageStore::new(skills_dir.to_path_buf());
    let Ok(records) = usage.records() else {
        return;
    };
    let Some(arr) = value.get_mut("skills").and_then(|s| s.as_array_mut()) else {
        return;
    };
    for (name, record) in records {
        if record.state != rclaw_tools::SkillState::Archived {
            continue;
        }
        if arr
            .iter()
            .any(|s| s.get("name").and_then(|n| n.as_str()) == Some(&name))
        {
            continue;
        }
        arr.push(serde_json::json!({
            "name": name,
            "title": name,
            "description": "（已归档，启用后恢复）",
            "path": record.archive_path,
            "owner": record.owner.map(|o| o.to_string()).unwrap_or_else(|| "user".into()),
            "state": record.state.to_string(),
            "pinned": record.pinned,
        }));
    }
}

#[tauri::command]
pub async fn skill_set_enabled(
    state: State<'_, AppState>,
    name: String,
    enabled: bool,
) -> Result<(), String> {
    let tools = state.tools().ok_or("agent 尚未启动")?;
    let input = serde_json::json!({
        "action": if enabled { "restore" } else { "archive" },
        "name": name,
    });
    let result = tools.execute("skill_manage", input).await;
    if result.is_error {
        return Err(result.content);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 自进化面板：开关状态 + 记忆文件 + 技能统计
// ---------------------------------------------------------------------------

/// 自进化信息。
#[derive(Debug, Serialize)]
pub struct EvolutionInfo {
    pub auto_memory: bool,
    pub auto_evolve: bool,
    pub skill_curator: bool,
    pub session_compression: bool,
    /// MEMORY.md 全文（不存在为空串，读取失败为 null）。
    pub memory_md: Option<String>,
    /// USER.md 全文（不存在为空串，读取失败为 null）。
    pub user_md: Option<String>,
    /// 只返回日期和摘要文件名，正文按需读取。目录不可读时不影响其他卡片。
    pub daily_dates: Option<Vec<String>>,
    pub summary_files: Option<Vec<String>>,
    /// 技能库路径。
    pub skills_dir: String,
}

#[tauri::command]
pub async fn evolution_info(state: State<'_, AppState>) -> Result<EvolutionInfo, String> {
    // 开关来自 rclaw.toml（向导显式写值）；记忆文件来自存储布局。只读入口：查看
    // 页面不触发启动迁移写盘。
    let cfg = rclaw_cli::config::Config::load_from_dir_readonly(&state.home)
        .map_err(|e| format!("加载配置失败: {e}"))?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let (memory, ..) = state.usage_inputs().ok_or("agent 尚未启动")?;
    tauri::async_runtime::spawn_blocking(move || EvolutionInfo {
        auto_memory: cfg.agent.auto_memory,
        auto_evolve: cfg.agent.auto_evolve,
        skill_curator: cfg.agent.skill_curator,
        session_compression: cfg.agent.session_compression,
        memory_md: memory.read_document(rclaw_store::MemoryTarget::Memory).ok(),
        user_md: memory.read_document(rclaw_store::MemoryTarget::User).ok(),
        daily_dates: memory
            .daily_files()
            .ok()
            .map(|files| files.into_iter().rev().map(|file| file.date).collect()),
        summary_files: memory.summary_files().ok(),
        skills_dir: layout.skills_dir.to_string_lossy().replace('\\', "/"),
    })
    .await
    .map_err(|e| format!("读取记忆失败: {e}"))
}

#[tauri::command]
pub async fn evolution_memory_save(
    state: State<'_, AppState>,
    target: rclaw_store::MemoryTarget,
    original: String,
    content: String,
) -> Result<(), String> {
    let (memory, ..) = state.usage_inputs().ok_or("agent 尚未启动")?;
    memory
        .edit_document(target, &original, &content)
        .map_err(|e| e.to_string())
}

use rclaw_store::memory::{NoteKind, NoteSnapshot};

#[tauri::command]
pub async fn evolution_note_read(
    state: State<'_, AppState>,
    target: NoteKind,
    name: String,
) -> Result<String, String> {
    let (memory, ..) = state.usage_inputs().ok_or("agent 尚未启动")?;
    match target {
        NoteKind::Daily => memory
            .read_daily(&name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "这一天的笔记已不存在，请刷新列表".into()),
        NoteKind::Summary => memory.read_summary_copy(&name).map_err(|e| e.to_string()),
    }
}

#[tauri::command]
pub async fn evolution_note_save(
    state: State<'_, AppState>,
    target: NoteKind,
    name: String,
    original: Option<String>,
    content: String,
) -> Result<(), String> {
    let (memory, ..) = state.usage_inputs().ok_or("agent 尚未启动")?;
    match target {
        NoteKind::Daily => memory.edit_daily(&name, original.as_deref(), Some(&content)),
        NoteKind::Summary => memory.edit_summary_copy(
            &name,
            original.as_deref().ok_or("请先打开要编辑的摘要副本")?,
            &content,
        ),
    }
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn evolution_note_clear_preview(
    state: State<'_, AppState>,
    target: NoteKind,
) -> Result<Vec<NoteSnapshot>, String> {
    let (memory, ..) = state.usage_inputs().ok_or("agent 尚未启动")?;
    tauri::async_runtime::spawn_blocking(move || memory.note_clear_preview(target))
        .await
        .map_err(|e| format!("读取清理清单失败: {e}"))?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn evolution_note_clear(
    state: State<'_, AppState>,
    target: NoteKind,
    confirmed: Vec<NoteSnapshot>,
) -> Result<(), String> {
    let (memory, ..) = state.usage_inputs().ok_or("agent 尚未启动")?;
    tauri::async_runtime::spawn_blocking(move || memory.clear_note_files(target, &confirmed))
        .await
        .map_err(|e| format!("清理失败: {e}"))?
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// B6 学习洞察：会话 / 工具 / 技能使用聚合 + 最近技能变更（自进化面板卡片）
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn insights(state: State<'_, AppState>) -> Result<crate::insights::InsightsDto, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    // 记忆占用上限必须与 bootstrap 的正式实例同源（rclaw.toml [agent] 限额），
    // 否则用户改过限额后面板百分比与模型侧 [memory usage] 头不一致。
    // 只读入口：查看页面不触发启动迁移写盘。
    let cfg = rclaw_cli::config::Config::load_from_dir_readonly(&state.home)
        .map_err(|e| format!("加载配置失败: {e}"))?;
    let memory = rclaw_store::MemoryStore::new(layout.clone())
        .with_char_limits(cfg.agent.memory_char_limit, cfg.agent.user_char_limit);
    // 全库消息扫描放到阻塞线程池，不卡 async 运行时。
    tauri::async_runtime::spawn_blocking(move || {
        crate::insights::compute(&session, &layout.skills_dir, &memory)
    })
    .await
    .map_err(|e| format!("insights 计算失败: {e}"))
}

// ---------------------------------------------------------------------------
// 配置面板：rclaw.toml 全量项的可视化编辑（文档来自 rclaw.toml.example）
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Serialize)]
pub struct ConfigStateDto {
    /// rclaw.toml 绝对路径。
    pub path: String,
    /// 当前文件原文（只读展示 / 高级编辑参考）。
    pub raw: String,
    /// 读取主配置失败（权限 / 非 UTF-8 等）：没有可信原文，UI 只允许从文件导入。
    pub read_error: Option<String>,
    /// 原文存在但 TOML 解析失败：UI 可编辑原文并「保存并启动」。
    pub parse_error: Option<String>,
    /// 按示例解析的段/键文档模型（含每键当前值）；解析失败时 sections 为空。
    pub doc: rclaw_store::config_doc::ConfigDoc,
}

#[derive(Debug, serde::Deserialize)]
pub struct ConfigEdit {
    /// 点分路径（`agent.max_concurrent_turns` / `llm.providers.zhipu.model`）。
    pub path: String,
    /// bool / int / float / str / str_array。
    pub kind: String,
    /// UI 输入的字符串值（按 kind 解析；str_array 为逗号分隔）。
    pub value: String,
}

pub fn config_state_for(home: &std::path::Path) -> Result<ConfigStateDto, String> {
    let path = home.join("rclaw.toml");
    let doc = rclaw_store::config_doc::parse_example(rclaw_store::config_doc::EXAMPLE);
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        // 文件不存在 = 首次运行：空配置、无错误（向导负责创建）。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Ok(ConfigStateDto {
                path: path.display().to_string(),
                raw: String::new(),
                read_error: Some(format!(
                    "读取 rclaw.toml 失败（{}）：{error}",
                    path.display()
                )),
                parse_error: None,
                doc,
            });
        }
    };
    let mut doc = doc;
    let user: toml_edit::DocumentMut = match raw.parse() {
        Ok(user) => user,
        Err(error) => {
            return Ok(ConfigStateDto {
                path: path.display().to_string(),
                raw,
                read_error: None,
                parse_error: Some(format!(
                    "rclaw.toml 解析失败: {}",
                    toml_error_summary(&error)
                )),
                doc,
            });
        }
    };
    for section in &mut doc.sections {
        for item in &mut section.items {
            item.current = rclaw_store::config_doc::resolve_current_display(&user, &item.path);
        }
    }
    fill_effective_llm_model_default(&user, &mut doc);
    Ok(ConfigStateDto {
        path: path.display().to_string(),
        raw,
        read_error: None,
        parse_error: None,
        doc,
    })
}

/// `[llm].model` 未显式配置时，生效模型 = `[llm].provider` 指向条目的 `model`
/// （Config 的取值顺序：llm.model > provider.model > 内置兜底）。把这个真实生效值
/// 回填为该项的「默认」展示——仍保持「未配置」状态——避免显示示例占位模型
/// （glm-5.3），让用户误以为生效的不是 provider 里的模型。
fn fill_effective_llm_model_default(
    user: &toml_edit::DocumentMut,
    doc: &mut rclaw_store::config_doc::ConfigDoc,
) {
    let Some(provider) = rclaw_store::config_doc::resolve_current_display(user, "llm.provider")
    else {
        return;
    };
    // provider 名作为独立值传入：名称里允许带点，拼进点分路径会读错条目。
    let Some(model) =
        rclaw_store::config_doc::resolve_provider_field_display(user, &provider, "model")
    else {
        return;
    };
    for section in &mut doc.sections {
        for item in &mut section.items {
            if item.path == "llm.model" && item.current.is_none() {
                item.default_raw = format!("\"{model}\"");
            }
        }
    }
}

/// 应用一组面板编辑：注释/键序保真的 toml_edit 手术 → 结构校验 → 原子落盘。
/// 校验失败绝不落盘（改坏配置的尝试在保存前被拦下）。
pub fn config_save_edits(home: &std::path::Path, edits: &[ConfigEdit]) -> Result<(), String> {
    if edits.is_empty() {
        return Ok(());
    }
    let toml_file = rclaw_store::RclawToml::new(home.join("rclaw.toml"));
    let mut parsed = Vec::with_capacity(edits.len());
    for e in edits {
        parsed.push((e.path.clone(), parse_edit_value(&e.kind, &e.value)?));
    }
    // 「关闭思考」必须同一批清空档位：面板只提交改过的字段，把 thinking 改成
    // disabled 时 reasoning_effort 仍在文件里，而两者互斥（启动校验会拒绝）。
    // 本批没有显式改该条目档位时联动清空；显式改了就让校验如实报错。
    let mut clear_efforts = Vec::new();
    for (path, value) in &parsed {
        let Some(provider) = path
            .strip_prefix("llm.providers.")
            .and_then(|rest| rest.strip_suffix(".thinking"))
        else {
            continue;
        };
        if matches!(value, rclaw_store::EditValue::Str(text) if text.trim().eq_ignore_ascii_case("disabled"))
        {
            let effort = format!("llm.providers.{provider}.reasoning_effort");
            if !parsed.iter().any(|(path, _)| path == &effort) {
                clear_efforts.push(effort);
            }
        }
    }
    for effort in clear_efforts {
        parsed.push((effort, rclaw_store::EditValue::Str(String::new())));
    }
    // 同批改名由持久层的 `apply_edits_to_text` / 预览统一处理（非改名编辑先应用、
    // 改名两段式落位），这里保持面板提交顺序即可。
    let touches_web_search = parsed
        .iter()
        .any(|(path, _)| path == "web_search" || path.starts_with("web_search."));
    let touches_llm = parsed
        .iter()
        .any(|(path, _)| path == "llm" || path.starts_with("llm."));
    // 触及 llm / web_search 的保存：编辑先落到**启动迁移后的文本**上。默认 DeepSeek
    // 条目可能还没写进磁盘（上次启动因其余配置非法跳过了写回），面板显示的字段
    // 来自内存注入——直接对原文寻址会找不到条目、整批编辑提交不了。CAS 基线仍用
    // 原文（落到磁盘的最终文本由下方再预演一次生成）。
    // 文件可能尚不存在（首次从面板保存）：基线为 None，落盘走「只在仍不存在时创建」，
    // 与 CAS 同样防并发覆盖。
    let baseline = match std::fs::read_to_string(home.join("rclaw.toml")) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("读取 rclaw.toml 失败（{error}）")),
    };
    let preview = if touches_llm || touches_web_search {
        let base_text = baseline.clone().unwrap_or_default();
        // 只做结构性迁移（补条目/剥离退役节），值派生修复留给编辑后的二次预演：
        // 否则会按旧全局上限把条目级上限写死，盖掉用户本批调低的全局值。
        let prepared_base = rclaw_cli::config::prepare_config_for_editing(&base_text);
        // 面板按示例展示 provider 字段：示例里有、配置里还没有的 provider，本批
        // 编辑引用它时先从示例补出条目，否则寻址失败、整批编辑提交不了。
        let prepared_base = ensure_edited_providers_exist(&prepared_base, &parsed)?;
        rclaw_store::toml_file::RclawToml::apply_edits_to_text(&prepared_base, &parsed)?
    } else {
        rclaw_store::toml_file::RclawToml::apply_edits_to_text(
            baseline.as_deref().unwrap_or(""),
            &parsed,
        )?
    };
    // 最终落盘文本：面板保存 = 一次启动预演。搜索配置的改动按启动迁移生成（归一化、
    // 补默认 DeepSeek 条目、order 与缺失子表配套补齐、修复旧版隐式兜底），落盘的就
    // 是下次启动会看到的样子；其余编辑维持原 preview（与本批无关的既有问题不追咎）。
    let touches_skill_curator = parsed.iter().any(|(path, _)| {
        path == "agent.skill_stale_after_days" || path == "agent.skill_archive_after_days"
    });
    // 触及 llm / web_search 的保存都用启动预演文本：旧版隐式兜底（如 custom 条目
    // 输出上限顶满窗口）会被迁移当场修复——否则预演本可修复的形态会在预检提前拒绝。
    let use_prepared = touches_web_search || touches_llm;
    let (save_text, cfg) = if use_prepared {
        let (prepared, _) = rclaw_cli::config::prepare_config_startup_writes(&preview);
        let cfg = rclaw_cli::config::Config::parse_str(&prepared)
            .map_err(|e| format!("保存被校验拒绝（未写入文件）: {e:#}"))?;
        (prepared, cfg)
    } else {
        (
            preview.clone(),
            rclaw_cli::config::Config::parse_str(&preview)
                .map_err(|e| format!("保存被校验拒绝（未写入文件）: {e:#}"))?,
        )
    };
    // `{e:#}`：anyhow 链式展示——`parse_str` 外层只有「配置解析失败」，真正说明问题的
    // 是里层 toml 错误（如枚举键 `unknown variant …, expected …`），面板要能把它显示出来。
    // 以下校验全部作用于最终落盘文本（prepared 已修复的问题不再拒绝），各项校验只在
    // 本批编辑触及对应配置时触发（与本批无关的既有问题不追咎）。
    validate_provider_names(&cfg, parsed.iter().map(|(p, _)| p.as_str()))?;
    // 与 provider 相关的面板改动也必须能真正启动（非法自定义鉴权头、输出上限顶满
    // 窗口等——后者启动迁移本可修复的形态已经在 prepared 里修好），否则会保存成功、
    // 重启才失败。
    if touches_llm {
        validate_providers_startable(&cfg, "保存被校验拒绝（未写入文件）")?;
        // 启动只构造主 / 评审 provider：备用条目里互斥的 thinking/effort 组合不会
        // 在那一步暴露。本批编辑过这些字段的条目当场校验最终值（含备用条目），
        // 否则会把一份「切过去就启动失败」的配置写进磁盘。
        validate_edited_provider_thinking(&cfg, &parsed)?;
    }
    // 搜索配置的改动要能过启动期那条语义校验（显式 order 覆盖所有已配置子表、无未知
    // 方式），否则保存成功、重启才失败。
    if touches_web_search {
        rclaw_cli::config::check_web_search_for_startup(&save_text)
            .map_err(|e| format!("保存被校验拒绝（未写入文件）: {e:#}"))?;
    }
    // 技能 curator 的两个阈值同理：编辑其一就用启动期同一条先后约束检查落盘配置。
    if touches_skill_curator {
        cfg.check_skill_curator()
            .map_err(|e| format!("保存被校验拒绝（未写入文件）: {e:#}"))?;
    }
    match &baseline {
        Some(baseline) => toml_file.write_text_expecting(&save_text, Some(baseline)),
        None => toml_file.write_text_creating(&save_text),
    }
}

/// 本批编辑引用了尚未存在的 provider：从示例里取该 provider 的条目补进去，让
/// 面板对「示例里有、配置里没有」的 provider 也能直接填写保存（其余字段用示例
/// 默认值）。没有缺失时原样返回。
fn ensure_edited_providers_exist(
    text: &str,
    edits: &[(String, rclaw_store::EditValue)],
) -> Result<String, String> {
    let mut wanted: Vec<&str> = edits
        .iter()
        .filter_map(|(path, _)| {
            let rest = path.strip_prefix("llm.providers.")?;
            let (name, _field) = rest.rsplit_once('.')?;
            (!name.is_empty() && !name.contains('.')).then_some(name)
        })
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.is_empty() {
        return Ok(text.to_string());
    }
    let mut doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| format!("rclaw.toml 解析失败: {}", toml_error_summary(&error)))?;
    let existing: std::collections::HashSet<String> = provider_names_in(&doc).into_iter().collect();
    let missing: Vec<&str> = wanted
        .into_iter()
        .filter(|name| !existing.contains(*name))
        .collect();
    if missing.is_empty() {
        return Ok(text.to_string());
    }
    let example = rclaw_store::config_doc::EXAMPLE
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| format!("内置示例解析失败: {error}"))?;
    for name in missing {
        let Some(table) = example_provider_table(&example, name) else {
            continue;
        };
        insert_provider_table(&mut doc, table)?;
    }
    Ok(doc.to_string())
}

/// 文档里现成的 provider 名字（数组表与内联数组两种形态）。
fn provider_names_in(doc: &toml_edit::DocumentMut) -> Vec<String> {
    let mut names = Vec::new();
    let Some(providers) = doc
        .get("llm")
        .and_then(|llm| llm.as_table_like())
        .and_then(|llm| llm.get("providers"))
    else {
        return names;
    };
    if let Some(tables) = providers.as_array_of_tables() {
        for table in tables.iter() {
            if let Some(name) = table.get("name").and_then(|name| name.as_str()) {
                names.push(name.trim().to_string());
            }
        }
    } else if let Some(array) = providers.as_array() {
        for value in array.iter() {
            if let Some(name) = value
                .as_inline_table()
                .and_then(|table| table.get("name"))
                .and_then(|name| name.as_str())
            {
                names.push(name.trim().to_string());
            }
        }
    }
    names
}

/// 示例里指定名字的 provider 表（克隆一份，供追加）。
fn example_provider_table(
    example: &toml_edit::DocumentMut,
    name: &str,
) -> Option<toml_edit::Table> {
    let tables = example
        .get("llm")?
        .as_table_like()?
        .get("providers")?
        .as_array_of_tables()?;
    tables
        .iter()
        .find(|table| {
            table
                .get("name")
                .and_then(|value| value.as_str())
                .is_some_and(|value| value.trim() == name)
        })
        .cloned()
}

/// 把一张 provider 表追加进文档（常规数组表或内联数组两种形态）。
fn insert_provider_table(
    doc: &mut toml_edit::DocumentMut,
    table: toml_edit::Table,
) -> Result<(), String> {
    if doc.get("llm").is_none() {
        doc.insert("llm", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    match doc.get_mut("llm") {
        Some(toml_edit::Item::Table(llm)) => {
            if !llm.contains_key("providers") {
                llm.insert(
                    "providers",
                    toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()),
                );
            }
            match llm.get_mut("providers") {
                Some(toml_edit::Item::ArrayOfTables(tables)) => {
                    tables.push(table);
                    Ok(())
                }
                Some(toml_edit::Item::Value(toml_edit::Value::Array(array))) => {
                    array.push(toml_edit::Value::InlineTable(table.into_inline_table()));
                    Ok(())
                }
                _ => Err("rclaw.toml 的 [[llm.providers]] 形态无法自动补 provider".to_string()),
            }
        }
        // `llm = { ... }` 内联形态：向内联 providers 数组追加内联表。
        Some(toml_edit::Item::Value(toml_edit::Value::InlineTable(llm))) => {
            let providers = llm
                .entry("providers")
                .or_insert(toml_edit::Value::Array(toml_edit::Array::new()));
            match providers {
                toml_edit::Value::Array(array) => {
                    array.push(toml_edit::Value::InlineTable(table.into_inline_table()));
                    Ok(())
                }
                _ => Err("rclaw.toml 的 llm.providers 不是数组，无法自动补 provider".to_string()),
            }
        }
        _ => Err("rclaw.toml 的 llm 形态无法自动补 provider".to_string()),
    }
}

/// TOML 解析错误摘要：保留位置与消息，去掉含源码行的片段（可能带 key）。
fn toml_error_summary(error: &toml_edit::TomlError) -> String {
    let mut parts = Vec::new();
    for line in error.to_string().lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('|') {
            continue;
        }
        if let Some((before, _)) = trimmed.split_once('|') {
            if before.trim().parse::<usize>().is_ok() {
                continue;
            }
        }
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }
    if parts.is_empty() {
        "语法错误".to_string()
    } else {
        rclaw_cli::config::redact_toml_diagnostic(&parts.join("; "))
    }
}

/// 本批编辑过 `thinking` / `reasoning_effort` 的 provider 条目：最终值不能是
/// `thinking="disabled"` + 非空 `reasoning_effort`（两者互斥，启动期对主 / 评审
/// provider 会拒绝；备用条目也要在保存时就拒绝）。
fn validate_edited_provider_thinking(
    cfg: &rclaw_cli::config::Config,
    edits: &[(String, rclaw_store::EditValue)],
) -> Result<(), String> {
    // 同批改名：其余编辑按旧名字寻址，校验要看改名后的条目。
    let renamed: std::collections::HashMap<&str, &str> = edits
        .iter()
        .filter_map(|(path, value)| {
            let old = path.strip_prefix("llm.providers.")?.strip_suffix(".name")?;
            match value {
                rclaw_store::EditValue::Str(new) => Some((old, new.as_str())),
                _ => None,
            }
        })
        .collect();
    let mut touched: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut global_model_touched = false;
    for (path, _) in edits {
        if path == "llm.model" {
            global_model_touched = true;
            continue;
        }
        let Some((name, field)) = path
            .strip_prefix("llm.providers.")
            .and_then(|rest| rest.rsplit_once('.'))
        else {
            continue;
        };
        // 模型 / 能力族 / 端点 / 名字都会改变思考规则的适用值（glm-5.3-flash 强制
        // 开启、DeepSeek 档位值域按能力族判定、默认模型按条目名回退），本批改到
        // 它们时也要复核该条目。
        if matches!(
            field,
            "thinking" | "reasoning_effort" | "model" | "flavor" | "base_url" | "name"
        ) {
            touched.insert(renamed.get(name).copied().unwrap_or(name));
        }
    }
    if global_model_touched {
        // `[llm].model` 只覆盖选中 provider；非选中条目仅在缺自身 model 时回退
        // 全局 model（旧配置兼容）。编辑全局 model 不该因无关的、启动也不会构造
        // 的备用条目（如旧千问带 thinking）整批保存被拒（2026-12-16 dsh r4 P2）。
        touched.insert(cfg.effective_provider_name().trim());
        for entry in &cfg.llm.providers {
            let has_own_model = entry
                .model
                .as_deref()
                .map(str::trim)
                .is_some_and(|model| !model.is_empty());
            if !has_own_model {
                touched.insert(entry.name.trim());
            }
        }
    }
    // 本批编辑过相关字段的条目：复用构造期的同一组校验（值域、能力族、互斥），
    // 含备用条目——启动只构造主 / 评审 provider，备用条目在这里才暴露。
    for name in touched {
        cfg.validate_provider_thinking(name)
            .map_err(|error| format!("保存被校验拒绝（未写入文件）: {error:#}"))?;
    }
    Ok(())
}

/// `llm.provider` / `llm.review_provider` 指向不存在的 `[[llm.providers]]` 名会让
/// agent 重启即失败——本批改过这两个键、或改过任何 provider 条目的 `name`（改名
/// 同样可能断开引用）时，对预览文本做全量名字一致性校验（不追咎既有配置的历史
/// 问题；`review_provider` 空串 = 未配置，放行）。
fn validate_provider_names<'a>(
    cfg: &rclaw_cli::config::Config,
    edited_paths: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    let edited: std::collections::HashSet<&str> = edited_paths.collect();
    let touches_names = edited
        .iter()
        .any(|p| p.starts_with("llm.providers.") && p.ends_with(".name"));
    if !touches_names && !edited.contains("llm.provider") && !edited.contains("llm.review_provider")
    {
        return Ok(());
    }
    // 名称与有效引用直接取解析后的 Config：与启动校验同一套规则，也天然覆盖
    // `providers = [{…}]` 内联数组/`llm = {…}` 内联表（模板扫描只能看到数组表）。
    let names: Vec<&str> = cfg
        .llm
        .providers
        .iter()
        .map(|provider| provider.name.trim())
        .collect();
    // 空列表由启动收尾注入默认 DeepSeek；引用规则已由
    // `Config::validate_effective_provider` 校验。这里再用空名单比对会把合法的
    // 默认引用误报成「不存在」，交给后续的构造预检报真正原因（缺条目/缺凭据）。
    if names.is_empty() {
        return Ok(());
    }
    // `parse_str` 不会把显式空白的主 provider 归一（只做校验），必须与启动/构造
    // 同一口径取有效值：空白 → 默认 DeepSeek。
    let main = cfg.effective_provider_name();
    if !names.contains(&main) {
        return Err(format!(
            "保存被拒绝（未写入文件）：llm.provider 有效值为 \"{main}\"，不在 llm.providers 的 name 列表（{names:?}）里，保存后 agent 将无法启动"
        ));
    }
    if let Some(value) = cfg.effective_review_provider() {
        if !names.contains(&value) {
            return Err(format!(
                "保存被拒绝（未写入文件）：llm.review_provider = \"{value}\" 不在 llm.providers 的 name 列表（{names:?}）里，保存后 agent 将无法启动"
            ));
        }
    }
    Ok(())
}

fn parse_edit_value(kind: &str, value: &str) -> Result<rclaw_store::EditValue, String> {
    let value = value.trim();
    match kind {
        "bool" => value
            .parse::<bool>()
            .map(rclaw_store::EditValue::Bool)
            .map_err(|_| format!("布尔值只接受 true/false: {value}")),
        "int" => value
            .parse::<i64>()
            .map(rclaw_store::EditValue::Int)
            .map_err(|_| format!("整数解析失败: {value}")),
        "float" => value
            .parse::<f64>()
            .map(rclaw_store::EditValue::Float)
            .map_err(|_| format!("数值解析失败: {value}")),
        "str" => Ok(rclaw_store::EditValue::Str(value.to_string())),
        "str_array" => Ok(rclaw_store::EditValue::StrArray(
            value
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        )),
        other => Err(format!("未知配置值类型: {other}")),
    }
}

#[tauri::command]
pub async fn config_state(state: State<'_, AppState>) -> Result<ConfigStateDto, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || config_state_for(&home))
        .await
        .map_err(|e| format!("读取配置失败: {e}"))?
}

#[tauri::command]
pub async fn config_save(state: State<'_, AppState>, edits: Vec<ConfigEdit>) -> Result<(), String> {
    let home = state.home.clone();
    let touches_sync = edits
        .iter()
        .any(|edit| edit.path == "sync" || edit.path.starts_with("sync."));
    // 整份读改写都要和保存存储设置串行：即便这次只改非同步字段，写回也是按「读到的
    // 旧全文 + 差异」原子替换——读完之后、写回之前另一进程关掉的同步会被这份旧预览
    // 重新打开。
    let lock_home = home.clone();
    let _lock = tauri::async_runtime::spawn_blocking(move || {
        let paths = rclaw_sync::SyncPaths::new(&lock_home);
        rclaw_sync::StorageLock::acquire(&paths)
            .map_err(|error| format!("保存配置失败（取同步存储锁）: {error}"))
    })
    .await
    .map_err(|e| format!("保存配置失败: {e}"))??;
    tauri::async_runtime::spawn_blocking(move || config_save_edits(&home, &edits))
        .await
        .map_err(|e| format!("保存配置失败: {e}"))??;
    // 发布要自己取协议锁（见 apply_config）：先把写盘用的锁放掉。
    drop(_lock);
    // `[sync]` 的改动马上生效（开关、存储、范围……），不用等重启。写盘已成功，
    // 重载失败要如实告知（不能假装整体成功）。
    if touches_sync {
        if let Err(error) = sync::reload_config(&state).await {
            return Err(format!("配置已写入，但同步引擎重载失败：{error}"));
        }
    }
    Ok(())
}

/// 与启动同路径的最终预检：主 provider 与独立评审 provider 都要能本地构造
/// （URL、鉴权头名/值、模型/档位、api_key）。不发请求。
fn validate_providers_startable(
    cfg: &rclaw_cli::config::Config,
    context: &str,
) -> Result<(), String> {
    let main = cfg
        .build_provider_config()
        .map_err(|error| format!("{context}（主 provider 无法启动）: {error:#}"))?;
    rclaw_llm::build_provider(main)
        .map_err(|error| format!("{context}（主 provider 无法构造，检查鉴权头/端点）: {error}"))?;
    if let Some(review) = cfg.effective_review_provider() {
        let review = cfg
            .build_provider_config_for(review)
            .map_err(|error| format!("{context}（review_provider 无法启动）: {error:#}"))?;
        rclaw_llm::build_provider(review).map_err(|error| {
            format!("{context}（review_provider 无法构造，检查鉴权头/端点）: {error}")
        })?;
    }
    Ok(())
}

/// 导入整份 rclaw.toml（GUI「从文件导入」）：解析 + Config 校验 + provider 引用
/// 一致性检查 → 原子替换。校验不过不落盘，现有配置保持不动。
///
/// 导入 = 一次启动预演：先按启动迁移改写（归一化路径字面量、剥离遗留节、补默认
/// DeepSeek 配置、修复旧版 provider 条目的隐式兜底），再用与启动完全相同的校验
/// （解析、收尾校验、web_search 语义校验、provider 可构造）检查改写后的文本，落盘
/// 的也是它——导入成功就不会在下次启动时被配置校验拒绝。
pub fn config_import_raw_for(home: &std::path::Path, content: &str) -> Result<(), String> {
    if content.trim().is_empty() {
        return Err("导入内容为空".into());
    }
    // 启动预演第一步就是归一化（Windows 路径字面量的非法转义会让严格解析失败，
    // 启动却因为先归一化而能加载）——导入必须用同一顺序，否则可启动的配置被
    // 导入拒绝。之后的解析与校验都用预演后的文本。
    let (content, _) = rclaw_cli::config::prepare_config_startup_writes(content);
    content
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("rclaw.toml 解析失败: {}", toml_error_summary(&e)))?;
    let parsed = rclaw_cli::config::Config::from_toml(&content)
        .map_err(|e| format!("导入被校验拒绝（未写入文件）: {e:#}"))?;
    // 与启动同一条 web_search 语义校验（显式 order 覆盖所有已配置子表、无未知方式）：
    // 否则导入会返回「已写入、需重启」，下次启动才报错。
    parsed
        .web_search_runtime_config()
        .map_err(|e| format!("导入被校验拒绝（未写入文件）: web_search 配置非法: {e:#}"))?;
    // 与启动同一路径：主 provider 和评审 provider 都必须能真正构造出来
    // （端点、鉴权头、模型/档位、api_key），避免导入成功、重启失败。
    validate_providers_startable(&parsed, "导入被校验拒绝（未写入文件）")?;
    validate_provider_names(&parsed, ["llm.provider", "llm.review_provider"].into_iter())?;
    rclaw_store::RclawToml::new(home.join("rclaw.toml")).write_text(&content)
}

/// 整份配置导入的回执：区分「写盘成功」与「启动结果」，避免把运行中的 agent
/// 未重载误报成成功，也避免把启动失败混进「校验拒绝」。
#[derive(Debug, serde::Serialize)]
pub struct ConfigImportOutcome {
    /// 配置已原子写入（校验拒绝时命令直接 Err，不会返回本结构）。
    pub written: bool,
    /// 本次真的新装配了 agent（真机首次启动/修复页重试）。
    pub started: bool,
    /// 导入前已有 agent 在运行：本次不会重载它。
    pub already_running: bool,
    /// 需要重启应用/重新打开才能让配置生效（already_running 时为 true）。
    pub restart_required: bool,
    /// 新装配失败的原因（written=true、started=false 时）。
    pub start_error: Option<String>,
    /// `[sync]` 是否已按新配置重载成功（无同步引擎视为成功）。
    pub sync_reloaded: bool,
}

#[tauri::command]
pub async fn config_import_raw(
    app: AppHandle,
    state: State<'_, AppState>,
    content: String,
) -> Result<ConfigImportOutcome, String> {
    let home = state.home.clone();
    // 和保存存储设置走同一把协议锁写 TOML：两次写与各自随后的发布有明确的先后，
    // 不会出现「较早的存储保存回执迟到、把刚导入的设置盖回去」。
    let lock_home = home.clone();
    let _lock = tauri::async_runtime::spawn_blocking(move || {
        let paths = rclaw_sync::SyncPaths::new(&lock_home);
        rclaw_sync::StorageLock::acquire(&paths)
            .map_err(|error| format!("导入配置失败（取同步存储锁）: {error}"))
    })
    .await
    .map_err(|e| format!("导入配置失败: {e}"))??;
    tauri::async_runtime::spawn_blocking(move || config_import_raw_for(&home, &content))
        .await
        .map_err(|e| format!("导入配置失败: {e}"))??;
    // 配置发布要自己取协议锁（见 apply_config）：先把导入用的锁放掉。
    drop(_lock);
    // 已有 agent：不重建（没有安全的进程内 shutdown 生命周期），提示重启。
    let already_running = state
        .agent
        .read()
        .map(|agent| agent.is_some())
        .unwrap_or(true);
    let (started, start_error) = if already_running {
        (false, None)
    } else {
        match agent::start_agent(app, state.home.clone()).await {
            Ok(()) => (true, None),
            Err(error) => (false, Some(error.to_string())),
        }
    };
    // 写入成功后，无论启动成败都把已落盘的 [sync] 交给引擎（失败落日志 + 回执 false）。
    let sync_reloaded = match sync::reload_config(&state).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!("导入配置后同步引擎重载失败: {error}");
            false
        }
    };
    Ok(ConfigImportOutcome {
        written: true,
        started,
        already_running,
        restart_required: already_running,
        start_error,
        sync_reloaded,
    })
}

// ---------------------------------------------------------------------------
// wxbot 联系人查询：配置页「选择群 / 选择联系人」数据源（只读，无副作用）。
//
// 连接参数（api_base / api_token）由前端把表单当前值（草稿 ?? 基线）作为参数传入
// ——查询即用所见连接，无配置写回副作用，也不存在「改了 token 未保存查不到」的
// 陈旧窗口。安全前置（loopback + 非空 token + no_proxy + 禁重定向 + 10s 超时）在
// WxbotApiClient 构造期统一生效，不要求 wxbot 通道在运行。联系人数据不落日志。
// ---------------------------------------------------------------------------

/// 结构化错误（裸字符串会丢错误分类，前端按 code 精确提示）。
#[derive(Debug, serde::Serialize)]
pub struct WxbotContactsError {
    pub code: String,
    pub message: String,
}

impl From<rclaw_channels::wxbot::ContactsError> for WxbotContactsError {
    fn from(e: rclaw_channels::wxbot::ContactsError) -> Self {
        WxbotContactsError {
            code: e.code().to_string(),
            message: e.to_string(),
        }
    }
}

fn wxbot_contacts_client(
    api_base: &str,
    api_token: &str,
) -> Result<rclaw_channels::wxbot::WxbotApiClient, WxbotContactsError> {
    rclaw_channels::wxbot::WxbotApiClient::new(api_base, api_token).map_err(Into::into)
}

#[tauri::command]
pub async fn wxbot_contacts_list(
    state: State<'_, AppState>,
    api_base: String,
    api_token: String,
    kind: String,
) -> Result<Vec<rclaw_channels::wxbot::ContactInfoDto>, WxbotContactsError> {
    // kind 只放行列表接口的合法取值，其余在本地拦下（不给 WCX 发无意义请求）。
    if !matches!(
        kind.as_str(),
        "friends" | "groups" | "official_accounts" | "all"
    ) {
        return Err(WxbotContactsError {
            code: "bad_kind".into(),
            message: format!("不支持的联系人类型：{kind}"),
        });
    }
    let client = wxbot_contacts_client(&api_base, &api_token)?;
    let contacts = client.list_contacts(&kind).await?;
    if let Some(engine) = state.sync() {
        let copy = contacts
            .iter()
            .map(|c| {
                (
                    c.wx_id.clone(),
                    c.nickname.clone(),
                    c.custom_wx_id.clone(),
                    c.remark_name.clone(),
                )
            })
            .collect();
        if let Err(error) = engine.save_contacts(&kind, copy) {
            tracing::warn!("联系人副本更新失败: {error}");
        }
    }
    Ok(contacts)
}

#[tauri::command]
pub async fn wxbot_contacts_lookup(
    api_base: String,
    api_token: String,
    display_name: String,
    group_id: Option<String>,
) -> Result<String, WxbotContactsError> {
    // 按昵称/备注精确反查 wxid；无命中 → code="not_found"，端点缺失 → "unsupported_endpoint"。
    let client = wxbot_contacts_client(&api_base, &api_token)?;
    Ok(client
        .lookup_contact(&display_name, group_id.as_deref())
        .await?)
}

#[tauri::command]
pub async fn wxbot_contacts_self(
    api_base: String,
    api_token: String,
) -> Result<Option<String>, WxbotContactsError> {
    let client = wxbot_contacts_client(&api_base, &api_token)?;
    Ok(client.self_wxid().await?)
}

#[tauri::command]
pub async fn wxbot_contacts_recent(
    state: State<'_, AppState>,
    is_group: bool,
    account: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<rclaw_channels::wxbot::RecentChat>, WxbotContactsError> {
    // 桌面宿主布局：base_dir 固定 home/agent（agent.rs），媒体沙箱 = base/media，
    // 索引库 = media/wxbot/message_index.db。
    let db_path = state
        .home
        .join("agent")
        .join("media")
        .join("wxbot")
        .join("message_index.db");
    tauri::async_runtime::spawn_blocking(move || {
        rclaw_channels::wxbot::list_recent_chats(
            &db_path,
            is_group,
            account.as_deref(),
            limit.unwrap_or(100),
        )
    })
    .await
    .map_err(|e| WxbotContactsError {
        code: "join".into(),
        message: format!("本地查询任务失败：{e}"),
    })?
    .map_err(Into::into)
}

// ---------------------------------------------------------------------------
// 标题栏循环标语：界面偏好（agent/desktop_prefs.json），不写入 rclaw.toml
// ---------------------------------------------------------------------------

/// 标语轮播偏好（标语 + 轮播周期秒数）。
#[derive(Debug, serde::Serialize)]
pub struct SloganPrefsDto {
    pub slogans: Vec<String>,
    pub interval_secs: u64,
}

#[tauri::command]
pub async fn slogans_get(state: State<'_, AppState>) -> Result<SloganPrefsDto, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let prefs = agent::read_slogan_prefs(&home);
        SloganPrefsDto {
            slogans: prefs.slogans,
            interval_secs: prefs.interval_secs,
        }
    })
    .await
    .map_err(|e| format!("读取标语失败: {e}"))
}

#[tauri::command]
pub async fn slogans_set(
    state: State<'_, AppState>,
    slogans: Vec<String>,
    interval_secs: u64,
) -> Result<(), String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        agent::write_slogan_prefs(&home, &slogans, interval_secs)
    })
    .await
    .map_err(|e| format!("保存标语失败: {e}"))?
}

/// 把窗口标题设为当前轮播标语（任务栏 / Alt+Tab 处显示；窗口内顶部是自绘
/// 标题栏，由前端用同一文案渲染）。空标语由前端回退应用名。
#[tauri::command]
pub fn set_window_title(app: AppHandle, title: String) -> Result<(), String> {
    app.get_webview_window(&crate::c2_entry::main_label())
        .ok_or_else(|| "主窗口不存在".to_string())?
        .set_title(&title)
        .map_err(|e| format!("设置标题失败: {e}"))
}

// ---------------------------------------------------------------------------
// 窗口控制与界面主题：自绘标题栏（decorations: false）配套——最小化 / 最大化
// 切换 / 关闭（隐藏到托盘）/ 拖拽移动 / 最大化状态查询；主题为界面偏好
// （agent/desktop_prefs.json），不写入 rclaw.toml。
// ---------------------------------------------------------------------------

/// 取主窗口句柄；缺失时报错文案。
fn main_window(app: &AppHandle) -> Result<tauri::WebviewWindow, String> {
    app.get_webview_window(&crate::c2_entry::main_label())
        .ok_or_else(|| "主窗口不存在".to_string())
}

#[tauri::command]
pub fn window_minimize(app: AppHandle) -> Result<(), String> {
    // Android：无最小化语义（固定全屏），协议保持成功。
    #[cfg(target_os = "android")]
    {
        let _ = &app;
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        main_window(&app)?
            .minimize()
            .map_err(|e| format!("最小化失败: {e}"))
    }
}

/// 切换最大化 / 还原，返回切换后的最大化状态（标题栏按钮图标据此切换）。
#[tauri::command]
pub fn window_toggle_maximize(app: AppHandle) -> Result<bool, String> {
    // Android：固定全屏，恒为最大化状态。
    #[cfg(target_os = "android")]
    {
        let _ = &app;
        Ok(false)
    }
    #[cfg(not(target_os = "android"))]
    {
        let window = main_window(&app)?;
        if window.is_maximized().map_err(|e| e.to_string())? {
            window.unmaximize().map_err(|e| format!("还原失败: {e}"))?;
            Ok(false)
        } else {
            window.maximize().map_err(|e| format!("最大化失败: {e}"))?;
            Ok(true)
        }
    }
}

/// 当前最大化状态（前端在启动与窗口 resize 后查询）。
#[tauri::command]
pub fn window_maximized(app: AppHandle) -> Result<bool, String> {
    // Android：固定全屏。
    #[cfg(target_os = "android")]
    {
        let _ = &app;
        Ok(true)
    }
    #[cfg(not(target_os = "android"))]
    {
        main_window(&app)?.is_maximized().map_err(|e| e.to_string())
    }
}

/// 关闭窗口：走 CloseRequested 管道 = 隐藏到托盘，保持常驻。
#[tauri::command]
pub fn window_close(app: AppHandle) -> Result<(), String> {
    main_window(&app)?
        .close()
        .map_err(|e| format!("关闭失败: {e}"))
}

/// 退出应用（安卓返回键在侧边栏上再按一次时的「退出」语义）：结束 GUI 进程。
/// 注意前台服务是 START_STICKY 且 should_run 仍为 true，系统稍后会以无头方式
/// 拉起常驻运行时（Watchdog/should_run 的设计本意——GUI 退出不等于停 agent）；
/// 要连运行时一起停需先走 ACTION_STOP 清 should_run（目前无 GUI 入口）。
#[tauri::command]
pub fn app_exit(app: AppHandle) -> Result<(), String> {
    #[cfg(not(target_os = "android"))]
    {
        // 无头 Chromium 子进程不随父进程退出：显式回收（正常退出路径；崩溃
        // 场景残留的无头进程由用户手动结束，影响有限）。
        rclaw_tools::cdp_browser::kill_headless_processes();
        app.cleanup_before_exit();
        app.exit(0);
        Ok(())
    }
    #[cfg(target_os = "android")]
    {
        let _ = &app;
        // cleanup_before_exit 在安卓真机会触发原生崩溃（Skipping native
        // crash dialog），进程级直接退出。exit 返回 !，按 Result 收尾。
        std::process::exit(0)
    }
}

/// 标题栏拖拽移动（在 mousedown 里调用，进入系统原生移动循环，贴边分屏照常生效）。
#[tauri::command]
pub fn window_start_drag(app: AppHandle) -> Result<(), String> {
    // Android：系统级全屏窗口，无自由拖拽。
    #[cfg(target_os = "android")]
    {
        let _ = &app;
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        main_window(&app)?
            .start_dragging()
            .map_err(|e| format!("拖拽失败: {e}"))
    }
}

#[tauri::command]
pub async fn theme_get(state: State<'_, AppState>) -> Result<String, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || agent::read_theme(&home))
        .await
        .map_err(|e| format!("读取主题失败: {e}"))
}

#[tauri::command]
pub async fn theme_set(state: State<'_, AppState>, theme: String) -> Result<(), String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || agent::write_theme(&home, &theme))
        .await
        .map_err(|e| format!("保存主题失败: {e}"))?
}

// ---------------------------------------------------------------------------
// 工具权限：模式查询/切换 + 工作区外访问的弹窗应答
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn permission_mode_get(state: State<'_, AppState>) -> Result<String, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || agent::read_permission_mode(&home))
        .await
        .map_err(|e| format!("读取权限模式失败: {e}"))
}

#[tauri::command]
pub async fn permission_mode_set(state: State<'_, AppState>, mode: String) -> Result<(), String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || agent::write_permission_mode(&home, &mode))
        .await
        .map_err(|e| format!("保存权限模式失败: {e}"))?
}

/// 回填一次工作区外访问的授权结果（弹窗的允许/拒绝按钮调用）。
#[tauri::command]
pub fn permission_respond(id: String, allowed: bool) -> Result<(), String> {
    crate::permissions::respond(&id, allowed)
}

// ---------------------------------------------------------------------------
// 文件上传：webview 选择的文件落入 agent 工作区（agent/uploads/）
// ---------------------------------------------------------------------------

/// 单个上传文件的最大字节数（base64 解码后）。覆盖常见文档 / 图片 / 音视频，
/// 同时拦截误选的超大文件把内存打爆。
const UPLOAD_MAX_BYTES: usize = 50 * 1024 * 1024;

/// 上传结果：工作区相对路径（供对话里引用）与绝对路径（前端 title 展示）。
#[derive(Debug, Serialize)]
pub struct UploadDto {
    pub rel_path: String,
    pub abs_path: String,
    pub size: u64,
}

/// 把前端（`<input type="file">` 读取的 base64）上传的文件写入 agent 工作区的
/// `uploads/` 子目录：文件名取 basename 并清洗非法字符，加时间戳 + 随机后缀防
/// 覆盖。返回的相对路径相对 agent 存储根，模型在工作区内可直接 read。
#[tauri::command]
pub async fn upload_file(
    state: State<'_, AppState>,
    name: String,
    data_base64: String,
) -> Result<UploadDto, String> {
    use base64::Engine;
    // 解码前先按 base64 长度预检：装不下目标字节数的 payload 直接拒绝，
    // 避免超大请求白白解码占内存（base64 膨胀率 4/3，留 4 字符 padding 余量）。
    if data_base64.len() > UPLOAD_MAX_BYTES / 3 * 4 + 4 {
        return Err(format!("文件过大（超过 {UPLOAD_MAX_BYTES} 字节上限）"));
    }
    let home = state.home.clone();
    // 解码 + 落盘都是纯阻塞操作，整体放阻塞线程池，不卡 async 运行时。
    tauri::async_runtime::spawn_blocking(move || {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data_base64.as_bytes())
            .map_err(|e| format!("上传数据解码失败: {e}"))?;
        if bytes.len() > UPLOAD_MAX_BYTES {
            return Err(format!(
                "文件过大（{} 字节 > 上限 {UPLOAD_MAX_BYTES}）",
                bytes.len()
            ));
        }
        // 文件名清洗：只保留 basename；ASCII 里的路径分隔符 / Windows 保留字符
        // 替换为下划线，非 ASCII（中文等）原样保留。
        let raw_name = std::path::Path::new(&name)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let safe: String = raw_name
            .chars()
            .map(|c| {
                if c.is_ascii() && !(c.is_ascii_alphanumeric() || "._- ()".contains(c)) {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let safe = safe.trim();
        let safe = if safe.is_empty() { "file" } else { safe };
        let dir = home.join("agent").join("uploads");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建上传目录失败: {e}"))?;
        // 文件名可预测（时间戳 + 随机后缀），工作区里能事先摆一条同名的悬空链接指向外部：
        // 用不跟随链接的 CREATE_NEW 打开，撞上已有条目就换个序号重试，绝不顺着链接写出去。
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let nonce = rand::random::<u16>();
        let path = write_fresh_file(
            &dir,
            "写入上传文件失败",
            |n| {
                if n == 1 {
                    format!("{stamp}-{nonce:04x}_{safe}")
                } else {
                    format!("{stamp}-{nonce:04x}-{n}_{safe}")
                }
            },
            |file| std::io::Write::write_all(file, &bytes),
        )?;
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(UploadDto {
            rel_path: format!("uploads/{file_name}"),
            abs_path: path.to_string_lossy().replace('\\', "/"),
            size: bytes.len() as u64,
        })
    })
    .await
    .map_err(|e| format!("上传任务失败: {e}"))?
}

// ---------------------------------------------------------------------------
// cron（原有）
// ---------------------------------------------------------------------------

/// cron 任务条目（列表展示用）。
#[derive(Debug, Serialize)]
pub struct CronEntryDto {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    /// 调度类型（snake_case，如 every / daily / weekly）。
    pub kind: String,
    /// 人读的调度描述。
    pub schedule: String,
    /// 触发时注入的消息正文。
    pub message: String,
}

#[tauri::command]
pub async fn cron_list(state: State<'_, AppState>) -> Result<Vec<CronEntryDto>, String> {
    let cron = state.cron().ok_or("agent 尚未启动")?;
    Ok(cron
        .list_snapshot()
        .into_iter()
        .map(|job| {
            let (kind, schedule) = describe_cron(&job);
            CronEntryDto {
                id: job.id,
                name: job.name,
                enabled: job.enabled,
                kind,
                schedule,
                message: job.message,
            }
        })
        .collect())
}

#[tauri::command]
pub async fn cron_remove(state: State<'_, AppState>, id: String) -> Result<bool, String> {
    let cron = state.cron().ok_or("agent 尚未启动")?;
    cron.remove(&id).map_err(|e| e.to_string())
}

/// 把 CronJob 的调度字段渲染成（类型名, 人读描述）。
fn describe_cron(job: &rclaw_store::CronJob) -> (String, String) {
    use rclaw_store::CronKind;
    let clock = || job.at_clock.clone().unwrap_or_default();
    let weekday_name = |w: Option<u8>| {
        ["一", "二", "三", "四", "五", "六", "日"][w.unwrap_or(1).clamp(1, 7) as usize - 1]
    };
    match job.kind {
        CronKind::Every => (
            "every".into(),
            format!("每 {} 秒", job.interval_s.unwrap_or(0)),
        ),
        CronKind::At => (
            "at".into(),
            format!("一次性（unix {}）", job.at_epoch.unwrap_or(0)),
        ),
        CronKind::Daily => ("daily".into(), format!("每天 {}", clock())),
        CronKind::Weekly => (
            "weekly".into(),
            format!("每周{} {}", weekday_name(job.weekday), clock()),
        ),
        CronKind::Monthly => (
            "monthly".into(),
            format!("每月 {} 日 {}", job.day_of_month.unwrap_or(1), clock()),
        ),
        CronKind::LunarMonthly => (
            "lunar_monthly".into(),
            format!("农历每月 {} 日 {}", job.day_of_month.unwrap_or(1), clock()),
        ),
        CronKind::Yearly => (
            "yearly".into(),
            format!(
                "每年 {} 月 {} 日 {}",
                job.month.unwrap_or(1),
                job.day.unwrap_or(1),
                clock()
            ),
        ),
        CronKind::LunarYearly => (
            "lunar_yearly".into(),
            format!(
                "农历每年 {} 月 {} 日 {}",
                job.month.unwrap_or(1),
                job.day.unwrap_or(1),
                clock()
            ),
        ),
        CronKind::YearlyRange => (
            "yearly_range".into(),
            format!(
                "每年 {} 月 {} 日至 {} 月 {} 日",
                job.month.unwrap_or(1),
                job.day.unwrap_or(1),
                job.end_month.unwrap_or(1),
                job.end_day.unwrap_or(1)
            ),
        ),
        CronKind::LunarYearlyRange => (
            "lunar_yearly_range".into(),
            format!(
                "农历每年 {} 月 {} 日至 {} 月 {} 日",
                job.month.unwrap_or(1),
                job.day.unwrap_or(1),
                job.end_month.unwrap_or(1),
                job.end_day.unwrap_or(1)
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::merge_archived_skills;

    #[test]
    fn chat_list_recovers_creation_receipts_by_record() {
        let mut created = [(1, "a#1".into()), (2, "b#1".into()), (4, "c#1".into())].into();
        let chat = |id: &str, record_id| super::ChatDto {
            chat_id: id.into(),
            record_id,
            created_by: None,
            title: id.into(),
            archived: false,
            pinned: false,
            updated_at: 0,
        };
        // a 已重建，b 同一行，c 在查询期间创建还不在快照里。
        let mut chats = [chat("a", 3), chat("b", 2)];
        super::attach_creation_receipts(&mut chats, &mut created, Some(2));
        assert_eq!(chats[0].created_by, None);
        assert_eq!(chats[1].created_by.as_deref(), Some("b#1"));
        assert_eq!(created.len(), 1);
        assert_eq!(created[&4], "c#1");
    }

    /// R8-P1-01：project_list 回包字段必须是 camelCase（Tauri 返回值不做参数
    /// 那样的自动转换），前端按 `membershipVersions` 解构。
    #[test]
    fn project_list_dto_serializes_camel_case_membership_versions() {
        let dto = super::ProjectListDto {
            projects: Vec::new(),
            membership_versions: std::iter::once(("c1".to_string(), 3u64)).collect(),
        };
        let value = serde_json::to_value(&dto).unwrap();
        assert!(
            value.get("membershipVersions").is_some(),
            "缺 camelCase 字段：{value}"
        );
        assert!(
            value.get("membership_versions").is_none(),
            "不应出现 snake_case：{value}"
        );
        assert_eq!(value["membershipVersions"]["c1"], 3);
    }

    /// R11-P1-02：命令层不得 trim 后继续绑定——首尾空白（含全角空格）会让
    /// 「末级目录名为空白」的选择扩成父目录、尾空白目录绑到另一个同名目录。
    #[test]
    fn project_dir_validation_rejects_padding() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let text = real.to_string_lossy().to_string();
        assert!(super::validate_project_dir(&text).is_ok());
        assert!(super::validate_project_dir(&format!(" {text}")).is_err());
        assert!(super::validate_project_dir(&format!("{text} ")).is_err());
        assert!(super::validate_project_dir(&format!("{text}\u{3000}")).is_err());
    }

    use rclaw_tools::{SkillOwner, SkillUsageStore};

    fn test_session(dir: &std::path::Path) -> rclaw_store::session::SessionStore {
        rclaw_store::session::SessionStore::new(rclaw_store::fs::Layout::new(dir.join("agent")))
    }

    /// 编辑弹窗成员变更项的 chat_id 白名单校验：非法 id 在命令壳拒绝（DTO 层）。
    #[test]
    fn project_change_rejects_invalid_chat_id() {
        let ok = super::project_change_to_pair(vec![super::ProjectMemberChange {
            chat_id: "chat-1".into(),
            record_id: 7,
        }]);
        assert_eq!(ok.unwrap(), vec![("chat-1".to_string(), 7)]);

        for bad in ["", "bad id", "a/b", "带空格"] {
            let err = super::project_change_to_pair(vec![super::ProjectMemberChange {
                chat_id: bad.to_string(),
                record_id: 1,
            }]);
            assert!(err.is_err(), "应拒绝 {bad:?}");
        }
    }

    fn archived_flag(session: &rclaw_store::session::SessionStore, chat_id: &str) -> Option<bool> {
        session
            .session_summary(super::CHANNEL_DESKTOP, chat_id)
            .unwrap()
            .map(|summary| summary.archived)
    }

    #[test]
    fn set_session_archived_tolerates_missing_session() {
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        // /clear 删除会话后 UI 仍有幽灵条目：归档/恢复都应幂等成功，
        // 让前端刷新列表清掉条目，而不是报「会话不存在」。
        assert!(super::set_session_archived(&session, "main", true).is_ok());
        assert!(super::set_session_archived(&session, "main", false).is_ok());
        assert_eq!(archived_flag(&session, "main"), None, "不应凭空创建会话");
    }

    #[test]
    fn set_session_archived_flags_existing_session() {
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        session
            .append(
                super::CHANNEL_DESKTOP,
                "main",
                &rclaw_core::Message::plain(rclaw_core::Role::User, "hello"),
            )
            .unwrap();

        super::set_session_archived(&session, "main", true).unwrap();
        assert_eq!(archived_flag(&session, "main"), Some(true));
        // 再归档同一会话 → 幂等成功。
        assert!(super::set_session_archived(&session, "main", true).is_ok());
        assert_eq!(archived_flag(&session, "main"), Some(true));

        super::set_session_archived(&session, "main", false).unwrap();
        assert_eq!(archived_flag(&session, "main"), Some(false));
        // 归档不动消息。
        assert_eq!(
            session
                .load_all(super::CHANNEL_DESKTOP, "main")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn chat_export_full_pipeline_maps_and_writes_documents() {
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        const CHAT: &str = "export-me";
        // 一轮带思考/工具调用/媒体 marker 的完整消息序列：导出映射必须产出
        // thinking/status 条目，媒体 marker 原样保留（docx 图片内嵌依赖它）。
        session
            .append(
                super::CHANNEL_DESKTOP,
                CHAT,
                &rclaw_core::Message::plain(rclaw_core::Role::User, "看这张图 media/out/a.png"),
            )
            .unwrap();
        session
            .append(
                super::CHANNEL_DESKTOP,
                CHAT,
                &rclaw_core::Message {
                    id: 0,
                    role: rclaw_core::Role::Assistant,
                    content: vec![
                        rclaw_core::ContentBlock::reasoning("先看图再答"),
                        rclaw_core::ContentBlock::text(
                            "MEDIA_MARKER=[:x-media type=image path=\"media/out/a.png\"]\n图如下",
                        ),
                        rclaw_core::ContentBlock::ToolUse {
                            id: "t1".into(),
                            name: "read".into(),
                            input: serde_json::json!({"path": "media/out/a.png"}),
                        },
                    ],
                    tool_call_id: None,
                    ts: 0,
                },
            )
            .unwrap();

        let msgs = session
            .load_transcript(super::CHANNEL_DESKTOP, CHAT)
            .unwrap();
        // 与 chat_export_full 同参：导出不消费工具调用侧表（空表）。
        let entries = super::history_entries(
            &msgs,
            &super::ToolCallMetas::new(),
            &super::ModelMetas::new(),
        );
        let roles: Vec<&str> = entries.iter().map(|e| e.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "thinking", "assistant", "status"]);
        // status 行文案不依赖 metas。
        assert_eq!(entries[3].content, "🔧 调用工具: read");
        assert!(entries[2].content.contains("MEDIA_MARKER=[:x-media"));

        // 图片落位后渲染 md + docx：产物在 output/exports/，docx 内嵌图片。
        let png = {
            let mut b = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
            b.extend_from_slice(&[0, 0, 0, 13]);
            b.extend_from_slice(b"IHDR");
            b.extend_from_slice(&10u32.to_be_bytes());
            b.extend_from_slice(&20u32.to_be_bytes());
            b
        };
        let img = dir.path().join("agent/media/out/a.png");
        std::fs::create_dir_all(img.parent().unwrap()).unwrap();
        std::fs::write(&img, &png).unwrap();
        let messages: Vec<crate::export::ExportMessage> = entries
            .iter()
            .map(|e| crate::export::ExportMessage {
                role: e.role.clone(),
                content: e.content.clone(),
                ts: e.ts,
                seg_complete: true,
                msg_id: e.id,
                tools: Vec::new(),
                tool_detail_error: None,
            })
            .collect();
        let rel_md = super::write_export_file(dir.path(), "", "md", messages.clone()).unwrap();
        let rel_docx = super::write_export_file(dir.path(), "测试导出", "docx", messages).unwrap();
        // title 空白兜底「会话导出」在 helper 内统一完成（前端传空也安全）。
        assert!(rel_md.contains("会话导出"));
        assert!(rel_md.starts_with("output/exports/") && rel_md.ends_with(".md"));
        assert!(rel_docx.starts_with("output/exports/") && rel_docx.ends_with(".docx"));

        let md = std::fs::read_to_string(dir.path().join("agent").join(&rel_md)).unwrap();
        assert!(md.contains("## 用户"));
        assert!(md.contains("图如下"));
        assert!(!md.contains("MEDIA_MARKER"));
        let docx = std::fs::read(dir.path().join("agent").join(&rel_docx)).unwrap();
        let zip = zip::ZipArchive::new(std::io::Cursor::new(&docx)).unwrap();
        assert!(zip.file_names().any(|n| n == "word/media/image1.png"));
    }

    #[test]
    fn write_export_file_html_renders_document_and_rejects_unknown_fmt() {
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        const CHAT: &str = "export-html";
        session
            .append(
                super::CHANNEL_DESKTOP,
                CHAT,
                &rclaw_core::Message::plain(rclaw_core::Role::User, "第一问 <i>带标签</i>"),
            )
            .unwrap();
        session
            .append(
                super::CHANNEL_DESKTOP,
                CHAT,
                &rclaw_core::Message::plain(rclaw_core::Role::Assistant, "第一答"),
            )
            .unwrap();
        session
            .append(
                super::CHANNEL_DESKTOP,
                CHAT,
                &rclaw_core::Message::plain(rclaw_core::Role::User, "第二问"),
            )
            .unwrap();
        let msgs = session
            .load_transcript(super::CHANNEL_DESKTOP, CHAT)
            .unwrap();
        let entries = super::history_entries(
            &msgs,
            &super::ToolCallMetas::new(),
            &super::ModelMetas::new(),
        );
        let messages: Vec<crate::export::ExportMessage> = entries
            .iter()
            .map(|e| crate::export::ExportMessage {
                role: e.role.clone(),
                content: e.content.clone(),
                ts: e.ts,
                seg_complete: true,
                msg_id: e.id,
                tools: Vec::new(),
                tool_detail_error: None,
            })
            .collect();
        let rel = super::write_export_file(dir.path(), "网页导出", "html", messages).unwrap();
        assert!(rel.starts_with("output/exports/") && rel.ends_with(".html"));
        let html = std::fs::read_to_string(dir.path().join("agent").join(&rel)).unwrap();
        assert!(html.starts_with("<!DOCTYPE html>"));
        // 两轮 → 轮次导航 + 锚点 section。
        assert!(html.contains("href=\"#round-1\"") && html.contains("href=\"#round-2\""));
        // 正文转义：用户消息里的 <i> 不能以原始标签存活。
        assert!(!html.contains("<i>"));
        assert!(html.contains("&lt;i&gt;"));
        // 未知格式在 write_export_file 内部兜底拒绝（命令层白名单之外的防线）。
        let err = super::write_export_file(dir.path(), "x", "pdf", Vec::new()).unwrap_err();
        assert!(err.contains("不支持的导出格式"));
    }

    #[test]
    fn export_message_dto_missing_seg_complete_is_fail_closed() {
        // 省略 seg_complete 的旧调用方按「不完整段」处理（默认 false），
        // 绝不把未知来源的选中子集当成完整段虚报工时。
        let dto: super::ExportMessageDto =
            serde_json::from_str(r#"{"role":"assistant","content":"x","ts":10}"#).unwrap();
        assert!(!dto.seg_complete);
        let dto: super::ExportMessageDto = serde_json::from_str(
            r#"{"role":"assistant","content":"x","ts":10,"seg_complete":true}"#,
        )
        .unwrap();
        assert!(dto.seg_complete);
    }

    #[test]
    fn export_message_dto_msg_id_defaults_to_zero() {
        // 前端必须传 Entry.msgId（落库行 id）；缺省 0 = 未落库，后端不查详情。
        let dto: super::ExportMessageDto =
            serde_json::from_str(r#"{"role":"status","content":"x","ts":1}"#).unwrap();
        assert_eq!(dto.msg_id, 0);
        let dto: super::ExportMessageDto =
            serde_json::from_str(r#"{"role":"status","content":"x","ts":1,"msg_id":9}"#).unwrap();
        assert_eq!(dto.msg_id, 9);
    }

    #[test]
    fn attach_html_tool_details_loads_real_tooluse_row() {
        // 真实落库的 ToolUse 行：attach 按行 id 查到详情并挂载（复用
        // tool_chain_detail_dto 的配对逻辑）。
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        const CHAT: &str = "tool-export";
        session
            .append(
                super::CHANNEL_DESKTOP,
                CHAT,
                &rclaw_core::Message::plain(rclaw_core::Role::User, "跑个命令"),
            )
            .unwrap();
        session
            .append(
                super::CHANNEL_DESKTOP,
                CHAT,
                &rclaw_core::Message {
                    id: 0,
                    role: rclaw_core::Role::Assistant,
                    content: vec![
                        rclaw_core::ContentBlock::ToolUse {
                            id: "t9".into(),
                            name: "read".into(),
                            input: serde_json::json!({"path": "media/a.png"}),
                        },
                        rclaw_core::ContentBlock::ToolUse {
                            id: "t10".into(),
                            name: "shell".into(),
                            input: serde_json::json!({"cmd": "ls"}),
                        },
                    ],
                    tool_call_id: None,
                    ts: 0,
                },
            )
            .unwrap();
        let msgs = session
            .load_transcript(super::CHANNEL_DESKTOP, CHAT)
            .unwrap();
        let mut messages: Vec<crate::export::ExportMessage> = super::history_entries(
            &msgs,
            &super::ToolCallMetas::new(),
            &super::ModelMetas::new(),
        )
        .into_iter()
        .map(|e| crate::export::ExportMessage {
            role: e.role,
            content: e.content,
            ts: e.ts,
            seg_complete: true,
            msg_id: e.id,
            tools: Vec::new(),
            tool_detail_error: None,
        })
        .collect();
        let agent_root = dir.path().join("agent");
        std::fs::create_dir_all(&agent_root).unwrap();
        // 两个调用、预算充足：都完整装载。
        super::attach_html_tool_details(&session, CHAT, &agent_root, &mut messages, 4096);
        let status = messages.iter().find(|m| m.role == "status").unwrap();
        assert!(status.tool_detail_error.is_none());
        assert_eq!(status.tools.len(), 2);
        assert_eq!(status.tools[0].name, "read");
        assert!(status.tools[0].input.contains("media/a.png"));
        assert_eq!(status.tools[1].name, "shell");
        assert!(status.tools.iter().all(|t| !t.content_omitted));
        // fixture 无工具结果侧表 → result None（渲染层显示「无结果记录」）。
        assert!(status.tools[0].result.is_none());
        // 预算注入 1 字节：第一个调用 used > budget_left 走省略分支并归零，
        // 第二个调用在循环开头短路（不再序列化/截断）——两条都 content_omitted。
        super::attach_html_tool_details(&session, CHAT, &agent_root, &mut messages, 1);
        let status = messages.iter().find(|m| m.role == "status").unwrap();
        assert_eq!(status.tools.len(), 2);
        assert!(status
            .tools
            .iter()
            .all(|t| t.content_omitted && t.input.is_empty()));

        // msg_id=0（直播未落库）：拍板降级说明，不查库、不走旧注记。
        let mut live: Vec<crate::export::ExportMessage> = vec![crate::export::ExportMessage {
            role: "status".into(),
            content: "🔧 调用工具: read".into(),
            ts: 0,
            seg_complete: true,
            msg_id: 0,
            tools: Vec::new(),
            tool_detail_error: None,
        }];
        super::attach_html_tool_details(&session, CHAT, &agent_root, &mut live, 4096);
        assert_eq!(
            live[0].tool_detail_error.as_deref(),
            Some("该工具行尚未落库，无法读取完整详情")
        );
        assert!(live[0].tools.is_empty());
    }

    #[test]
    fn attach_html_tool_details_missing_row_notes_not_fail() {
        // Ok(None)（行 id 不存在/非工具行/会话不存在）→ tool_detail_error
        // 说明 + 不整体失败。
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        let agent_root = dir.path().join("agent");
        std::fs::create_dir_all(&agent_root).unwrap();
        let mut messages: Vec<crate::export::ExportMessage> = vec![crate::export::ExportMessage {
            role: "status".into(),
            content: "🔧 调用工具: read".into(),
            ts: 0,
            seg_complete: true,
            msg_id: 999_999,
            tools: Vec::new(),
            tool_detail_error: None,
        }];
        super::attach_html_tool_details(&session, "no-such-chat", &agent_root, &mut messages, 4096);
        assert_eq!(
            messages[0].tool_detail_error.as_deref(),
            Some("未找到工具详情（可能不是工具调用行或已被清理）")
        );
        assert!(messages[0].tools.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn relativize_tool_path_strips_only_component_prefix() {
        let root = std::path::Path::new("E:\\work\\agent");
        assert_eq!(
            super::relativize_tool_path("E:\\work\\agent\\media\\a.png", root, None),
            "media\\a.png"
        );
        // 字符串前缀会误剥 C:\agent2 → C:\agent；Path 组件语义不会。
        assert_eq!(
            super::relativize_tool_path("E:\\work\\agent2\\x.png", root, None),
            "E:\\work\\agent2\\x.png"
        );
        assert_eq!(
            super::relativize_tool_path("D:\\elsewhere\\y.png", root, None),
            "D:\\elsewhere\\y.png"
        );
    }

    #[cfg(unix)]
    #[test]
    fn relativize_tool_path_strips_only_component_prefix_unix() {
        let root = std::path::Path::new("/tmp/work/agent");
        assert_eq!(
            super::relativize_tool_path("/tmp/work/agent/media/a.png", root, None),
            "media/a.png"
        );
        // 字符串前缀会误剥 /tmp/work/agent2；Path 组件语义不会。
        assert_eq!(
            super::relativize_tool_path("/tmp/work/agent2/x.png", root, None),
            "/tmp/work/agent2/x.png"
        );
    }

    #[test]
    fn chat_export_full_transcript_is_not_capped() {
        // 锁定「完整导出不截断」的承诺：200+ 条消息首尾都必须出现在产物里，
        // 防止未来 history_entries 被加行数 cap 时静默漏导出。
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        const CHAT: &str = "long-chat";
        for i in 0..210 {
            session
                .append(
                    super::CHANNEL_DESKTOP,
                    CHAT,
                    &rclaw_core::Message::plain(
                        if i % 2 == 0 {
                            rclaw_core::Role::User
                        } else {
                            rclaw_core::Role::Assistant
                        },
                        format!("消息{i}"),
                    ),
                )
                .unwrap();
        }
        let msgs = session
            .load_transcript(super::CHANNEL_DESKTOP, CHAT)
            .unwrap();
        let entries = super::history_entries(
            &msgs,
            &super::ToolCallMetas::new(),
            &super::ModelMetas::new(),
        );
        assert_eq!(entries.len(), 210);
        let messages: Vec<crate::export::ExportMessage> = entries
            .iter()
            .map(|e| crate::export::ExportMessage {
                role: e.role.clone(),
                content: e.content.clone(),
                ts: e.ts,
                seg_complete: true,
                msg_id: e.id,
                tools: Vec::new(),
                tool_detail_error: None,
            })
            .collect();
        let rel = super::write_export_file(dir.path(), "长会话", "md", messages).unwrap();
        let md = std::fs::read_to_string(dir.path().join("agent").join(&rel)).unwrap();
        assert!(md.contains("消息0"));
        assert!(md.contains("消息209"));
    }

    /// 同步没开时的引擎句柄：`chat_delete` 经它删会话，这时就是普通的本机删除。
    fn idle_sync_engine(
        session: &rclaw_store::session::SessionStore,
        data_root: &std::path::Path,
    ) -> rclaw_sync::SyncEngine {
        rclaw_sync::SyncEngine::new(
            rclaw_sync::SyncDeps {
                sessions: session.clone(),
                data_root: data_root.to_path_buf(),
                memory: rclaw_store::MemoryStore::new(session.layout().clone()),
                gate: std::sync::Arc::new(rclaw_sync::NoGate),
                host: std::sync::Arc::new(rclaw_sync::NoHost),
                cron: None,
                skills: None,
                platform: "test".into(),
                version: "0".into(),
                sessions_supported: true,
                low_memory: false,
                refresh_config: None,
            },
            rclaw_sync::SyncConfig::default(),
        )
    }

    #[test]
    fn factory_reset_only_touches_builtin_memory_and_private_inbox() {
        use rclaw_store::{BotStore, MemoryStore, MemoryTarget};
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        let layout = session.layout();
        let store = BotStore::new(&layout.base);
        store.seed_berkshire_bots().unwrap();
        let mut def = store.get("buffett").unwrap();
        def.title = "自定义名字".into();
        store.save("buffett", def.clone()).unwrap();
        store.save("demo", def).unwrap();
        let registry = rclaw_runtime::BotRegistry::new(
            layout,
            std::sync::Arc::new(|_| None),
            None,
            2200,
            1375,
        );
        let main = MemoryStore::new(layout.clone());
        let target = registry.get("buffett").unwrap();
        let other = registry.get("demo").unwrap();
        let channel = super::CHANNEL_DESKTOP;
        let inbox = rclaw_runtime::bot_inbox_chat_id("buffett");
        let group = rclaw_runtime::group_member_chat_id("abc12345", "buffett");
        for memory in [&main, &target.memory, &other.memory] {
            memory.add_entry(MemoryTarget::Memory, "长期记忆").unwrap();
            memory.add_entry(MemoryTarget::User, "用户画像").unwrap();
            memory.append_today("笔记").unwrap();
        }
        for id in [inbox.as_str(), group.as_str(), "bot-demo", "main"] {
            session
                .append(
                    channel,
                    id,
                    &rclaw_core::Message::plain(rclaw_core::Role::User, "聊天"),
                )
                .unwrap();
            main.write_session_summary(channel, id, "摘要").unwrap();
        }
        session.set_archived(channel, &inbox, true).unwrap();
        target
            .memory
            .write_session_summary(channel, &inbox, "bot摘要")
            .unwrap();
        target
            .memory
            .write_session_summary(channel, &group, "群摘要")
            .unwrap();
        let row = session.session_row_id(channel, &inbox).unwrap().unwrap();
        let reset = |name: &str, id| -> Result<(), String> {
            let _activity = super::prepare_factory_reset(&session, &registry, name, id)?;
            super::reset_builtin_files(&session, &registry, None, name)
        };
        assert!(reset("demo", session.session_row_id(channel, "bot-demo").unwrap()).is_err());
        assert!(reset("buffett", None).is_err());
        assert!(reset("buffett", Some(row + 1)).is_err());
        let review = target.memory_activity.try_read().unwrap();
        registry.reload(None);
        assert!(reset("buffett", Some(row)).is_err());
        drop(review);
        assert_eq!(store.get("buffett").unwrap().title, "自定义名字");
        assert!(!target.memory.daily_files().unwrap().is_empty());
        reset("buffett", Some(row)).unwrap();
        let engine = idle_sync_engine(&session, dir.path());
        assert!(engine.delete_session(channel, &inbox, true).unwrap());
        assert_eq!(registry.get("buffett").unwrap().def.title, "巴菲特");
        assert!(target.memory.daily_files().unwrap().is_empty());
        for kind in [MemoryTarget::Memory, MemoryTarget::User] {
            assert!(target.memory.read_document(kind).unwrap().is_empty());
            assert!(!main.read_document(kind).unwrap().is_empty());
            assert!(!other.memory.read_document(kind).unwrap().is_empty());
        }
        assert!(main
            .read_session_summary(channel, &inbox)
            .unwrap()
            .is_empty());
        assert!(target
            .memory
            .read_session_summary(channel, &inbox)
            .unwrap()
            .is_empty());
        assert!(target
            .memory
            .read_session_summary(channel, &group)
            .unwrap()
            .contains("群摘要"));
        assert!(session.session_row_id(channel, &inbox).unwrap().is_none());
        for id in [group.as_str(), "bot-demo", "main"] {
            assert!(session.session_row_id(channel, id).unwrap().is_some());
            assert!(main
                .read_session_summary(channel, id)
                .unwrap()
                .contains("摘要"));
        }
        reset("buffett", None).unwrap();
    }

    #[test]
    fn factory_reset_preflight_rejects_bad_paths_before_touching_anything() {
        use rclaw_store::{BotStore, MemoryTarget};
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        let layout = session.layout();
        let store = BotStore::new(&layout.base);
        store.seed_berkshire_bots().unwrap();
        let mut def = store.get("buffett").unwrap();
        def.title = "自定义名字".into();
        store.save("buffett", def).unwrap();
        let registry = rclaw_runtime::BotRegistry::new(
            layout,
            std::sync::Arc::new(|_| None),
            None,
            2200,
            1375,
        );
        let target = registry.get("buffett").unwrap();
        target
            .memory
            .add_entry(MemoryTarget::Memory, "原有记忆")
            .unwrap();
        // 主控摘要目录被普通文件占住：预检必须在任何写/删前失败。
        if layout.session_summary_dir.is_dir() {
            std::fs::remove_dir(&layout.session_summary_dir).unwrap();
        }
        std::fs::create_dir_all(layout.session_summary_dir.parent().unwrap()).unwrap();
        std::fs::write(&layout.session_summary_dir, "坏").unwrap();
        let err = super::prepare_factory_reset(&session, &registry, "buffett", None).unwrap_err();
        assert!(err.contains("类型不正确"), "{err}");
        assert_eq!(store.get("buffett").unwrap().title, "自定义名字");
        assert_eq!(
            target.memory.list_entries(MemoryTarget::Memory).unwrap(),
            ["原有记忆"]
        );
        // 恢复正常目录后预检通过。
        std::fs::remove_file(&layout.session_summary_dir).unwrap();
        std::fs::create_dir_all(&layout.session_summary_dir).unwrap();
        let guard = super::prepare_factory_reset(&session, &registry, "buffett", None).unwrap();
        drop(guard);
    }

    #[test]
    fn bot_memory_change_matches_frontend_json() {
        let cases = [
            r#"{"action":"add","target":"memory","content":"喜欢中文"}"#,
            r#"{"action":"replace","target":"user","original":"旧","content":"新"}"#,
            r#"{"action":"remove","target":"memory","original":"旧"}"#,
            r#"{"action":"save_daily","date":"2026-12-15","original":null,"content":"今天"}"#,
            r#"{"action":"save_daily","date":"2026-12-15","original":"旧\n","content":"新"}"#,
            r#"{"action":"remove_daily","date":"2026-12-15","original":"旧\n"}"#,
            r#"{"action":"reset"}"#,
        ];
        for raw in cases {
            let change: super::BotMemoryChange =
                serde_json::from_str(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
            let _ = change;
        }
        assert!(serde_json::from_str::<super::BotMemoryChange>(
            r#"{"action":"add","target":"daily","content":"x"}"#
        )
        .is_err());
    }

    #[test]
    fn deleting_through_the_sync_handle_removes_active_and_archived_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        for chat_id in ["main", "old"] {
            session
                .append(
                    super::CHANNEL_DESKTOP,
                    chat_id,
                    &rclaw_core::Message::plain(rclaw_core::Role::User, "hello"),
                )
                .unwrap();
        }
        session
            .set_archived(super::CHANNEL_DESKTOP, "old", true)
            .unwrap();
        session
            .set_session_title(super::CHANNEL_DESKTOP, "main", "自定义标题")
            .unwrap();
        let engine = idle_sync_engine(&session, dir.path());

        // 活动与归档会话都能删（「删除」与「彻底删除」在同步没开时没有区别）。
        assert!(engine
            .delete_session(super::CHANNEL_DESKTOP, "main", false)
            .unwrap());
        assert!(engine
            .delete_session(super::CHANNEL_DESKTOP, "old", true)
            .unwrap());
        assert_eq!(archived_flag(&session, "main"), None);
        assert_eq!(archived_flag(&session, "old"), None);
        // 自定义标题随会话清掉；再删幂等成功（会话已不在）。
        assert!(session
            .session_titles(super::CHANNEL_DESKTOP)
            .unwrap()
            .is_empty());
        assert!(!engine
            .delete_session(super::CHANNEL_DESKTOP, "main", false)
            .unwrap());
        // 同步没开：没有同步目录，库里也没有建同步表。
        assert!(!dir.path().join("sync").exists());
        assert!(!session
            .db()
            .with(rclaw_store::sync_db::sync_tables_exist)
            .unwrap());
    }

    #[test]
    fn extract_title_skips_compaction_summary_and_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let session = test_session(dir.path());
        assert_eq!(super::extract_title(&session, "none"), "");
        let long = "标题".repeat(50);
        for text in [
            "[CONTEXT COMPACTION — REFERENCE ONLY] summary",
            long.as_str(),
        ] {
            session
                .append(
                    super::CHANNEL_DESKTOP,
                    "main",
                    &rclaw_core::Message::plain(rclaw_core::Role::User, text),
                )
                .unwrap();
        }
        let title = super::extract_title(&session, "main");
        assert_eq!(title.chars().count(), 60);
        assert!(title.starts_with("标题"));
    }

    #[test]
    fn resolve_workspace_entry_accepts_real_and_rejects_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("agent");
        std::fs::create_dir_all(root.join("media")).unwrap();
        std::fs::write(root.join("media/a.txt"), b"x").unwrap();
        // 命中真实文件：canonical 与 base 同源（copy/delete/rename 共用此校验）。
        let (base, canon) = super::resolve_workspace_entry(&root, "media/a.txt").unwrap();
        assert!(canon.starts_with(&base));
        // 叶子就是条目本身（父目录 canonical + 原名），供 delete/rename 直接操作。
        assert_eq!(canon, base.join("media").join("a.txt"));
        // 穿越 / 反斜杠 / 绝对路径 / 空路径 / `.` / 空分量 / 不存在一律拒绝。
        for bad in [
            "../a.txt",
            "a\\b",
            "/etc/passwd",
            "",
            ".",
            "media/",
            "media//a.txt",
            "nope.txt",
        ] {
            assert!(
                super::resolve_workspace_entry(&root, bad).is_err(),
                "{bad:?}"
            );
        }
        #[cfg(windows)]
        for bad in ["C:evil", "media/a.txt:ads", "media/a.txt.", "media /a.txt"] {
            assert!(
                super::resolve_workspace_entry(&root, bad).is_err(),
                "{bad:?}"
            );
        }
        #[cfg(unix)]
        {
            // 叶子链接不跟随：返回的是链接自身，删除 / 重命名作用在链接上。
            std::os::unix::fs::symlink(root.join("media/a.txt"), root.join("media/link")).unwrap();
            let (base, entry) = super::resolve_workspace_entry(&root, "media/link").unwrap();
            assert_eq!(entry, base.join("media").join("link"));
            assert!(std::fs::symlink_metadata(&entry)
                .unwrap()
                .file_type()
                .is_symlink());
            // 复制要读内容：跟随后仍在工作区内的普通文件才放行。
            assert_eq!(
                super::resolve_workspace_file_content(&base, &base, &entry).unwrap(),
                base.join("media").join("a.txt")
            );
            // 指向工作区外 / 指向运行时数据库的链接：条目可删可改名，但内容不可复制。
            std::os::unix::fs::symlink("/etc/passwd", root.join("media/escape")).unwrap();
            let (base, entry) = super::resolve_workspace_entry(&root, "media/escape").unwrap();
            assert!(super::resolve_workspace_file_content(&base, &base, &entry).is_err());
            std::fs::write(root.join("state.sqlite"), b"db").unwrap();
            std::os::unix::fs::symlink(root.join("state.sqlite"), root.join("media/dblink"))
                .unwrap();
            let (base, entry) = super::resolve_workspace_entry(&root, "media/dblink").unwrap();
            assert_eq!(
                super::resolve_workspace_file_content(&base, &base, &entry).unwrap_err(),
                super::STATE_DB_PROTECTED
            );
            // 数据库本体也不可复制。
            let (base, entry) = super::resolve_workspace_entry(&root, "state.sqlite").unwrap();
            assert_eq!(
                super::resolve_workspace_file_content(&base, &base, &entry).unwrap_err(),
                super::STATE_DB_PROTECTED
            );
        }
    }

    #[test]
    fn agent_and_upload_paths_resolve_inside_uploads_only() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let root = home.join("agent");
        std::fs::create_dir_all(root.join("uploads").join("sub")).unwrap();
        std::fs::write(root.join("uploads/photo.jpg"), b"jpg").unwrap();
        std::fs::write(root.join("uploads/sub/clip.mp4"), b"mp4").unwrap();
        std::fs::write(root.join("notes.md"), b"n").unwrap();
        std::fs::write(root.join("state.sqlite"), b"db").unwrap();
        let canonical_root = root.canonicalize().unwrap();
        // 只读解析：工作区内任意已存在文件；数据库 / 越区 / 不存在 / 非法拼写拒绝。
        assert_eq!(
            super::resolve_agent_path(home, "notes.md").unwrap(),
            canonical_root.join("notes.md")
        );
        assert_eq!(
            super::resolve_agent_path(home, "uploads/sub/clip.mp4").unwrap(),
            canonical_root.join("uploads").join("sub").join("clip.mp4")
        );
        assert_eq!(
            super::resolve_agent_path(home, "state.sqlite").unwrap_err(),
            super::STATE_DB_PROTECTED
        );
        for bad in [
            "../agent/notes.md",
            "uploads/../../x",
            "/etc/passwd",
            "missing.md",
            "",
            "a\\b",
        ] {
            assert!(super::resolve_agent_path(home, bad).is_err(), "{bad:?}");
        }
        // 采集产物入口：必须落在 uploads/ 之内；uploads 本身、工作区别处、数据库都不行。
        assert_eq!(
            super::resolve_upload_path(home, "uploads/photo.jpg").unwrap(),
            canonical_root.join("uploads").join("photo.jpg")
        );
        for bad in [
            "uploads",
            "uploads/",
            "notes.md",
            "state.sqlite",
            "uploads/../notes.md",
            "uploads/nope.jpg",
        ] {
            assert!(super::resolve_upload_path(home, bad).is_err(), "{bad:?}");
        }
        #[cfg(unix)]
        {
            // uploads/ 里指向数据库 / 工作区外的链接：按真实落点判，一律拒绝；指向 uploads/
            // 内文件的链接放行（落点仍在 uploads/ 内）。
            std::os::unix::fs::symlink(root.join("state.sqlite"), root.join("uploads/dblink"))
                .unwrap();
            std::os::unix::fs::symlink("/etc/passwd", root.join("uploads/escape")).unwrap();
            std::os::unix::fs::symlink(root.join("notes.md"), root.join("uploads/outside"))
                .unwrap();
            std::os::unix::fs::symlink(root.join("uploads/photo.jpg"), root.join("uploads/inside"))
                .unwrap();
            assert_eq!(
                super::resolve_upload_path(home, "uploads/dblink").unwrap_err(),
                super::STATE_DB_PROTECTED
            );
            assert!(super::resolve_upload_path(home, "uploads/escape").is_err());
            assert!(super::resolve_upload_path(home, "uploads/outside").is_err());
            assert_eq!(
                super::resolve_upload_path(home, "uploads/inside").unwrap(),
                canonical_root.join("uploads").join("photo.jpg")
            );
        }
    }

    #[test]
    fn workspace_rel_paths_are_plain_segments() {
        for ok in [
            "a.md",
            "dir/sub/x.txt",
            "名字.md",
            "a..b.md",
            "state.sqlite",
        ] {
            assert!(super::validate_workspace_rel_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "../x",
            "a/../b",
            "a/./b/..",
            "/abs",
            "a\\b",
            "a//b",
            "a/",
            "tab\tx",
            "\\\\?\\C:\\x",
        ] {
            assert!(super::validate_workspace_rel_path(bad).is_err(), "{bad:?}");
        }
        #[cfg(windows)]
        for bad in [
            "C:evil", "a:b", "a/b.", "a /b", "a<b", "a|b", "a?b", "a*b", "a\"b",
        ] {
            assert!(super::validate_workspace_rel_path(bad).is_err(), "{bad:?}");
        }
        // Windows DOS 设备名：分量主干（第一个点之前）命中即拒，不分大小写；类 Unix 是普通名。
        #[cfg(windows)]
        {
            for bad in [
                "con",
                "CON",
                "nul.md",
                "dir/Com1/x.txt",
                "lpt9.log",
                "aux.tar.gz",
                "prn",
                "COM¹.md",
                "dir/lpt³/x.txt",
            ] {
                assert!(super::validate_workspace_rel_path(bad).is_err(), "{bad:?}");
            }
            // 上标数字 ¹²³ 也是设备名尾字符（按字符数而非字节数判断）。
            for bad in [
                "con",
                "CON",
                "nul.md",
                "Com1",
                "lpt9.log",
                "aux.tar.gz",
                "prn",
                "COM¹",
                "com²",
                "LPT³.txt",
            ] {
                assert!(super::validate_entry_name(bad).is_err(), "{bad:?}");
            }
            for ok in [
                "console.md",
                "com10.txt",
                "com0",
                "nulls",
                "lpt",
                "aux-notes.md",
                "prnt",
                "com⁴",
                "lpt¹x",
            ] {
                assert!(super::validate_workspace_rel_path(ok).is_ok(), "{ok}");
                assert!(super::validate_entry_name(ok).is_ok(), "{ok}");
            }
        }
        #[cfg(not(windows))]
        for ok in ["con", "nul.md", "dir/Com1/x.txt"] {
            assert!(super::validate_workspace_rel_path(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn state_db_names_and_entries_are_recognized_case_insensitively() {
        for name in [
            "state.sqlite",
            "STATE.SQLITE",
            "State.SQLite-wal",
            "state.sqlite-shm",
            "state.sqlite-journal",
        ] {
            assert!(super::is_state_db_name(name), "{name}");
        }
        // Unicode 大小写折叠后同形（长 s `ſ` 的大写是 `S`）：大小写不敏感的文件系统把它们
        // 当同一个名字，`eq_ignore_ascii_case` 看不见。
        for name in ["ſtate.sqlite", "ſtate.ſqlite-wal", "STATE.SQLITE-JOURNAL"] {
            assert!(super::is_state_db_name(name), "{name}");
        }
        for name in [
            "state.sqlite-backup",
            "state.sqlite2",
            "my-state.sqlite",
            "rclaw.toml",
            "",
        ] {
            assert!(!super::is_state_db_name(name), "{name}");
        }
        // Win32 会静默剥掉尾随点 / 空格：落盘名就是保留名。
        #[cfg(windows)]
        for name in [
            "state.sqlite-journal.",
            "state.sqlite ",
            "state.sqlite-wal..",
        ] {
            assert!(super::is_state_db_name(name), "{name:?}");
        }
        #[cfg(not(windows))]
        assert!(!super::is_state_db_name("state.sqlite-journal."));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("agent");
        std::fs::create_dir_all(root.join("backups")).unwrap();
        let base = root.canonicalize().unwrap();
        // 只有根下直接子项算；子目录里的同名文件、根本身都不算。
        assert!(super::is_state_db_entry(&base, &base.join("state.sqlite")));
        assert!(super::is_state_db_entry(
            &base,
            &base.join("STATE.SQLITE-WAL")
        ));
        assert!(!super::is_state_db_entry(
            &base,
            &base.join("backups").join("state.sqlite")
        ));
        assert!(!super::is_state_db_entry(&base, &base));
        assert!(!super::is_state_db_entry(&base, &base.join("notes.md")));
    }

    #[test]
    fn copy_workspace_file_never_follows_a_planted_destination_link() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let root = home.join("agent");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/notes.md"), b"hello").unwrap();
        std::fs::write(root.join("state.sqlite"), b"db").unwrap();

        // 普通复制：同目录「-副本」命名，冲突递增。
        assert_eq!(
            super::copy_workspace_file(&home, "docs/notes.md").unwrap(),
            "docs/notes-副本.md"
        );
        assert_eq!(
            std::fs::read(root.join("docs/notes-副本.md")).unwrap(),
            b"hello"
        );
        assert_eq!(
            super::copy_workspace_file(&home, "docs/notes.md").unwrap(),
            "docs/notes-副本2.md"
        );
        // 运行时数据库不可复制。
        assert_eq!(
            super::copy_workspace_file(&home, "state.sqlite").unwrap_err(),
            super::STATE_DB_PROTECTED
        );
        assert!(!root.join("state-副本.sqlite").exists());

        #[cfg(unix)]
        {
            // 事先摆好的悬空链接 `plan-副本.md -> <工作区外>`：exists() 看它是空位，fs::copy
            // 会顺着链接把内容写到工作区外；现在它算「已占用」，副本落到下一个候选名，
            // 链接目标不被创建。
            std::fs::write(root.join("docs/plan.md"), b"plan").unwrap();
            let outside = dir.path().join("outside.md");
            std::os::unix::fs::symlink(&outside, root.join("docs/plan-副本.md")).unwrap();
            assert_eq!(
                super::copy_workspace_file(&home, "docs/plan.md").unwrap(),
                "docs/plan-副本2.md"
            );
            assert!(!outside.exists(), "不得顺着悬空链接在工作区外创建文件");
            assert!(std::fs::symlink_metadata(root.join("docs/plan-副本.md"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                std::fs::read(root.join("docs/plan-副本2.md")).unwrap(),
                b"plan"
            );
            // 指向库文件的链接：内容不可复制。
            std::os::unix::fs::symlink(root.join("state.sqlite"), root.join("docs/dblink.md"))
                .unwrap();
            assert_eq!(
                super::copy_workspace_file(&home, "docs/dblink.md").unwrap_err(),
                super::STATE_DB_PROTECTED
            );
        }
    }

    /// 覆盖写的打开路径：悬空链接在打开处就失败，链接目标【不被创建】（`O_CREAT` 单独
    /// 会先把它建出来）；普通文件正常打开，`create_new` 撞上已有链接报 AlreadyExists。
    #[cfg(unix)]
    #[test]
    fn open_for_write_nofollow_never_creates_a_dangling_link_target() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(super::open_for_write_nofollow(&link, false).is_err());
        assert!(!outside.exists(), "不得顺着悬空链接创建目标文件");
        assert_eq!(
            super::open_for_write_nofollow(&link, true)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(!outside.exists());
        // 指向已有文件的链接同样拒绝，目标内容不动。
        let real = dir.path().join("real.txt");
        std::fs::write(&real, b"keep").unwrap();
        let link2 = dir.path().join("link2.txt");
        std::os::unix::fs::symlink(&real, &link2).unwrap();
        assert!(super::open_for_write_nofollow(&link2, false).is_err());
        assert_eq!(std::fs::read(&real).unwrap(), b"keep");
        // 普通文件：覆盖写与新建都正常。
        let mut file = super::open_for_write_nofollow(&real, false).unwrap();
        file.set_len(0).unwrap();
        std::io::Write::write_all(&mut file, b"new").unwrap();
        drop(file);
        assert_eq!(std::fs::read(&real).unwrap(), b"new");
        let fresh = dir.path().join("fresh.txt");
        drop(super::open_for_write_nofollow(&fresh, true).unwrap());
        assert!(fresh.is_file());
    }

    #[test]
    fn delete_workspace_entry_can_remove_stray_reserved_directory_but_not_the_db() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let root = home.join("agent");
        std::fs::create_dir_all(root.join("state.sqlite-journal").join("sub")).unwrap();
        std::fs::write(root.join("state.sqlite-journal/sub/x.txt"), b"x").unwrap();
        std::fs::write(root.join("state.sqlite"), b"db").unwrap();
        std::fs::write(root.join("note.md"), b"note").unwrap();

        // 库文件本身拒绝；叫保留名的【真实目录】可删（它只会让 SQLite 开不了库）。
        assert_eq!(
            super::delete_workspace_entry(&home, "state.sqlite").unwrap_err(),
            super::STATE_DB_PROTECTED
        );
        super::delete_workspace_entry(&home, "state.sqlite-journal").unwrap();
        assert!(!root.join("state.sqlite-journal").exists());
        assert_eq!(std::fs::read(root.join("state.sqlite")).unwrap(), b"db");
        // 普通条目照删；根本身 / 非法路径拒绝。
        super::delete_workspace_entry(&home, "note.md").unwrap();
        assert!(!root.join("note.md").exists());
        assert!(super::delete_workspace_entry(&home, "").is_err());
        assert!(super::delete_workspace_entry(&home, "../agent").is_err());

        #[cfg(unix)]
        {
            // 叫保留名的链接不是真实目录：仍拒绝。普通目录链接删的是链接本身。
            std::os::unix::fs::symlink(root.join("state.sqlite"), root.join("state.sqlite-wal"))
                .unwrap();
            assert_eq!(
                super::delete_workspace_entry(&home, "state.sqlite-wal").unwrap_err(),
                super::STATE_DB_PROTECTED
            );
            std::fs::create_dir_all(root.join("docs")).unwrap();
            std::fs::write(root.join("docs/keep.md"), b"keep").unwrap();
            std::os::unix::fs::symlink(root.join("docs"), root.join("docs-link")).unwrap();
            super::delete_workspace_entry(&home, "docs-link").unwrap();
            assert!(std::fs::symlink_metadata(root.join("docs-link")).is_err());
            assert_eq!(std::fs::read(root.join("docs/keep.md")).unwrap(), b"keep");
        }
    }

    #[test]
    fn rename_workspace_entry_guards_db_and_renames_leaf_only() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let root = home.join("agent");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/a.md"), b"a").unwrap();
        std::fs::write(root.join("b.md"), b"b").unwrap();
        std::fs::write(root.join("state.sqlite"), b"db").unwrap();

        // 普通改名；目标已存在 / 非法名 / 根 / 不存在的条目拒绝。
        super::rename_workspace_entry(&home, "docs/a.md", " a2.md ").unwrap();
        assert_eq!(std::fs::read(root.join("docs/a2.md")).unwrap(), b"a");
        std::fs::write(root.join("docs/taken.md"), b"t").unwrap();
        assert!(super::rename_workspace_entry(&home, "docs/a2.md", "taken.md").is_err());
        assert!(super::rename_workspace_entry(&home, "docs/a2.md", "x/y.md").is_err());
        assert!(super::rename_workspace_entry(&home, "", "x.md").is_err());
        assert!(super::rename_workspace_entry(&home, "nope.md", "x.md").is_err());
        // 库文件不能被改名；根下别的文件也不能改成保留名（伴生名此刻不存在同样拦）。
        assert_eq!(
            super::rename_workspace_entry(&home, "state.sqlite", "backup.sqlite").unwrap_err(),
            super::STATE_DB_PROTECTED
        );
        for reserved in ["state.sqlite-wal", "STATE.SQLITE-JOURNAL"] {
            assert_eq!(
                super::rename_workspace_entry(&home, "b.md", reserved).unwrap_err(),
                super::STATE_DB_PROTECTED,
                "{reserved}"
            );
        }
        // 子目录里叫保留名无妨。
        super::rename_workspace_entry(&home, "docs/taken.md", "state.sqlite-wal").unwrap();
        assert!(root.join("docs/state.sqlite-wal").exists());
        assert_eq!(std::fs::read(root.join("state.sqlite")).unwrap(), b"db");
        // 根下叫保留名的【真实目录】与 delete 同口径可改名（它不是库文件，改走名字同样
        // 能让 SQLite 重新打开库）。
        std::fs::create_dir(root.join("state.sqlite-journal")).unwrap();
        super::rename_workspace_entry(&home, "state.sqlite-journal", "stray-dir").unwrap();
        assert!(root.join("stray-dir").is_dir());
        assert!(!root.join("state.sqlite-journal").exists());

        #[cfg(unix)]
        {
            // 链接改名改的是链接本身；指向库文件的链接与库同口径拒绝。
            std::os::unix::fs::symlink(root.join("docs"), root.join("docs-link")).unwrap();
            super::rename_workspace_entry(&home, "docs-link", "docs-link2").unwrap();
            assert!(std::fs::symlink_metadata(root.join("docs-link2"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(root.join("docs/a2.md").exists());
            // 悬空链接也占着名字：不能被 rename 静默换掉。
            std::os::unix::fs::symlink(root.join("missing"), root.join("dangling")).unwrap();
            assert!(super::rename_workspace_entry(&home, "b.md", "dangling").is_err());
            assert!(std::fs::symlink_metadata(root.join("dangling"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read(root.join("b.md")).unwrap(), b"b");
            std::os::unix::fs::symlink(root.join("state.sqlite"), root.join("dblink")).unwrap();
            assert_eq!(
                super::rename_workspace_entry(&home, "dblink", "renamed").unwrap_err(),
                super::STATE_DB_PROTECTED
            );
            assert_eq!(
                super::delete_workspace_entry(&home, "dblink").unwrap_err(),
                super::STATE_DB_PROTECTED
            );
        }
    }

    /// Windows 8.3 短名是同一文件的另一个合法拼写：`STATE~1.SQL` 过得了名字校验、字面又不是
    /// 保留名，删除 / 重命名必须按真实落点识别出它就是库。卷上关了 8.3 生成时拿不到短名，
    /// 直接跳过。
    #[cfg(windows)]
    #[test]
    fn delete_and_rename_refuse_windows_short_name_alias_of_the_db() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let root = home.join("agent");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("state.sqlite"), b"db").unwrap();
        let wide: Vec<u16> = root
            .join("state.sqlite")
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut buf = vec![0u16; 1024];
        let len = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
                wide.as_ptr(),
                buf.as_mut_ptr(),
                buf.len() as u32,
            )
        };
        assert!(
            len > 0 && (len as usize) < buf.len(),
            "GetShortPathNameW 失败"
        );
        let short = std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..len as usize]));
        let Some(alias) = short
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            panic!("短名不可解析: {short:?}");
        };
        if alias.eq_ignore_ascii_case("state.sqlite") {
            eprintln!("卷未启用 8.3 短名生成，跳过");
            return;
        }
        assert!(
            !super::is_state_db_name(&alias),
            "{alias} 字面不是保留名，才是本测试要挡的别名"
        );
        assert_eq!(
            super::delete_workspace_entry(&home, &alias).unwrap_err(),
            super::STATE_DB_PROTECTED
        );
        assert_eq!(
            super::rename_workspace_entry(&home, &alias, "gone.sqlite").unwrap_err(),
            super::STATE_DB_PROTECTED
        );
        assert_eq!(std::fs::read(root.join("state.sqlite")).unwrap(), b"db");
    }

    #[test]
    fn admit_pasted_file_moves_from_staging_and_refuses_reserved_names() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let root = home.join("agent");
        std::fs::create_dir_all(&root).unwrap();
        let base = root.canonicalize().unwrap();
        let staging = home.join(super::PASTE_STAGING_DIR);
        std::fs::create_dir_all(&staging).unwrap();

        // 普通文件：搬进目标目录，暂存清空，返回 ok:<名>。
        std::fs::write(staging.join("notes.txt"), b"hello").unwrap();
        assert_eq!(
            super::admit_pasted_file(&home, &base, &base, true, &staging, "ok:notes.txt").unwrap(),
            "ok:notes.txt"
        );
        assert_eq!(std::fs::read(base.join("notes.txt")).unwrap(), b"hello");
        assert!(!staging.join("notes.txt").exists());
        // 同名已存在：按「名(n).扩展」递增，不覆盖。
        std::fs::write(staging.join("notes.txt"), b"second").unwrap();
        assert_eq!(
            super::admit_pasted_file(&home, &base, &base, true, &staging, "ok:notes.txt").unwrap(),
            "ok:notes(1).txt"
        );
        assert_eq!(std::fs::read(base.join("notes.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(base.join("notes(1).txt")).unwrap(), b"second");
        // 根下的运行时数据库保留名：暂存文件删掉、拒绝，工作区根从未出现过它。
        std::fs::write(staging.join("state.sqlite-journal"), b"fake").unwrap();
        assert_eq!(
            super::admit_pasted_file(
                &home,
                &base,
                &base,
                true,
                &staging,
                "ok:state.sqlite-journal"
            )
            .unwrap_err(),
            super::STATE_DB_PROTECTED
        );
        assert!(!staging.join("state.sqlite-journal").exists());
        assert!(!base.join("state.sqlite-journal").exists());
        // 子目录不是根：同名放行。
        let sub = base.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(staging.join("state.sqlite-journal"), b"fake").unwrap();
        assert_eq!(
            super::admit_pasted_file(
                &home,
                &base,
                &sub,
                false,
                &staging,
                "ok:state.sqlite-journal"
            )
            .unwrap(),
            "ok:state.sqlite-journal"
        );
        // 桥接返回异常 / 非法名：不碰文件系统。
        assert!(super::admit_pasted_file(&home, &base, &base, true, &staging, "error:x").is_err());
        assert!(super::admit_pasted_file(&home, &base, &base, true, &staging, "ok:").is_err());
        assert!(
            super::admit_pasted_file(&home, &base, &base, true, &staging, "ok:a/b.txt").is_err()
        );
        assert!(super::admit_pasted_file(&home, &base, &base, true, &staging, "ok:..").is_err());
    }

    #[test]
    fn entry_names_must_be_single_plain_components() {
        for ok in [
            "笔记.md",
            "a-b_c.txt",
            "no-ext",
            "state.sqlite-backup",
            "x.y.z",
            "a..b.md",
        ] {
            assert!(super::validate_entry_name(ok).is_ok(), "{ok}");
            // 单分量名 join 后父目录不变（rename / new_folder 的二次核对依赖此性质）。
            let joined = std::path::Path::new("parent").join(ok);
            assert_eq!(
                joined.parent(),
                Some(std::path::Path::new("parent")),
                "{ok}"
            );
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "../x",
            "C:evil",
            "C:\\evil",
            "state.sqlite:ads",
            "a<b",
            "a>b",
            "a|b",
            "a?b",
            "a*b",
            "a\"b",
            "tab\tname",
            "trailing.",
            "trailing ",
            "\\\\?\\C:\\x",
        ] {
            assert!(super::validate_entry_name(bad).is_err(), "{bad:?}");
        }
        let long = "名".repeat(121);
        assert!(super::validate_entry_name(&long).is_err());
    }

    #[test]
    fn merge_archived_skills_appends_archived_entries_only() {
        let dir = tempfile::tempdir().unwrap();
        let skills_dir = dir.path().join("skills");
        std::fs::create_dir_all(&skills_dir).unwrap();

        let usage = SkillUsageStore::new(skills_dir.clone());
        usage.record_created("demo", SkillOwner::Agent).unwrap();
        // mark_archived 要求归档路径在（规范化后的）skills_dir 内，与 do_archive 传入的
        // canonical dest 一致。
        let canon = skills_dir.canonicalize().unwrap();
        usage
            .mark_archived("demo", &canon.join(".archive/demo-20260101-000000"))
            .unwrap();

        let mut value = serde_json::json!({
            "skills": [
                {"name": "live", "state": "active"},
                {"name": "demo", "state": "active"},
            ]
        });
        merge_archived_skills(&mut value, &skills_dir);

        let skills = value["skills"].as_array().unwrap();
        // 在位技能不被重复追加。
        assert_eq!(skills.len(), 2);
        // lifecycle 里 demo 已归档但清单已有同名条目 → 不重复。

        // 清单不含 demo 时（真实归档后的场景：目录已移出扫描范围）→ 合并追加。
        let mut value = serde_json::json!({ "skills": [{"name": "live", "state": "active"}] });
        merge_archived_skills(&mut value, &skills_dir);
        let skills = value["skills"].as_array().unwrap();
        assert_eq!(skills.len(), 2);
        let archived = skills.last().unwrap();
        assert_eq!(archived["name"], "demo");
        assert_eq!(archived["state"], "archived");
    }

    // ---- 主配置虚拟条目（工作区暴露 rclaw.toml）----

    #[test]
    fn config_virtual_entry_rules() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join("agent")).unwrap();
        // 无同名真实文件：虚拟条目生效；仅根级精确名命中。
        assert!(super::config_virtual_active(&home.join("agent")));
        assert!(super::is_config_virtual(&home.join("agent"), "rclaw.toml"));
        assert!(!super::is_config_virtual(
            &home.join("agent"),
            "sub/rclaw.toml"
        ));
        assert!(!super::is_config_virtual(&home.join("agent"), "other.toml"));
        let body = "[agent]\nbase_dir = \"agent\"\n";
        std::fs::write(home.join("rclaw.toml"), body).unwrap();
        let dto = super::config_entry_dto(home);
        assert!(dto.is_config);
        assert_eq!(dto.name, "rclaw.toml");
        assert_eq!(dto.size, Some(body.len() as u64));
        // agent 根出现同名真实文件 → 虚拟停用（真实文件优先，避免同名并列）。
        std::fs::write(home.join("agent/rclaw.toml"), "x").unwrap();
        assert!(!super::config_virtual_active(&home.join("agent")));
        assert!(!super::is_config_virtual(&home.join("agent"), "rclaw.toml"));
    }

    fn config_home() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        // 与向导模板同构的最小可解析配置。
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "# 手写注释\n[agent]\nbase_dir = \"agent\" # 根目录\nmax_concurrent_turns = 6\nsession_compression = true\n\n[log]\nfile = true\nfile_level = \"info\"\nconsole = false\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/paas/v4\"\nmodel = \"glm-5.3\"\napi_key = \"sk-live\"\ncontext_length = 131072\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn config_import_replaces_file_when_valid() {
        let dir = config_home();
        let imported = "# 导入的配置\n[agent]\nbase_dir = \"agent\"\n\n[log]\nfile = true\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://example.com\"\nmodel = \"glm-5.3\"\napi_key = \"sk-new\"\ncontext_length = 65536\n";
        super::config_import_raw_for(dir.path(), imported).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        // 导入 = 启动预演：原内容逐字节保留，后面跟着启动迁移会补的默认 DeepSeek 条目
        // （落盘的就是下次启动会看到的样子，不再等启动时才改写）。
        assert!(on_disk.starts_with(imported), "{on_disk}");
        assert!(on_disk.contains("name = \"deepseek\""), "{on_disk}");
        // 再启动一次不再改写。
        rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
            on_disk
        );
    }

    #[test]
    fn config_import_rejects_search_config_startup_would_reject() {
        let dir = config_home();
        let before = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        // 启用搜索且 order 含未知方式：导入必须当场拒绝，而不是「已写入、需重启」、
        // 下次启动才报错。
        let err = super::config_import_raw_for(
            dir.path(),
            "[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\n\
             base_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"k\"\n\
             context_length = 1000000\n\n[web_search]\nenabled = true\n\
             order = [\"unknown-backend\", \"tavily\"]\n\n[web_search.tavily]\n\
             enabled = false\napi_keys = [\"tvly-1\"]\n",
        )
        .unwrap_err();
        assert!(err.contains("web_search"), "{err}");
        let after = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert_eq!(before, after, "校验失败时原文件必须原样保留");
        // order 漏了已配置的子表同样拒绝（启动校验要求显式 order 覆盖全部子表）。
        let err = super::config_import_raw_for(
            dir.path(),
            "[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\n\
             base_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"k\"\n\
             context_length = 1000000\n\n[web_search]\nenabled = true\norder = [\"tavily\"]\n\n\
             [web_search.tavily]\nenabled = false\napi_keys = [\"tvly-1\"]\n\n\
             [web_search.zhipu]\nenabled = false\napi_key = \"zk\"\n",
        )
        .unwrap_err();
        assert!(err.contains("web_search"), "{err}");
    }

    #[test]
    fn config_import_preserves_crlf() {
        let dir = config_home();
        let imported = "[llm]\r\nprovider = \"zhipu\"\r\n\r\n[[llm.providers]]\r\nname = \"zhipu\"\r\n\
                        base_url = \"https://example.com/v1\"\r\nmodel = \"m\"\r\napi_key = \"k\"\r\n\
                        context_length = 1000000\r\n";
        super::config_import_raw_for(dir.path(), imported).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(
            !on_disk.replace("\r\n", "").contains('\n'),
            "导入不应把 CRLF 配置改成 LF:\n{on_disk:?}"
        );
        assert!(on_disk.contains("name = \"deepseek\"\r\n"), "{on_disk}");
    }

    #[test]
    fn config_save_rejects_search_edit_startup_would_reject() {
        let dir = config_home();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "[agent]\nbase_dir = \"agent\"\n\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\n\
             name = \"zhipu\"\nbase_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"k\"\n\
             context_length = 1000000\n\n[web_search]\nenabled = true\norder = [\"zhipu\"]\n\n\
             [web_search.zhipu]\nenabled = false\napi_key = \"zk\"\n",
        )
        .unwrap();
        let before = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        let save_order = |value: &str| {
            super::config_save_edits(
                dir.path(),
                &[super::ConfigEdit {
                    path: "web_search.order".into(),
                    kind: "str_array".into(),
                    value: value.into(),
                }],
            )
        };
        // 未知搜索方式：与启动期同一条语义校验，保存被拒、文件不变。
        let err = save_order("unknown-backend, zhipu").unwrap_err();
        assert!(err.contains("web_search"), "{err}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
            before
        );
        // 迁移会补上的（默认 DeepSeek 搜索子表）不算问题：按启动预演后的文本校验。
        save_order("zhipu, deepseek").unwrap();
        let after = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(
            after.contains("order = [\"zhipu\", \"deepseek\"]"),
            "{after}"
        );
        // order 与缺失子表同一次落盘：落盘原文直接含 [web_search.deepseek]，
        // 且落盘原文当场通过启动期语义校验（不被再次迁移掩盖）。
        assert!(after.contains("[web_search.deepseek]"), "{after}");
        rclaw_cli::config::check_web_search_for_startup(&after).unwrap();
    }

    #[test]
    fn config_save_mixed_llm_search_edit_repairs_legacy_window_first() {
        // 旧向导 custom 配置（输出上限顶满窗口）+ 同批改搜索顺序与 LLM：启动预演
        // 本可修复条目级输出上限，预检不得用未修复的 preview 提前拒绝。
        let dir = config_home();
        let legacy = "[llm]\nprovider = \"custom\"\nmax_tokens = 128000\n\n[[llm.providers]]\n\
                      name = \"custom\"\nbase_url = \"https://example.com/v1\"\nmodel = \"m\"\n\
                      api_key = \"k\"\ncontext_length = 128000\n\n[web_search]\nenabled = true\n\
                      order = [\"zhipu\"]\n\n[web_search.zhipu]\nenabled = false\napi_key = \"zk\"\n";
        std::fs::write(dir.path().join("rclaw.toml"), legacy).unwrap();
        super::config_save_edits(
            dir.path(),
            &[
                super::ConfigEdit {
                    path: "web_search.order".into(),
                    kind: "str_array".into(),
                    value: "zhipu".into(),
                },
                super::ConfigEdit {
                    path: "llm.max_tool_calls".into(),
                    kind: "int".into(),
                    value: "64".into(),
                },
            ],
        )
        .unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(on_disk.contains("max_tokens = 64000"), "{on_disk}");
        rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
    }

    #[test]
    fn config_save_rejects_skill_curator_threshold_inversion() {
        let dir = config_home();
        // 模板默认 archive=90：把 stale 单独改成 91 会让启动期校验拒绝——面板保存
        // 必须当场拒绝，而不是保存成功、重启才失败。
        let err = super::config_save_edits(
            dir.path(),
            &[super::ConfigEdit {
                path: "agent.skill_stale_after_days".into(),
                kind: "int".into(),
                value: "91".into(),
            }],
        )
        .unwrap_err();
        assert!(
            err.contains("skill_archive_after_days"),
            "应报 curator 阈值倒置: {err}"
        );
        // 与本批编辑无关的既有倒置不追咎：改别的键照常保存。
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "[agent]\nbase_dir = \"agent\"\nskill_stale_after_days = 91\n\n[llm]\n\
             provider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\n\
             base_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"k\"\n",
        )
        .unwrap();
        super::config_save_edits(
            dir.path(),
            &[super::ConfigEdit {
                path: "agent.base_dir".into(),
                kind: "str".into(),
                value: "agent".into(),
            }],
        )
        .unwrap();
        // 本批同时改两个阈值且改成正序：放行。
        let ok = super::config_save_edits(
            dir.path(),
            &[
                super::ConfigEdit {
                    path: "agent.skill_stale_after_days".into(),
                    kind: "int".into(),
                    value: "7".into(),
                },
                super::ConfigEdit {
                    path: "agent.skill_archive_after_days".into(),
                    kind: "int".into(),
                    value: "30".into(),
                },
            ],
        );
        assert!(ok.is_ok(), "{ok:?}");
    }

    #[test]
    fn config_import_normalizes_windows_paths_before_validation() {
        let dir = config_home();
        // `C:\Users\...` 的 `\U` 是 TOML 基本字符串里的非法转义：启动因先归一化而
        // 能加载，导入也必须先归一化再校验——否则可启动的配置被导入拒绝。
        let imported = "[agent]\nbase_dir = \"C:\\Users\\demo\\agent\"\n\n[llm]\n\
                        provider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\n\
                        base_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"k\"\n";
        super::config_import_raw_for(dir.path(), imported).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(
            on_disk.contains("base_dir = 'C:\\Users\\demo\\agent'")
                || on_disk.contains("\"C:\\\\Users\\\\demo\\\\agent\""),
            "{on_disk}"
        );
        rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
    }

    #[test]
    fn config_import_rejects_invalid_without_writing() {
        let dir = config_home();
        let before = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        // 结构解析失败。
        super::config_import_raw_for(dir.path(), "not [ valid toml").unwrap_err();
        // Config 校验失败（provider 引用断开）。
        super::config_import_raw_for(
            dir.path(),
            "[llm]\nprovider = \"missing\"\n\n[[llm.providers]]\nname = \"other\"\nbase_url = \"https://x\"\nmodel = \"m\"\napi_key = \"k\"\n",
        )
        .unwrap_err();
        // 空内容拒绝。
        super::config_import_raw_for(dir.path(), "  \n").unwrap_err();
        let after = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert_eq!(before, after, "校验失败时原文件必须原样保留");
    }

    #[test]
    fn config_import_repairs_legacy_output_window_before_validating() {
        let dir = config_home();
        // 旧版向导 custom 配置（窗口 128000 + 全局 128000、provider 没写 max_tokens）：
        // 导入时按窗口补上输出上限——校验与落盘都用修好的文本，导入旧配置不被
        // 「输出上限必须小于窗口」的启动校验拒绝。
        let imported = "[llm]\nprovider = \"custom\"\nmax_tokens = 128000\n\n[[llm.providers]]\n\
                        name = \"custom\"\nbase_url = \"https://example.com/v1\"\nmodel = \"m\"\n\
                        api_key = \"sk-new\"\ncontext_length = 128000\n";
        super::config_import_raw_for(dir.path(), imported).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(on_disk.contains("max_tokens = 64000"), "{on_disk}");
        assert!(
            on_disk.starts_with("[llm]\nprovider = \"custom\"\nmax_tokens = 128000\n"),
            "其余内容应保留: {on_disk}"
        );
        // 落盘的文本按启动装配入口能加载。
        rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
    }

    #[test]
    fn config_import_still_rejects_explicit_output_window_violation() {
        let dir = config_home();
        let before = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        // 显式写了顶满窗口的 max_tokens：不替用户改值，校验拒绝、原文件保留。
        let err = super::config_import_raw_for(
            dir.path(),
            "[llm]\nprovider = \"p\"\n\n[[llm.providers]]\nname = \"p\"\n\
             base_url = \"https://example.com/v1\"\nmodel = \"m\"\napi_key = \"k\"\n\
             context_length = 64000\nmax_tokens = 64000\n",
        )
        .unwrap_err();
        assert!(err.contains("必须小于 context_length"), "{err}");
        let after = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert_eq!(before, after, "校验失败时原文件必须原样保留");
    }

    #[test]
    fn config_state_merges_current_values_into_doc() {
        let dir = config_home();
        let state = super::config_state_for(dir.path()).unwrap();
        let agent = state
            .doc
            .sections
            .iter()
            .find(|s| s.path == "agent")
            .unwrap();
        let base = agent.items.iter().find(|i| i.key == "base_dir").unwrap();
        assert_eq!(base.current.as_deref(), Some("agent"));
        // 未配置的默认键 current = None（如 auto_review_tooled）。
        let tooled = agent
            .items
            .iter()
            .find(|i| i.key == "auto_review_tooled")
            .unwrap();
        assert!(tooled.current.is_none());
        // provider 数组段按 name 寻址取当前值。
        let zhipu = state
            .doc
            .sections
            .iter()
            .find(|s| s.path == "llm.providers.zhipu")
            .unwrap();
        let model = zhipu.items.iter().find(|i| i.key == "model").unwrap();
        assert_eq!(model.current.as_deref(), Some("glm-5.3"));
        // [llm].model 未显式配置：「默认」展示回填为选中 provider 的真实生效模型，
        // 而不是示例占位（glm-5.3）。
        let llm = state.doc.sections.iter().find(|s| s.path == "llm").unwrap();
        let llm_model = llm.items.iter().find(|i| i.key == "model").unwrap();
        assert!(llm_model.current.is_none());
        assert_eq!(llm_model.default_raw, "\"glm-5.3\"");
    }

    #[test]
    fn config_soul_switch_survives_reload_and_keeps_custom_persona() {
        let dir = config_home();
        let layout = rclaw_store::Layout::new(dir.path().join("agent"));
        rclaw_store::init_layout(&layout).unwrap();
        std::fs::write(&layout.soul_file, "自定义人格").unwrap();
        assert!(!super::soul_enabled_from_config(dir.path()));
        for enabled in [true, false] {
            let edit = super::ConfigEdit {
                path: "agent.soul_enabled".into(),
                kind: "bool".into(),
                value: enabled.to_string(),
            };
            super::config_save_edits(dir.path(), &[edit]).unwrap();
            let state = super::config_state_for(dir.path()).unwrap();
            let item = state
                .doc
                .sections
                .iter()
                .flat_map(|s| &s.items)
                .find(|item| item.path == "agent.soul_enabled")
                .unwrap();
            assert_eq!(item.default_raw, "false");
            assert_eq!(item.current, Some(enabled.to_string()));
            assert_eq!(super::soul_enabled_from_config(dir.path()), enabled);
            assert_eq!(
                std::fs::read_to_string(&layout.soul_file).unwrap(),
                "自定义人格"
            );
        }
    }

    #[test]
    fn config_save_roundtrip_preserves_comments_and_validates() {
        let dir = config_home();
        let edits = vec![
            super::ConfigEdit {
                path: "agent.max_concurrent_turns".into(),
                kind: "int".into(),
                value: "9".into(),
            },
            super::ConfigEdit {
                path: "llm.providers.zhipu.model".into(),
                kind: "str".into(),
                value: "glm-5.3-flash".into(),
            },
            super::ConfigEdit {
                path: "agent.auto_memory".into(),
                kind: "bool".into(),
                value: "true".into(),
            },
        ];
        super::config_save_edits(dir.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("# 手写注释"), "注释必须保真");
        assert!(text.contains("max_concurrent_turns = 9"));
        assert!(text.contains("model = \"glm-5.3-flash\""));
        assert!(text.contains("auto_memory = true"));
        // 保存后仍可被配置面板读取（文件结构与文档一致）。
        assert!(super::config_state_for(dir.path()).is_ok());
    }

    #[test]
    fn config_save_rejects_bad_value_without_writing() {
        let dir = config_home();
        let before = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        let bad = vec![super::ConfigEdit {
            path: "agent.max_concurrent_turns".into(),
            kind: "int".into(),
            value: "not-a-number".into(),
        }];
        let err = super::config_save_edits(dir.path(), &bad).unwrap_err();
        assert!(err.contains("整数"), "{err}");
        // 校验失败不得落盘。
        let after = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn config_save_rejects_unknown_provider_name() {
        let dir = config_home();
        let before = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        // provider 切到不存在的名字：会导致重启失败，必须保存前拦下。
        let bad = vec![super::ConfigEdit {
            path: "llm.provider".into(),
            kind: "str".into(),
            value: "nonexistent".into(),
        }];
        let err = super::config_save_edits(dir.path(), &bad).unwrap_err();
        assert!(err.contains("llm.providers"), "{err}");
        let after = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert_eq!(before, after, "校验失败不得落盘");

        // 已配置的名字可保存；review_provider 空串 = 未配置，放行。
        let ok = vec![
            super::ConfigEdit {
                path: "llm.provider".into(),
                kind: "str".into(),
                value: "zhipu".into(),
            },
            super::ConfigEdit {
                path: "llm.review_provider".into(),
                kind: "str".into(),
                value: String::new(),
            },
        ];
        super::config_save_edits(dir.path(), &ok).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("review_provider = \"\""));
    }

    #[test]
    fn config_save_rejects_provider_rename_breaking_reference() {
        let dir = config_home();
        // 只改 provider 条目的 name（引用仍指旧名）→ 拒绝。
        let rename = vec![super::ConfigEdit {
            path: "llm.providers.zhipu.name".into(),
            kind: "str".into(),
            value: "renamed".into(),
        }];
        let err = super::config_save_edits(dir.path(), &rename).unwrap_err();
        assert!(err.contains("llm.provider"), "{err}");
        // 同步改 name + provider 引用 → 通过。
        let both = vec![
            super::ConfigEdit {
                path: "llm.providers.zhipu.name".into(),
                kind: "str".into(),
                value: "renamed".into(),
            },
            super::ConfigEdit {
                path: "llm.provider".into(),
                kind: "str".into(),
                value: "renamed".into(),
            },
        ];
        super::config_save_edits(dir.path(), &both).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("name = \"renamed\""));
        assert!(text.contains("provider = \"renamed\""));
    }

    /// 内联写法（`providers = [{…}]`）是合法配置：引用校验与导入都必须按
    /// 解析后的 Config 取名字，不能因为模板扫描只认数组表而误拒。
    fn inline_provider_config() -> &'static str {
        "# 内联写法\n[agent]\nbase_dir = \"agent\"\n\n[llm]\nprovider = \"zhipu\"\nreview_provider = \"deepseek\"\nproviders = [\n  { name = \"zhipu\", base_url = \"https://open.bigmodel.cn/api/paas/v4\", model = \"glm-5.3\", api_key = \"sk-live\" },\n  { name = \"deepseek\", base_url = \"https://api.deepseek.com/v1\", model = \"deepseek-flash\", api_key = \"sk-ds\" },\n]\n"
    }

    #[test]
    fn config_save_and_import_accept_inline_provider_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("rclaw.toml"), inline_provider_config()).unwrap();
        let edits = vec![
            super::ConfigEdit {
                path: "llm.review_provider".into(),
                kind: "str".into(),
                value: "zhipu".into(),
            },
            super::ConfigEdit {
                path: "llm.providers.zhipu.api_key".into(),
                kind: "str".into(),
                value: "sk-updated".into(),
            },
        ];
        super::config_save_edits(dir.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("providers = ["), "保持内联形态: {text}");
        assert!(text.contains("api_key = \"sk-updated\""), "{text}");
        assert!(text.contains("review_provider = \"zhipu\""), "{text}");

        // 整份导入同样按 Config 校验引用。
        let dir2 = tempfile::tempdir().unwrap();
        super::config_import_raw_for(dir2.path(), inline_provider_config()).unwrap();
        let imported = std::fs::read_to_string(dir2.path().join("rclaw.toml")).unwrap();
        // 启动迁移会补默认 provider 种子（deepseek/zhipu 已存在不重复）：种子条目
        // 插入内联 providers 数组的闭合 `]` 之前，因此不能按整段原文前缀比对——
        // 解析后断言原有条目字段保留且种子条目存在（2026-12-16 dsh r4 P2）。
        assert!(
            imported.contains("providers = ["),
            "保持内联形态: {imported}"
        );
        let parsed = rclaw_cli::config::Config::from_toml(&imported).unwrap();
        let provider = |name: &str| {
            parsed
                .llm
                .providers
                .iter()
                .find(|p| p.name == name)
                .unwrap_or_else(|| panic!("缺 provider {name}: {imported}"))
        };
        let zhipu = provider("zhipu");
        assert_eq!(zhipu.base_url, "https://open.bigmodel.cn/api/paas/v4");
        assert_eq!(zhipu.model.as_deref(), Some("glm-5.3"));
        assert_eq!(zhipu.api_key.as_deref(), Some("sk-live"));
        let deepseek = provider("deepseek");
        assert_eq!(deepseek.base_url, "https://api.deepseek.com/v1");
        assert_eq!(deepseek.model.as_deref(), Some("deepseek-flash"));
        assert_eq!(deepseek.api_key.as_deref(), Some("sk-ds"));
        for name in ["qwen", "kimi", "hunyuan"] {
            provider(name);
        }
    }

    #[test]
    fn config_save_disabling_thinking_clears_reasoning_effort_in_the_same_batch() {
        // 面板只提交改过的字段：只把 thinking 改成 disabled 时，同一批联动清空
        // reasoning_effort（两者互斥，否则启动校验会拒绝这次保存）。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "# DeepSeek\n[llm]\nprovider = \"deepseek\"\n\n[[llm.providers]]\nname = \"deepseek\"\n             base_url = \"https://api.deepseek.com/v1\"\nmodel = \"deepseek-flash\"\napi_key = \"sk\"\n             context_length = 1048576\nmax_tokens = 128000\nthinking = \"enabled\"\n             reasoning_effort = \"high\"\n",
        )
        .unwrap();
        let edits = vec![super::ConfigEdit {
            path: "llm.providers.deepseek.thinking".into(),
            kind: "str".into(),
            value: "disabled".into(),
        }];
        super::config_save_edits(dir.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("thinking = \"disabled\""), "{text}");
        assert!(
            !text.contains("reasoning_effort = \"\""),
            "档位应被同一批清空（删键而非空串）: {text}"
        );
        let parsed = rclaw_cli::config::Config::from_toml(&text).unwrap();
        let deepseek = parsed
            .llm
            .providers
            .iter()
            .find(|p| p.name == "deepseek")
            .expect("deepseek 条目");
        assert_eq!(deepseek.reasoning_effort, None, "档位键应被删除: {text}");
        // 显式同批改档位 + 关闭思考：互斥，如实拒绝。
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::write(
            dir2.path().join("rclaw.toml"),
            text.replace("disabled", "enabled"),
        )
        .unwrap();
        let contradictory = vec![
            super::ConfigEdit {
                path: "llm.providers.deepseek.thinking".into(),
                kind: "str".into(),
                value: "disabled".into(),
            },
            super::ConfigEdit {
                path: "llm.providers.deepseek.reasoning_effort".into(),
                kind: "str".into(),
                value: "high".into(),
            },
        ];
        let err = super::config_save_edits(dir2.path(), &contradictory).unwrap_err();
        assert!(err.contains("reasoning_effort"), "{err}");
    }

    #[test]
    fn config_save_rejects_thinking_effort_conflict_on_a_spare_provider() {
        // 主 provider 是 zhipu，DeepSeek 只是备用：启动只构造主 / 评审 provider，
        // 备用条目的互斥组合必须由保存校验当场拒绝（否则切过去就启动失败）。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "# 双 provider\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\n             base_url = \"https://open.bigmodel.cn/api/paas/v4\"\nmodel = \"glm-5.4\"\napi_key = \"sk\"\n\n             [[llm.providers]]\nname = \"deepseek\"\nbase_url = \"https://api.deepseek.com/v1\"\n             model = \"deepseek-flash\"\napi_key = \"sk\"\ncontext_length = 1048576\nmax_tokens = 128000\n             thinking = \"enabled\"\nreasoning_effort = \"high\"\n",
        )
        .unwrap();
        // 只关思考：联动清空档位，保存通过。
        let only_thinking = vec![super::ConfigEdit {
            path: "llm.providers.deepseek.thinking".into(),
            kind: "str".into(),
            value: "disabled".into(),
        }];
        super::config_save_edits(dir.path(), &only_thinking).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("thinking = \"disabled\""), "{text}");
        assert!(!text.contains("reasoning_effort = \"\""), "{text}");
        let parsed = rclaw_cli::config::Config::from_toml(&text).unwrap();
        let deepseek = parsed
            .llm
            .providers
            .iter()
            .find(|p| p.name == "deepseek")
            .expect("deepseek 条目");
        assert_eq!(deepseek.reasoning_effort, None, "{text}");
        // 同批显式写档位：互斥，拒绝（备用条目也要拦）。
        let contradictory = vec![
            super::ConfigEdit {
                path: "llm.providers.deepseek.thinking".into(),
                kind: "str".into(),
                value: "disabled".into(),
            },
            super::ConfigEdit {
                path: "llm.providers.deepseek.reasoning_effort".into(),
                kind: "str".into(),
                value: "high".into(),
            },
        ];
        let err = super::config_save_edits(dir.path(), &contradictory).unwrap_err();
        assert!(err.contains("reasoning_effort"), "{err}");
        // 值域同样复用构造期规则：DeepSeek 只认 none/low/high/max，medium 保存即拒绝。
        super::config_save_edits(
            dir.path(),
            &[super::ConfigEdit {
                path: "llm.providers.deepseek.thinking".into(),
                kind: "str".into(),
                value: "enabled".into(),
            }],
        )
        .unwrap();
        let out_of_range = vec![super::ConfigEdit {
            path: "llm.providers.deepseek.reasoning_effort".into(),
            kind: "str".into(),
            value: "medium".into(),
        }];
        let err = super::config_save_edits(dir.path(), &out_of_range).unwrap_err();
        assert!(err.contains("超出模型"), "{err}");
        // 只改模型也会改变思考规则：备用 zhipu 从 glm-5.4 改成 glm-5.3-flash，
        // 已有的 thinking="disabled" 在构造期会被拒——保存时就要拦。
        let dir3 = tempfile::tempdir().unwrap();
        std::fs::write(
            dir3.path().join("rclaw.toml"),
            "# 备用 zhipu\n[llm]\nprovider = \"deepseek\"\n\n[[llm.providers]]\nname = \"deepseek\"\n\
             base_url = \"https://api.deepseek.com/v1\"\nmodel = \"deepseek-flash\"\napi_key = \"sk\"\n\n\
             [[llm.providers]]\nname = \"zhipu\"\nbase_url = \"https://open.bigmodel.cn/api/paas/v4\"\n\
             model = \"glm-5.4\"\napi_key = \"sk-z\"\nthinking = \"disabled\"\n",
        )
        .unwrap();
        let model_only = vec![super::ConfigEdit {
            path: "llm.providers.zhipu.model".into(),
            kind: "str".into(),
            value: "glm-5.3-flash".into(),
        }];
        let err = super::config_save_edits(dir3.path(), &model_only).unwrap_err();
        assert!(err.contains("glm-5.3-flash"), "{err}");
        // 换成不禁止关闭思考的模型可以保存。
        let ok_model = vec![super::ConfigEdit {
            path: "llm.providers.zhipu.model".into(),
            kind: "str".into(),
            value: "glm-5.4".into(),
        }];
        super::config_save_edits(dir3.path(), &ok_model).unwrap();
        // 同批改名 + 改模型：校验按改名后的条目做，不能因旧名找不到就放行。
        let rename_and_model = vec![
            super::ConfigEdit {
                path: "llm.providers.zhipu.name".into(),
                kind: "str".into(),
                value: "zp2".into(),
            },
            super::ConfigEdit {
                path: "llm.providers.zhipu.model".into(),
                kind: "str".into(),
                value: "glm-5.3-flash".into(),
            },
        ];
        let err = super::config_save_edits(dir3.path(), &rename_and_model).unwrap_err();
        assert!(err.contains("glm-5.3-flash"), "{err}");
    }

    #[test]
    fn config_save_global_model_does_not_validate_unrelated_spare_provider() {
        // [llm].model 只覆盖选中 provider；非选中且自带 model 的备用条目不受全局
        // model 影响，编辑全局 model 不该因它的既有 thinking 问题整批保存被拒
        //（2026-12-16 dsh r4 P2）。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "[llm]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\n\n\
             [[llm.providers]]\nname = \"deepseek\"\nbase_url = \"https://api.deepseek.com/v1\"\n\
             model = \"deepseek-flash\"\napi_key = \"sk\"\n\
             context_length = 1048576\nmax_tokens = 128000\n\n\
             [[llm.providers]]\nname = \"qwen\"\n\
             base_url = \"https://dashscope.aliyuncs.com/compatible-mode/v1\"\n\
             model = \"qwen-vl-max\"\napi_key = \"sk-q\"\nthinking = \"disabled\"\n",
        )
        .unwrap();
        // 先证该备用条目自身的 thinking 确实被保存校验拒绝（旧千问不支持开关）。
        let err = super::config_save_edits(
            dir.path(),
            &[super::ConfigEdit {
                path: "llm.providers.qwen.thinking".into(),
                kind: "str".into(),
                value: "enabled".into(),
            }],
        )
        .unwrap_err();
        assert!(err.contains("enable_thinking"), "{err}");
        // 只改全局 model：只校验选中 deepseek（及缺自身 model 的条目），备用 qwen
        // 不参与，保存通过。
        super::config_save_edits(
            dir.path(),
            &[super::ConfigEdit {
                path: "llm.model".into(),
                kind: "str".into(),
                value: "deepseek-v4-flash".into(),
            }],
        )
        .unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("model = \"deepseek-v4-flash\""), "{text}");
    }

    #[test]
    fn config_save_swapping_two_provider_names_in_one_batch() {
        // 同批互换两个名称：两段式改名（先到唯一临时名、再到最终名）必须正确落位，
        // 不能因为按当前名字查找而把第一个改回原名。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "# 双 provider
[llm]
provider = \"p\"

[[llm.providers]]
name = \"p\"
             base_url = \"https://a.example.com/v1\"
model = \"mA\"
api_key = \"sk-a\"

             [[llm.providers]]
name = \"q\"
base_url = \"https://b.example.com/v1\"
             model = \"mB\"
api_key = \"sk-b\"
",
        )
        .unwrap();
        let edits = [
            super::ConfigEdit {
                path: "llm.providers.p.name".into(),
                kind: "str".into(),
                value: "q".into(),
            },
            super::ConfigEdit {
                path: "llm.providers.q.name".into(),
                kind: "str".into(),
                value: "p".into(),
            },
        ];
        // 交换后主 provider 引用也要一起换，否则引用校验拒绝（这是另一层保护）。
        let mut with_ref = edits
            .iter()
            .map(|e| super::ConfigEdit {
                path: e.path.clone(),
                kind: e.kind.clone(),
                value: e.value.clone(),
            })
            .collect::<Vec<_>>();
        with_ref.push(super::ConfigEdit {
            path: "llm.provider".into(),
            kind: "str".into(),
            value: "q".into(),
        });
        super::config_save_edits(dir.path(), &with_ref).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        // 解析落盘文本，直接比对「名称 ↔ 端点」绑定：条目 1（a 端点）现在叫 q，
        // 条目 2（b 端点）现在叫 p。
        let parsed = rclaw_cli::config::Config::from_toml(&text).unwrap();
        let endpoint_of = |name: &str| {
            parsed
                .llm
                .providers
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.base_url.as_str())
                .unwrap_or("")
        };
        assert_eq!(endpoint_of("q"), "https://a.example.com/v1", "{text}");
        assert_eq!(endpoint_of("p"), "https://b.example.com/v1", "{text}");
    }

    #[test]
    fn config_save_renaming_and_editing_the_same_provider_in_one_batch() {
        // 面板按示例顺序提交（name 在 model 前）：同批改名 + 改模型时，其余编辑
        // 必须按旧名字寻址成功——name 编辑放到最后应用。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "# 双 provider
[llm]
provider = \"zhipu\"

[[llm.providers]]
name = \"zhipu\"
             base_url = \"https://open.bigmodel.cn/api/paas/v4\"
model = \"glm-5.4\"
api_key = \"sk-z\"

             [[llm.providers]]
name = \"deepseek\"
base_url = \"https://api.deepseek.com/v1\"
             model = \"deepseek-flash\"
api_key = \"sk-d\"
context_length = 1048576
max_tokens = 128000
",
        )
        .unwrap();
        let edits = vec![
            super::ConfigEdit {
                path: "llm.providers.deepseek.name".into(),
                kind: "str".into(),
                value: "ds2".into(),
            },
            super::ConfigEdit {
                path: "llm.providers.deepseek.model".into(),
                kind: "str".into(),
                value: "deepseek-v4-pro".into(),
            },
        ];
        super::config_save_edits(dir.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("name = \"ds2\""), "{text}");
        assert!(text.contains("model = \"deepseek-v4-pro\""), "{text}");
    }

    #[test]
    fn config_save_creates_provider_entries_shown_from_the_example() {
        // 面板按示例展示 provider 字段：配置里只有 DeepSeek、没有 zhipu 时，用户
        // 填写 zhipu 字段保存 —— 先从示例补出 zhipu 条目再应用编辑，不能报
        // 「数组中未找到 name="zhipu"」。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "[llm]
provider = \"deepseek\"

[[llm.providers]]
name = \"deepseek\"
             base_url = \"https://api.deepseek.com/v1\"
model = \"deepseek-flash\"
             api_key = \"sk\"
context_length = 1048576
max_tokens = 128000
",
        )
        .unwrap();
        let edits = vec![super::ConfigEdit {
            path: "llm.providers.zhipu.api_key".into(),
            kind: "str".into(),
            value: "sk-zhipu".into(),
        }];
        super::config_save_edits(dir.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(
            text.contains("name = \"zhipu\""),
            "应从示例补出条目: {text}"
        );
        assert!(
            text.contains("base_url = \"https://open.bigmodel.cn/api/coding/paas/v4\""),
            "其余字段用示例默认值: {text}"
        );
        assert!(text.contains("api_key = \"sk-zhipu\""), "{text}");
        // 保存后能正常启动。
        let cfg = rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
        assert!(cfg.llm.providers.iter().any(|p| p.name == "zhipu"));
    }

    #[test]
    fn config_save_adds_example_provider_to_inline_providers_array() {
        // 内联 `providers = [...]` 形态：补示例 provider 时保持内联数组形态。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "llm = { provider = \"deepseek\", providers = [{ name = \"deepseek\", base_url = \"https://api.deepseek.com/v1\", model = \"deepseek-flash\", api_key = \"sk\", context_length = 1048576, max_tokens = 128000 }] }
",
        )
        .unwrap();
        let edits = vec![super::ConfigEdit {
            path: "llm.providers.zhipu.api_key".into(),
            kind: "str".into(),
            value: "sk-zhipu".into(),
        }];
        super::config_save_edits(dir.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("providers = ["), "保持内联数组形态: {text}");
        assert!(text.contains("name = \"zhipu\""), "{text}");
        let cfg = rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
        assert!(cfg.llm.providers.iter().any(|p| p.name == "zhipu"));
    }

    #[test]
    fn config_save_first_time_creates_the_file_when_missing() {
        // 文件不存在（首次从面板保存）：以空文档为基线生成内容并原子创建。
        let dir = tempfile::tempdir().unwrap();
        let edits = vec![super::ConfigEdit {
            path: "agent.base_dir".into(),
            kind: "str".into(),
            value: "agent".into(),
        }];
        super::config_save_edits(dir.path(), &edits).unwrap();
        assert!(dir.path().join("rclaw.toml").exists());
        let cfg = rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
        assert_eq!(cfg.agent.base_dir, "agent");
        // 触及 llm 的首次保存同样可用（并顺带补默认 DeepSeek）。
        let dir2 = tempfile::tempdir().unwrap();
        let edits = vec![super::ConfigEdit {
            path: "llm.providers.deepseek.api_key".into(),
            kind: "str".into(),
            value: "sk-ds".into(),
        }];
        super::config_save_edits(dir2.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir2.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("name = \"deepseek\""), "{text}");
        assert!(text.contains("api_key = \"sk-ds\""), "{text}");
    }

    #[test]
    fn config_save_lowering_global_max_tokens_is_not_overridden_by_entry_repair() {
        // 旧向导配置（全局与条目窗口都 128000）尚未迁移落盘。用户把全局输出上限调低
        // 到 32768：编辑前的结构性迁移不能先按旧全局值把条目级上限写死成 64000，
        // 否则保存后实际仍用 64000，用户调低无效。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "[llm]
provider = \"custom\"
max_tokens = 128000

[[llm.providers]]
name = \"custom\"
             base_url = \"https://example.com/v1\"
model = \"m\"
api_key = \"sk\"
             context_length = 128000
",
        )
        .unwrap();
        let edits = vec![super::ConfigEdit {
            path: "llm.max_tokens".into(),
            kind: "int".into(),
            value: "32768".into(),
        }];
        super::config_save_edits(dir.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(
            !text.contains("max_tokens = 64000"),
            "不得写死条目级上限: {text}"
        );
        let cfg = rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
        assert_eq!(cfg.llm.max_tokens, 32768);
        let built = cfg.build_provider_config().unwrap();
        assert_eq!(built.max_tokens, 32768, "实际生效的全局上限");
    }

    #[test]
    fn config_save_can_edit_the_injected_default_deepseek_before_it_is_on_disk() {
        // 旧配置只有 zhipu、磁盘上还没有默认 DeepSeek 条目（上次启动因其余配置非法
        // 跳过了迁移写回）。面板显示的 DeepSeek 字段来自内存注入：保存时必须先把
        // 迁移落到基线文本上再应用编辑，否则寻址找不到条目、整批编辑提交不了。
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "# 只有 zhipu\n[llm]\nprovider = \"zhipu\"\n\n[[llm.providers]]\nname = \"zhipu\"\n             base_url = \"https://open.bigmodel.cn/api/paas/v4\"\nmodel = \"glm-5.4\"\napi_key = \"sk-z\"\n",
        )
        .unwrap();
        let edits = vec![super::ConfigEdit {
            path: "llm.providers.deepseek.api_key".into(),
            kind: "str".into(),
            value: "sk-ds".into(),
        }];
        super::config_save_edits(dir.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(
            text.contains("name = \"deepseek\""),
            "迁移应补出条目: {text}"
        );
        assert!(
            text.contains("api_key = \"sk-ds\""),
            "编辑应落进条目: {text}"
        );
        // 落盘文本能过启动入口（可再次启动且零改写）。
        let cfg = rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
        assert!(cfg.llm.providers.iter().any(|p| p.name == "deepseek"));
        let before = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        rclaw_cli::config::Config::load_from_dir_for_startup(dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap(),
            before
        );
    }

    #[test]
    fn config_save_accepts_blank_main_provider_with_default_deepseek() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "[agent]\nbase_dir = \"agent\"\n\n[llm]\nprovider = \"   \"\n\n[[llm.providers]]\nname = \"deepseek\"\nbase_url = \"https://api.deepseek.com/v1\"\nmodel = \"deepseek-flash\"\napi_key = \"sk-ds\"\n",
        )
        .unwrap();
        // 空白主 provider 按启动语义 = 默认 DeepSeek；只改评审引用必须能保存。
        let edits = vec![super::ConfigEdit {
            path: "llm.review_provider".into(),
            kind: "str".into(),
            value: "deepseek".into(),
        }];
        super::config_save_edits(dir.path(), &edits).unwrap();
        let text = std::fs::read_to_string(dir.path().join("rclaw.toml")).unwrap();
        assert!(text.contains("review_provider = \"deepseek\""), "{text}");
    }

    #[test]
    fn config_save_empty_provider_list_reports_startup_error_not_name_list() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("rclaw.toml"),
            "[agent]\nbase_dir = \"agent\"\n\n[llm]\nprovider = \"deepseek\"\nreview_provider = \"deepseek\"\n",
        )
        .unwrap();
        let edits = vec![super::ConfigEdit {
            path: "llm.review_provider".into(),
            kind: "str".into(),
            value: "deepseek".into(),
        }];
        let err = super::config_save_edits(dir.path(), &edits).unwrap_err();
        // 空名单的默认引用不是「名字不存在」，真正的失败原因是主 provider 无法构造
        // （缺少条目/凭据）——与整份导入同一诊断。
        assert!(!err.contains("name 列表"), "{err}");
        assert!(err.contains("主 provider 无法启动"), "{err}");
    }
}

// ---------------------------------------------------------------------------
// Bot Mode（ADR-0006）：bot 定义 CRUD 与群聊房间
// ---------------------------------------------------------------------------

/// bot 定义 DTO（前端编辑器与花名册共用）。
#[derive(Debug, Clone, Serialize)]
pub struct BotDto {
    pub name: String,
    pub title: String,
    pub description: String,
    pub persona: String,
    pub provider: Option<String>,
    pub denied_tools: Vec<String>,
}

/// 群聊房间 DTO（含完整日志与活动流；列表用轻量版）。
#[derive(Debug, Clone, Serialize)]
pub struct GroupDto {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
    pub web_members: Vec<rclaw_store::WebMember>,
    pub running: bool,
    pub created_ts: i64,
    pub lines: Vec<rclaw_store::GroupLine>,
    pub activities: Vec<rclaw_store::GroupActivity>,
    /// 房间实例身份（同名删除重建后会变化；前端据此丢弃旧实例的已加载历史）。
    pub instance_id: String,
    /// 房间单调版本号（与实例身份一起阻止旧响应/旧快照回滚界面）。
    pub version: u64,
    /// 当前热窗口最早一条的 seq（0 = 无行）。
    pub oldest_seq: u64,
    /// 是否有更早的归档发言可向前翻页。
    pub has_older: bool,
    /// 当前实例已知最早保留的 seq（> 1 时界面提示更早发言未保留）。
    pub retained_from: u64,
    /// 历史归档读取/校验失败时的说明（界面显示重试，不假装历史完整）。
    pub archive_error: Option<String>,
}

impl GroupDto {
    fn from_room_with_history(
        store: &rclaw_store::GroupStore,
        room: rclaw_store::GroupRoom,
    ) -> Self {
        let (has_older, retained_from, archive_error) = match store.history_meta(&room) {
            Ok((has_older, retained_from)) => (has_older, retained_from, None),
            Err(error) => {
                let oldest = room.lines.first().map(|line| line.seq).unwrap_or(0);
                (false, oldest, Some(error.to_string()))
            }
        };
        let mut dto = GroupDto::from(room);
        dto.has_older = has_older;
        dto.retained_from = retained_from;
        dto.archive_error = archive_error;
        dto
    }
}

impl From<rclaw_store::GroupRoom> for GroupDto {
    fn from(r: rclaw_store::GroupRoom) -> Self {
        let oldest_seq = r.lines.first().map(|line| line.seq).unwrap_or(0);
        GroupDto {
            id: r.id,
            instance_id: r.instance_id,
            version: r.version,
            name: r.name,
            members: r.members,
            web_members: r.web_members,
            running: r.running,
            created_ts: r.created_ts,
            oldest_seq,
            lines: r.lines,
            activities: r.activities,
            has_older: false,
            retained_from: 0,
            archive_error: None,
        }
    }
}

/// 群聊历史向前翻页结果。
#[derive(Debug, Serialize)]
pub struct GroupHistoryPageDto {
    pub lines: Vec<rclaw_store::GroupLine>,
    pub oldest_seq: u64,
    pub has_older: bool,
    pub retained_from: u64,
}

fn bot_components(
    state: &State<'_, AppState>,
) -> Result<
    (
        std::sync::Arc<rclaw_runtime::BotRegistry>,
        std::sync::Arc<rclaw_runtime::BotRouter>,
    ),
    String,
> {
    state
        .bot_components()
        .map(|(b, r, _)| (b, r))
        .ok_or_else(|| "agent 尚未启动".to_string())
}

/// bot 花名册（含 persona 全文，供编辑器回填）。
#[tauri::command]
pub async fn bots_list(state: State<'_, AppState>) -> Result<Vec<BotDto>, String> {
    let (registry, _) = bot_components(&state)?;
    Ok(registry
        .all()
        .into_iter()
        .map(|p| BotDto {
            name: p.name.clone(),
            title: p.def.title.clone(),
            description: p.def.description.clone(),
            persona: p.def.persona.clone(),
            provider: p.def.provider.clone(),
            denied_tools: p.def.denied_tools.clone(),
        })
        .collect())
}

#[tauri::command]
pub async fn bot_templates(
    state: State<'_, AppState>,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let layout = state.layout().ok_or("agent 尚未启动")?;
    rclaw_store::BotStore::new(layout.base)
        .builtin_templates()
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn bot_orphans(
    state: State<'_, AppState>,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let layout = state.layout().ok_or("agent 尚未启动")?;
    rclaw_store::BotStore::new(layout.base)
        .orphan_custom_builtins()
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn bot_cleanup_orphan(state: State<'_, AppState>, name: String) -> Result<(), String> {
    let (registry, _) = bot_components(&state)?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    rclaw_store::BotStore::new(layout.base)
        .cleanup_orphan_custom(&name)
        .map_err(|e| e.to_string())?;
    registry.reload(state.web_search().as_deref());
    Ok(())
}

#[tauri::command]
pub async fn bot_restore(
    state: State<'_, AppState>,
    name: String,
    recreate: bool,
) -> Result<(), String> {
    let (registry, _) = bot_components(&state)?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    rclaw_store::BotStore::new(layout.base)
        .restore_builtin(&name, recreate)
        .map_err(|e| e.to_string())?;
    registry.reload(state.web_search().as_deref());
    Ok(())
}

/// 出厂重置的只读预检 + 独占 bot 活动写锁：任何写/删之前确认角色、行身份与
/// 全部记忆路径可用；持写锁期间该 bot 的 turn/review 无法写回旧记忆。失败时未做修改。
fn prepare_factory_reset(
    session: &rclaw_store::session::SessionStore,
    registry: &rclaw_runtime::BotRegistry,
    name: &str,
    expected_record_id: Option<i64>,
) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, String> {
    let bot = registry.get(name).ok_or("智能体不存在，请刷新")?;
    let activity = bot
        .memory_activity
        .clone()
        .try_write_owned()
        .map_err(|_| "此智能体正在对话或后台复盘，请等待任务结束后再恢复出厂设置")?;
    let chat_id = rclaw_runtime::bot_inbox_chat_id(name);
    let row = session
        .session_row_id(CHANNEL_DESKTOP, &chat_id)
        .map_err(|e| e.to_string())?;
    if row != expected_record_id {
        return Err("私聊记录已变化，请刷新后重新确认".into());
    }
    let layout = session.layout();
    let store = rclaw_store::BotStore::new(&layout.base);
    store.check_memory_paths(name).map_err(|e| e.to_string())?;
    // restore_builtin 核对内置来源标记，同名的自建角色也不能清空。
    store
        .check_restore_builtin(name)
        .map_err(|e| e.to_string())?;
    let main_memory = rclaw_store::MemoryStore::new(layout.clone());
    main_memory.check_paths().map_err(|e| e.to_string())?;
    bot.memory.check_paths().map_err(|e| e.to_string())?;
    bot.memory
        .check_session_summary_path(CHANNEL_DESKTOP, &chat_id)
        .map_err(|e| e.to_string())?;
    main_memory
        .check_session_summary_path(CHANNEL_DESKTOP, &chat_id)
        .map_err(|e| e.to_string())?;
    Ok(activity)
}

/// 调用方必须已通过 [`prepare_factory_reset`] 持有活动写锁并完成预检。
fn reset_builtin_files(
    session: &rclaw_store::session::SessionStore,
    registry: &rclaw_runtime::BotRegistry,
    search: Option<&rclaw_tools::WebSearchControl>,
    name: &str,
) -> Result<(), String> {
    let bot = registry
        .get(name)
        .ok_or("重置前校验失败，请重试。智能体不存在，请刷新")?;
    let chat_id = rclaw_runtime::bot_inbox_chat_id(name);
    let layout = session.layout();
    let store = rclaw_store::BotStore::new(&layout.base);
    store
        .check_memory_paths(name)
        .map_err(|e| format!("重置前校验失败，请重试。{e}"))?;
    store
        .check_restore_builtin(name)
        .map_err(|e| format!("重置前校验失败，请重试。{e}"))?;
    let main_memory = rclaw_store::MemoryStore::new(layout.clone());
    main_memory
        .check_paths()
        .map_err(|e| format!("重置前校验失败，请重试。{e}"))?;
    bot.memory
        .check_paths()
        .map_err(|e| format!("重置前校验失败，请重试。{e}"))?;
    bot.memory
        .check_session_summary_path(CHANNEL_DESKTOP, &chat_id)
        .map_err(|e| format!("重置前校验失败，请重试。{e}"))?;
    main_memory
        .check_session_summary_path(CHANNEL_DESKTOP, &chat_id)
        .map_err(|e| format!("重置前校验失败，请重试。{e}"))?;
    // 压缩器可能把私聊摘要写在主控的摘要目录。只删精确的收件箱键，保留 grp- 会话。
    // 先清摘要、再清笔记、最后恢复配置：任何一步失败时配置仍保持原样，不会与 UI
    // 草稿错位；重试会从剩余步骤继续。
    bot.memory
        .remove_session_summary(CHANNEL_DESKTOP, &chat_id)
        .map_err(|e| format!("私聊摘要清理失败，请重试。{e}"))?;
    main_memory
        .remove_session_summary(CHANNEL_DESKTOP, &chat_id)
        .map_err(|e| format!("私聊摘要清理失败，请重试。{e}"))?;
    bot.memory
        .reset_notes()
        .map_err(|e| format!("记忆清空未完成，请重试。{e}"))?;
    store
        .restore_builtin(name, false)
        .map_err(|e| format!("配置恢复失败，请重试。{e}"))?;
    registry.reload(search);
    Ok(())
}

#[tauri::command]
pub async fn bot_factory_reset(
    state: State<'_, AppState>,
    name: String,
    expected_record_id: Option<i64>,
) -> Result<(), String> {
    let (registry, _) = bot_components(&state)?;
    let session = state.session().ok_or("agent 尚未启动")?;
    let search = state.web_search();
    let activity = prepare_factory_reset(&session, &registry, &name, expected_record_id)?;
    delete_desktop_chat(
        &state,
        rclaw_runtime::bot_inbox_chat_id(&name),
        true,
        expected_record_id,
        Some(Box::new(move || {
            let _activity = activity;
            reset_builtin_files(&session, &registry, search.as_deref(), &name)
        })),
    )
    .await
}

#[derive(Serialize)]
pub struct BotMemoryDto {
    memory: Vec<String>,
    user: Vec<String>,
    daily: Vec<String>,
}

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BotMemoryChange {
    Add {
        target: rclaw_store::MemoryTarget,
        content: String,
    },
    Replace {
        target: rclaw_store::MemoryTarget,
        original: String,
        content: String,
    },
    Remove {
        target: rclaw_store::MemoryTarget,
        original: String,
    },
    SaveDaily {
        date: String,
        original: Option<String>,
        content: String,
    },
    RemoveDaily {
        date: String,
        original: String,
    },
    Reset,
}

/// 只接受已注册的 bot，沿用运行中实例的锁和字符预算。找不到时绝不回落主记忆。
fn bot_memory_owner(
    state: &State<'_, AppState>,
    name: &str,
) -> Result<std::sync::Arc<rclaw_runtime::bots::BotPersona>, String> {
    let (registry, _) = bot_components(state)?;
    let bot = registry.get(name).ok_or("智能体不存在，请刷新")?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    rclaw_store::BotStore::new(layout.base)
        .check_memory_paths(name)
        .map_err(|e| e.to_string())?;
    Ok(bot)
}

#[tauri::command]
pub async fn bot_memory(state: State<'_, AppState>, name: String) -> Result<BotMemoryDto, String> {
    use rclaw_store::MemoryTarget;
    let bot = bot_memory_owner(&state, &name)?;
    // 读取/列表不对活动锁排队：与 turn/review 的共享读锁可并发，仅在重置写锁
    // 持有期间快速返回“请稍后再试”，避免 UI 请求无超时等待。
    let _activity = bot
        .memory_activity
        .try_read()
        .map_err(|_| "此智能体正在重置操作中，请稍后再试")?;
    let store = &bot.memory;
    Ok(BotMemoryDto {
        memory: store
            .list_entries(MemoryTarget::Memory)
            .map_err(|e| e.to_string())?,
        user: store
            .list_entries(MemoryTarget::User)
            .map_err(|e| e.to_string())?,
        daily: store
            .daily_files()
            .map_err(|e| e.to_string())?
            .into_iter()
            .rev()
            .map(|d| d.date)
            .collect(),
    })
}

#[tauri::command]
pub async fn bot_daily_read(
    state: State<'_, AppState>,
    name: String,
    date: String,
) -> Result<String, String> {
    let bot = bot_memory_owner(&state, &name)?;
    let _activity = bot
        .memory_activity
        .try_read()
        .map_err(|_| "此智能体正在重置操作中，请稍后再试")?;
    bot.memory
        .read_daily(&date)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "笔记已删除，请刷新".into())
}

#[tauri::command]
pub async fn bot_memory_update(
    state: State<'_, AppState>,
    name: String,
    change: BotMemoryChange,
) -> Result<(), String> {
    let bot = bot_memory_owner(&state, &name)?;
    let store = &bot.memory;
    use BotMemoryChange::*;
    match change {
        Reset => {
            let _activity = bot
                .memory_activity
                .try_write()
                .map_err(|_| "此智能体正在对话或后台复盘，请等待任务结束后再重置记忆")?;
            store.reset_notes().map_err(|e| e.to_string())
        }
        other => {
            // 逐条编辑与对话/复盘共享读锁；重置持写锁期间快速失败提示稍后重试，
            // 不让 UI 请求无超时等待。
            let _activity = bot
                .memory_activity
                .try_read()
                .map_err(|_| "此智能体正在重置操作中，请稍后再试")?;
            match other {
                Add { target, content } => store.add_entry(target, &content).map(|_| ()),
                Replace {
                    target,
                    original,
                    content,
                } => store
                    .edit_exact(target, &original, Some(&content))
                    .map(|_| ()),
                Remove { target, original } => {
                    store.edit_exact(target, &original, None).map(|_| ())
                }
                SaveDaily {
                    date,
                    original,
                    content,
                } => store.edit_daily(&date, original.as_deref(), Some(&content)),
                RemoveDaily { date, original } => store.edit_daily(&date, Some(&original), None),
                Reset => unreachable!("reset 分支已单独处理"),
            }
            .map_err(|e| e.to_string())
        }
    }
}

/// 可选 provider 名列表（bot 编辑器「固定模型」下拉）。
#[tauri::command]
pub async fn bot_providers(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let (_, _, providers) = state
        .bot_components()
        .ok_or_else(|| "agent 尚未启动".to_string())?;
    Ok(providers)
}

/// 创建 / 覆盖保存 bot 定义并热重载注册表（下一个 turn 生效）。
#[tauri::command]
pub async fn bot_save(
    state: State<'_, AppState>,
    name: String,
    title: String,
    description: String,
    persona: String,
    provider: Option<String>,
    denied_tools: Vec<String>,
) -> Result<(), String> {
    let (registry, _) = bot_components(&state)?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let store = rclaw_store::BotStore::new(&layout.base);
    let def = rclaw_store::BotDef {
        title,
        description,
        persona,
        provider: provider.filter(|p| !p.trim().is_empty()),
        denied_tools,
    };
    store.save(&name, def).map_err(|e| e.to_string())?;
    registry.reload(state.web_search().as_deref());
    Ok(())
}

/// 删除 bot 定义与其数据目录（会话记录仍留在 state.sqlite，可在会话列表里逐个删除）。
#[tauri::command]
pub async fn bot_delete(state: State<'_, AppState>, name: String) -> Result<(), String> {
    let (registry, _) = bot_components(&state)?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let store = rclaw_store::BotStore::new(&layout.base);
    let deleted = store.delete(&name);
    // 即使数据目录清理失败、定义已删，也要先把注册表里已删除的 persona 摘掉。
    registry.reload(state.web_search().as_deref());
    match deleted {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("bot 不存在: {name}")),
        Err(e) => Err(e.to_string()),
    }
}

/// 群聊列表（轻量：不含日志与活动流）。
#[tauri::command]
pub async fn groups_list(state: State<'_, AppState>) -> Result<Vec<GroupDto>, String> {
    let layout = state.layout().ok_or("agent 尚未启动")?;
    Ok(rclaw_store::GroupStore::new(&layout.base)
        .list()
        .into_iter()
        .map(GroupDto::from)
        .collect())
}

/// 创建群聊（成员须为已注册 bot；2..=6 人）。
#[tauri::command]
pub async fn group_create(
    state: State<'_, AppState>,
    name: String,
    members: Vec<String>,
    web_members: Option<Vec<rclaw_store::WebMember>>,
) -> Result<GroupDto, String> {
    let (registry, _) = bot_components(&state)?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let store = rclaw_store::GroupStore::new(&layout.base);
    // 8 位十六进制随机 id：碰撞（≈2^-32）时重抽，不做静默覆盖。
    let mut id = String::new();
    for _ in 0..8 {
        let candidate: String = (0..8)
            .map(|_| {
                use rand::Rng;
                format!("{:x}", rand::thread_rng().gen::<u8>() & 0xf)
            })
            .collect();
        if store.get(&candidate).is_err() {
            id = candidate;
            break;
        }
    }
    let mut web_members = web_members.unwrap_or_default();
    // 免费模型成员必须在当前目录里，且档位/搜索按目录能力校验（不要求已登录）。
    if let Some(web) = state.slash().and_then(|slash| slash.web_models()) {
        for member in &mut web_members {
            let entry = web.resolve(&member.model).ok_or_else(|| {
                format!(
                    "免费模型「{}」不在当前目录",
                    rclaw_store::redact::safe_display_text(&member.label, "未知模型")
                )
            })?;
            if let Some(effort) = member
                .effort
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                if !entry.accepts_effort(effort) {
                    return Err(format!(
                        "{} 不支持档位 {}",
                        rclaw_store::redact::safe_display_text(&entry.label, "未知模型"),
                        rclaw_store::redact::safe_display_text(effort, "未知档位")
                    ));
                }
            }
            if member.search && !entry.web_search {
                return Err(format!(
                    "{} 未声明联网搜索能力",
                    rclaw_store::redact::safe_display_text(&entry.label, "未知模型")
                ));
            }
            member.effort = entry.normalize_effort(member.effort.as_deref());
            member.search = member.search && entry.web_search;
        }
    } else if !web_members.is_empty() {
        return Err("免费网页模型未启用".to_string());
    }
    let mut room = rclaw_store::GroupRoom::new_with_web(
        &id,
        &name,
        members,
        web_members,
        chrono::Utc::now().timestamp(),
    )
    .map_err(|e| e.to_string())?;
    for member in &room.members {
        if registry.get(member).is_none() {
            return Err(format!("成员 {member} 不是已注册的 bot"));
        }
    }
    store.create(&mut room).map_err(|e| e.to_string())?;
    Ok(GroupDto::from_room_with_history(&store, room))
}

/// 删除群聊（进行中的编排先拒绝）。以进程内登记为权威：崩溃残留的文件
/// running 标志不阻塞删除。
#[tauri::command]
pub async fn group_delete(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let layout = state.layout().ok_or("agent 尚未启动")?;
    // try_begin/end 包住删除：删除期间新编排无法启动，杜绝「删除后又被
    // 并发编排的收尾落盘复活」的竞态窗口。
    let Some(_guard) = state.group_runs.try_delete_guard(&id) else {
        return Err("该群聊有进行中的编排，请先取消或等待收敛".into());
    };
    let store = rclaw_store::GroupStore::new(&layout.base);
    store.delete(&id).map_err(|e| e.to_string())?;
    Ok(())
}

/// 重命名群聊（2026-12-09 问题 1）。与删除同一互斥：持登记槽位期间新编排
/// 无法启动；在途编排会被槽位占用拒绝——崩溃残留的文件 running 标志不阻塞
/// 改名（进程内登记才是权威，同 group_delete）。名称校验与 `GroupRoom::new`
/// 的 `validate_room_header` 对齐（trim 后 1..=40 字符）；配对码校验前置——
/// `group_create` 不查名字，但改名把房间变成发送/总结必然拒绝的状态没有意义，
/// 在改名时拦下并说明。
#[tauri::command]
pub async fn group_rename(
    state: State<'_, AppState>,
    id: String,
    name: String,
) -> Result<GroupDto, String> {
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let Some(_guard) = state.group_runs.try_delete_guard(&id) else {
        return Err("该群聊有进行中的编排，请先取消或等待收敛".into());
    };
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 40 {
        return Err("群聊名须为 1..=40 字符".to_string());
    }
    if rclaw_store::redact::contains_pairing_code_in_filename(name) {
        return Err(
            "群聊名包含多端同步配对码，已拦截；配对码请只在「设置 → 多端同步」中使用".to_string(),
        );
    }
    let store = rclaw_store::GroupStore::new(&layout.base);
    let mut room = store.get(&id).map_err(|e| e.to_string())?;
    let original_instance = room.instance_id.clone();
    room.name = name.to_string();
    // 持删除守卫后版本冲突只剩编排收尾的迟到保存这一极小窗口：**仅**对
    // 同一实例的版本冲突重读一次再提交（codex r1 P2）——已删、IO、实例
    // 变化（删除重建）等错误按原语义直接返回，绝不把旧请求的改名套到
    // 重建后的新群上。「已被其他操作修改」是 bots.rs write_cas 的版本冲突
    // 文案（自家错误串，改动该文案时同步这里）。
    if let Err(first) = store.save(&mut room) {
        if !first.to_string().contains("已被其他操作修改") {
            return Err(first.to_string());
        }
        let mut latest = store
            .get(&id)
            .map_err(|_| first)
            .map_err(|e| e.to_string())?;
        if latest.instance_id != original_instance {
            return Err(format!("群聊 {id} 已被删除重建，请刷新后重试"));
        }
        latest.name = name.to_string();
        store.save(&mut latest).map_err(|e| e.to_string())?;
        room = latest;
    }
    Ok(GroupDto::from_room_with_history(&store, room))
}

/// 群聊完整历史（转录 + 活动流）。
#[tauri::command]
pub async fn group_history(state: State<'_, AppState>, id: String) -> Result<GroupDto, String> {
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let store = rclaw_store::GroupStore::new(&layout.base);
    let room = store.get(&id).map_err(|e| e.to_string())?;
    Ok(GroupDto::from_room_with_history(&store, room))
}

/// 群聊历史向前翻页：返回 `before_seq` 之前的归档旧发言（升序）与新的分页元信息。
/// `instance_id` 由前端回传当前房间实例，删除重建后旧页请求被拒绝（不串房间）。
#[tauri::command]
pub async fn group_history_before(
    state: State<'_, AppState>,
    id: String,
    instance_id: Option<String>,
    before_seq: u64,
    limit: Option<u32>,
) -> Result<GroupHistoryPageDto, String> {
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let store = rclaw_store::GroupStore::new(&layout.base);
    let page = store
        .history_page_before(
            &id,
            instance_id.as_deref(),
            before_seq,
            limit.unwrap_or(200).clamp(1, 500) as usize,
        )
        .map_err(|e| e.to_string())?;
    Ok(GroupHistoryPageDto {
        lines: page.lines,
        oldest_seq: page.oldest_seq,
        has_older: page.has_older,
        retained_from: page.retained_from,
    })
}

/// C2：房间名称/席位名不能带配对码——群发送/总结/预览会把它们拼进提示词，
/// 旧记录无法自动清洗，按拒绝处理（设计 §4.1）。名称是任意文本（没有词边界保证），
/// 用去空白、不要求前置边界的文件名口径（R6 P0-03）。
///
/// 旧**行**文本不在这里拒绝：它们由 `summarize_transcript`/`web_room_projected_view`
/// 从材料中过滤（已有含码行只过滤、不阻塞整个房间）。
fn group_room_names_have_pairing_code(room: &rclaw_store::GroupRoom) -> bool {
    rclaw_store::redact::contains_pairing_code_in_filename(&room.name)
        || room
            .web_members
            .iter()
            .any(|member| rclaw_store::redact::contains_pairing_code_in_filename(&member.label))
        || room
            .members
            .iter()
            .any(|member| rclaw_store::redact::contains_pairing_code_in_filename(member))
}

/// 向群聊发送一条用户消息并触发一轮编排（结果经 `group` 事件推送）。
#[tauri::command]
pub async fn group_send(
    webview: tauri::Webview,
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    text: String,
) -> Result<(), String> {
    let (registry, router) = bot_components(&state)?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let groups = rclaw_store::GroupStore::new(&layout.base);
    // C2：配对码先于 `try_begin` 与用户行写入（设计 v20 §4.1）——纯付费房间同样拦：
    // 命中会作为用户行明文落盘。房间既有材料（名称/席位名/历史行）也一并检查，
    // 它们会进入成员与总结提示词。
    let room = groups.get(&id).map_err(|e| e.to_string())?;
    if rclaw_store::redact::contains_pairing_code_in_chat_text(&text)
        || group_room_names_have_pairing_code(&room)
    {
        return Err(
            "消息或房间名称包含多端同步配对码，已拦截；配对码请只在「设置 → 多端同步」中使用"
                .to_string(),
        );
    }
    // C2：只有含 Web 席位或 Web 行的房间才走免费网页入口门禁；纯付费房间不受影响。
    let web_involved = !room.web_members.is_empty()
        || room.lines.iter().any(|line| {
            line.source == "web" || (line.source.is_empty() && line.who.starts_with("web:"))
        });
    if web_involved {
        crate::c2_entry::require_entry(&webview)?;
    }
    // R8 P0-02：分类所用快照摘要随提交下传；内部受理与编排都必须消费同一版本。
    let snapshot_digest = crate::groups::room_snapshot_digest(&room);
    let slash = state.slash();
    let web = slash.as_ref().and_then(|slash| slash.web_models());
    crate::groups::group_send(
        app,
        &state.group_runs,
        &registry,
        &router,
        &groups,
        web,
        slash,
        &id,
        &text,
        &snapshot_digest,
    )
}

/// 更新群聊里某个免费模型成员的档位/搜索/显示名（§22.4「成员设置」）。
#[tauri::command]
pub async fn group_update_web_member(
    state: State<'_, AppState>,
    id: String,
    model: String,
    effort: Option<String>,
    search: Option<bool>,
    label: Option<String>,
) -> Result<GroupDto, String> {
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let store = rclaw_store::GroupStore::new(&layout.base);
    // 与编排/总结写房间共用登记槽：有进行中的编排时拒绝（避免收尾覆盖刚保存的设置）。
    let _guard = state
        .group_runs
        .try_delete_guard(&id)
        .ok_or_else(|| "该群有进行中的编排，请等待完成后再修改成员".to_string())?;
    let mut room = store.get(&id).map_err(|e| e.to_string())?;
    let web = state.slash().and_then(|slash| slash.web_models());
    if web.is_none() && !room.web_members.is_empty() {
        return Err("免费网页模型未启用，无法修改免费模型成员".to_string());
    }

    let Some(index) = room
        .web_members
        .iter()
        .position(|member| member.model == model)
    else {
        return Err("免费模型成员不存在".to_string());
    };

    // 档位/搜索：按当前目录校验并规范化（能力撤销时拒绝开启）。
    let mut next_effort: Option<Option<String>> = None;
    let mut next_search: Option<bool> = None;
    if let Some(web) = web {
        let entry = web.resolve(&model).ok_or_else(|| {
            format!(
                "模型 {} 不在当前目录",
                rclaw_store::redact::safe_display_text(&model, "未知模型")
            )
        })?;
        if let Some(effort) = effort.as_deref() {
            next_effort = Some(entry.normalize_effort(Some(effort)));
        }
        if let Some(search) = search {
            if search && !entry.web_search {
                return Err(format!(
                    "{} 未声明联网搜索能力",
                    rclaw_store::redact::safe_display_text(&entry.label, "未知模型")
                ));
            }
            next_search = Some(search && entry.web_search);
        }
    }
    // 显示名：1..=20 字符，房内唯一（bot 名与其它 web 成员都不重复）。
    let next_label = match label {
        Some(label) => {
            let label = label.trim().to_string();
            if label.is_empty() || label.chars().count() > 20 {
                return Err("显示名须为 1..=20 字符".to_string());
            }
            let lower = label.to_lowercase();
            let duplicate = room
                .members
                .iter()
                .any(|member| member.to_lowercase() == lower)
                || room
                    .web_members
                    .iter()
                    .enumerate()
                    .any(|(i, member)| i != index && member.label.to_lowercase() == lower);
            if duplicate {
                return Err(format!("显示名「{label}」在房内重复"));
            }
            Some(label)
        }
        None => None,
    };

    if let Some(member) = room.web_members.get_mut(index) {
        if let Some(effort) = next_effort {
            member.effort = effort;
        }
        if let Some(search) = next_search {
            member.search = search;
        }
        if let Some(label) = next_label {
            member.label = label;
        }
    }
    store.save(&mut room).map_err(|e| e.to_string())?;
    Ok(GroupDto::from_room_with_history(&store, room))
}

/// 「让某成员总结」：指定成员对房间讨论做一次总结发言（§20.4）。
#[tauri::command]
pub async fn group_summarize(
    webview: tauri::Webview,
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    member_id: String,
) -> Result<(), String> {
    let (registry, router) = bot_components(&state)?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let groups = rclaw_store::GroupStore::new(&layout.base);
    // C2：总结材料 = 房间名 + 席位名 + 过滤含码行后的全量转录；名称/席位名含码
    // 直接拒绝，转录由 `group_summary_material` 提供。
    // 因此按房间快照分类：含 Web 席位/Web 行的房间一律走入口门禁；纯付费房间照常。
    // `source` 缺省时按可信 `who=web:…` 判 Web 行（设计 v20 §4.4）。
    let room = groups.get(&id).map_err(|e| e.to_string())?;
    // C2：总结材料含房间名、席位名与原始行文本；命中配对码直接拒绝（先于
    // try_begin/活动记录/提示词派发）。
    if group_room_names_have_pairing_code(&room) {
        return Err("房间名称或席位名包含多端同步配对码，已拦截总结".to_string());
    }
    let web_involved = !room.web_members.is_empty()
        || room.lines.iter().any(|line| {
            line.source == "web" || (line.source.is_empty() && line.who.starts_with("web:"))
        });
    if web_involved {
        crate::c2_entry::require_entry(&webview)?;
    }
    // R8 P0-02：总结材料必须来自分类时的同一份房间快照。
    let snapshot_digest = crate::groups::room_snapshot_digest(&room);
    let slash = state.slash();
    let web = slash.as_ref().and_then(|slash| slash.web_models());
    crate::groups::group_summarize(
        app,
        &state.group_runs,
        &registry,
        &router,
        &groups,
        web,
        slash,
        &id,
        &member_id,
        &snapshot_digest,
    )
    .await
}

/// 群聊外发预览（§21.4/§27.6）：绑定房间、厂商、实际投影范围与账号代际。
#[derive(Debug, Clone, Serialize)]
pub struct GroupEgressPreviewDto {
    pub preview_id: String,
    pub vendor: String,
    pub vendor_label: String,
    pub messages: usize,
    pub chars: usize,
}

#[allow(dead_code)]
fn group_history_messages(room: &rclaw_store::GroupRoom) -> Vec<rclaw_core::Message> {
    let latest_user_seq = room
        .lines
        .iter()
        .rev()
        .find(|line| line.who == "user")
        .map(|line| line.seq)
        .unwrap_or(0);
    room.lines
        .iter()
        .filter(|line| {
            line.seq != latest_user_seq && matches!(line.source.as_str(), "user" | "bot" | "web")
        })
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|line| {
            let role = if line.source == "user" {
                rclaw_core::Role::User
            } else {
                rclaw_core::Role::Assistant
            };
            let mut message = rclaw_core::Message::plain(role, line.text.clone());
            message.id = line.seq as i64;
            message
        })
        .collect()
}

#[allow(dead_code)]
fn group_latest_question(room: &rclaw_store::GroupRoom) -> String {
    room.lines
        .iter()
        .rev()
        .find(|line| line.who == "user")
        .map(|line| line.text.clone())
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn group_egress_preview(
    state: State<'_, AppState>,
    webview: tauri::Webview,
    proof: String,
    id: String,
    vendor: String,
    purpose: Option<String>,
    draft: Option<String>,
    // 总结目标席位（R3 P1-02）：与确认/派发传同一个冻结 id。
    member_id: Option<String>,
) -> Result<GroupEgressPreviewDto, String> {
    crate::c2_entry::require_entry(&webview)?;
    crate::web_commands::require_proof(&webview, &proof)?;
    let slash = state.slash().ok_or("agent 尚未启动")?;
    let web = slash
        .web_models()
        .ok_or_else(|| "免费网页模型未启用".to_string())?;
    let vendor = rclaw_llm::web::WebVendor::from_id(&vendor).ok_or("未知厂商")?;
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let groups = rclaw_store::GroupStore::new(&layout.base);
    let room = groups.get(&id).map_err(|e| e.to_string())?;
    // C2：配对码先于预览写入（设计 v20 §4.1）：拟发正文与房间材料（名称/席位名/
    // 历史行会进入提示词）。
    if group_room_names_have_pairing_code(&room)
        || draft
            .as_deref()
            .is_some_and(rclaw_store::redact::contains_pairing_code_in_chat_text)
    {
        return Err(
            "消息或房间名称包含多端同步配对码，已拦截；配对码请只在「设置 → 多端同步」中使用"
                .to_string(),
        );
    }
    let summary = purpose.as_deref() == Some("summary");
    let summary_member = if summary {
        Some(
            member_id
                .clone()
                .ok_or_else(|| "缺少总结席位".to_string())?,
        )
    } else {
        None
    };
    let scope = if let Some(member_id) = summary_member.as_deref() {
        format!("{id}/summary/{member_id}/{}", vendor.id())
    } else {
        format!("{id}/{}", vendor.id())
    };
    // 成员轮与总结各用实际投影：成员=房间 40 条视图；总结=完整提示词（含房间名与
    // 目标标签，R3 P1-02）。
    let (history, question, messages, chars) = if let Some(member_id) = summary_member.as_deref() {
        let (lines, transcript, prompt) = crate::groups::group_summary_material(&room, member_id)?;
        (Vec::new(), prompt, lines, transcript.chars().count())
    } else {
        // 确认范围必须与真实首发一致：拟发正文在发送前追加为用户行、随后被投影
        // 排除。R6 P1-01：在房间副本上模拟这次追加（含 500 行裁剪），确认/预览
        // 与实际派发共用同一份「追加后」视图，避免确认一份注定被裁掉的最老行。
        let draft = draft.unwrap_or_default();
        let draft = draft.trim().to_string();
        if draft.is_empty() {
            return Err("请先输入要发送的内容".to_string());
        }
        let Some((history, _)) = crate::groups::web_room_projected_view(&room, &draft) else {
            return Err("房间还没有需要确认的历史".to_string());
        };
        let chars: usize = history
            .iter()
            .map(|message| {
                message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        rclaw_core::ContentBlock::Text { text } => Some(text.chars().count()),
                        _ => None,
                    })
                    .sum::<usize>()
            })
            .sum();
        let count = history.len();
        // r8-P2/r10-P2：展示计数按**各席真实投影**——current 用该席的真实指令
        // （房间名 + @标签 + 群聊规则，与派发一致），预算用该席模型；确认是
        // 外发同意书，展示各席范围的**最大值**（上界，覆盖任何一席的实际
        // 外发）。确认摘要链仍按完整房间视图（与派发核对一致），此处只影响
        // 展示。
        let mut max_count: Option<usize> = None;
        let mut max_chars: Option<usize> = None;
        let mut seats_seen = 0usize;
        for member in room.web_members.iter().filter(|m| m.vendor == vendor.id()) {
            seats_seen += 1;
            let Some(model) = web.resolve(&member.model) else {
                continue;
            };
            let seat_current = rclaw_core::Message::plain(
                rclaw_core::Role::User,
                crate::groups::web_member_current_text(&room.name, &member.label, &draft),
            );
            let projected =
                rclaw_llm::web::projection::project(rclaw_llm::web::projection::WebChatInput {
                    reference: &[],
                    history: &history,
                    current: &seat_current,
                    media: &[],
                    max_input_tokens: model
                        .context_length
                        .saturating_sub(model.max_tokens as usize)
                        .saturating_sub(512),
                    max_prompt_chars: rclaw_llm::web::projection::vendor_prompt_char_cap(vendor),
                });
            match projected {
                Ok(prompt) => {
                    max_count = Some(max_count.unwrap_or(0).max(prompt.history.len()));
                    max_chars = Some(
                        max_chars
                            .unwrap_or(0)
                            .max(prompt.plain_text().chars().count()),
                    );
                }
                // 任一席位投影失败（超限）：该席发不了——给具体原因，
                // 不再回退展示原始条数（那会「预览两条、实发一条」）。
                Err(error) => return Err(format!("无法计算外发范围：{error}；请精简讨论后重试")),
            }
        }
        match (max_count, max_chars) {
            (Some(c), Some(ch)) => (history, draft, c, ch),
            // 有席位但全部形成不了投影（模型下架等）→ 明确原因，不回退展示
            // 原始条数（r9-P2）。
            _ if seats_seen > 0 => {
                return Err(
                    "该厂商的席位无法形成可发送的投影（模型缺失或超出输入上限），请检查席位模型"
                        .to_string(),
                );
            }
            // 无席位（确认流程要求席位存在，理论不可达）→ 原计数。
            _ => (history, draft, count, chars),
        }
    };
    let history_digest = rclaw_llm::web::web_history_digest(&history);
    // 拟发正文的摘要：确认与派发绑定的就是这段字节。
    let question_digest = {
        use sha2::{Digest, Sha256};
        Sha256::digest(question.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    // 每席投影（R6）：同一厂商可能有多席，群聊规则里带各自 @label，摘要逐席冻结。
    let seats: Vec<(String, String)> = if summary {
        Vec::new()
    } else {
        room.web_members
            .iter()
            .filter(|member| member.vendor == vendor.id())
            .map(|member| {
                (
                    member.member_id(),
                    rclaw_llm::web::web_payload_digest(
                        &history_digest,
                        &crate::groups::web_member_current_text(
                            &room.name,
                            &member.label,
                            &question,
                        ),
                        &[],
                    ),
                )
            })
            .collect()
    };
    // 拟发正文将占用的行序号（群聊内不可复用，确认与派发都钉这一个）。
    let next_seq = if summary {
        None
    } else {
        Some(room.next_seq as i64)
    };
    let payload = rclaw_llm::web::web_payload_digest(&history_digest, &question, &[]);
    let fingerprint = web.account_fingerprint(vendor).unwrap_or_default();
    if fingerprint.is_empty() {
        // 空指纹无法证明「还是同一个人」：历史外发不得建立在未知身份上（R17-03）。
        return Err(format!(
            "{} 的账号身份无法确认，请重新登录后再试",
            vendor.label()
        ));
    }
    // r2-P0-2：群聊保持账号语义；清言旧网页凭据的账号指纹非空，但 glm::chat
    // 会按 login_source 实际改走游客 token——账号票面授权不得以游客身份外发。
    // 账号作用域要求手机凭据可用，旧网页凭据在外发预览前拒绝。
    if vendor == rclaw_llm::web::WebVendor::Glm && !web.has_app_account(vendor) {
        return Err(format!(
            "{} 的账号身份无法确认，请重新登录后再试",
            vendor.label()
        ));
    }
    let generation = web.generation(vendor);
    let preview_id = format!(
        "gp-{}-{}",
        chrono::Utc::now().timestamp_millis(),
        rand::random::<u32>()
    );
    slash
        .set_egress_preview(
            "group",
            &scope,
            &serde_json::json!({
                "preview_id": preview_id,
                "vendor": vendor.id(),
                "fingerprint": fingerprint,
                "generation": generation,
                "history_digest": history_digest,
                "history_len": history.len(),
                "history_seq": history
                    .iter()
                    .map(|message| message.id)
                    .collect::<Vec<_>>(),
                "question_seq": next_seq,
                "draft_digest": question_digest,
                "seats": seats.into_iter().collect::<std::collections::BTreeMap<_, _>>(),
                "payload_digest": payload,
                "member_id": summary_member.clone().unwrap_or_default(),
                "created_at": chrono::Utc::now().timestamp(),
            }),
        )
        .map_err(|error| error.to_string())?;
    Ok(GroupEgressPreviewDto {
        preview_id,
        vendor: vendor.id().to_string(),
        vendor_label: vendor.label().to_string(),
        messages,
        chars,
    })
}

#[allow(clippy::too_many_arguments)]
/// 确认向某厂商发送房间历史（首次派发 web 成员前的一次性确认）。
#[tauri::command]
pub async fn group_confirm_web_egress(
    state: State<'_, AppState>,
    webview: tauri::Webview,
    proof: String,
    id: String,
    vendor: String,
    preview_id: String,
    purpose: Option<String>,
    draft: Option<String>,
    // 总结目标席位（R3 P1-02）：必须与预览时同一个冻结 id。
    member_id: Option<String>,
) -> Result<(), String> {
    crate::c2_entry::require_entry(&webview)?;
    crate::web_commands::require_proof(&webview, &proof)?;
    let slash = state.slash().ok_or("agent 尚未启动")?;
    let web = slash
        .web_models()
        .ok_or_else(|| "免费网页模型未启用".to_string())?;
    let vendor = rclaw_llm::web::WebVendor::from_id(&vendor).ok_or("未知厂商")?;
    let summary = purpose.as_deref() == Some("summary");
    let summary_member = if summary {
        Some(
            member_id
                .clone()
                .ok_or_else(|| "缺少总结席位".to_string())?,
        )
    } else {
        None
    };
    let scope = if let Some(member_id) = summary_member.as_deref() {
        format!("{id}/summary/{member_id}/{}", vendor.id())
    } else {
        format!("{id}/{}", vendor.id())
    };
    // C2：确认（消费预览）之前先检查实际正文与房间材料（设计 v20 §4.1）。放在
    // `take_egress_preview` 之前，命中时预览仍可重新确认，且零外发绑定写入。
    let layout = state.layout().ok_or("agent 尚未启动")?;
    let groups = rclaw_store::GroupStore::new(&layout.base);
    let room = groups.get(&id).map_err(|e| e.to_string())?;
    if group_room_names_have_pairing_code(&room)
        || draft
            .as_deref()
            .is_some_and(rclaw_store::redact::contains_pairing_code_in_chat_text)
    {
        return Err(
            "消息或房间名称包含多端同步配对码，已拦截；配对码请只在「设置 → 多端同步」中使用"
                .to_string(),
        );
    }
    let Some(preview) = slash.take_egress_preview("group", &scope, &preview_id) else {
        return Err("房间外发预览已失效，请重新确认".to_string());
    };
    if preview.get("preview_id").and_then(|value| value.as_str()) != Some(preview_id.as_str()) {
        return Err("房间外发预览不匹配，请重新确认".to_string());
    }
    let created_at = preview
        .get("created_at")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    if chrono::Utc::now().timestamp() - created_at > 600 {
        return Err("房间外发预览已过期，请重新确认".to_string());
    }
    let draft = draft.unwrap_or_default();
    let draft = draft.trim().to_string();
    let (history, question) = if let Some(member_id) = summary_member.as_deref() {
        // 与预览/派发同一份完整提示词（房间名 + 目标标签 + 转录）。
        let (_, _, prompt) = crate::groups::group_summary_material(&room, member_id)?;
        (Vec::new(), prompt)
    } else {
        if draft.is_empty() {
            return Err("请先输入要发送的内容".to_string());
        }
        (
            // R6 P1-01：与预览同一份「模拟追加后」视图。
            crate::groups::web_room_projected_view(&room, &draft)
                .map(|(history, _)| history)
                .ok_or_else(|| "房间还没有需要确认的历史".to_string())?,
            draft,
        )
    };
    let history_digest = rclaw_llm::web::web_history_digest(&history);
    let payload = rclaw_llm::web::web_payload_digest(&history_digest, &question, &[]);
    let draft_digest = {
        use sha2::{Digest, Sha256};
        Sha256::digest(question.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    // 每席投影必须与预览时逐席一致（成员被增删/换模型都意味着重新确认）。
    let seats: Vec<(String, String)> = if summary {
        Vec::new()
    } else {
        room.web_members
            .iter()
            .filter(|member| member.vendor == vendor.id())
            .map(|member| {
                (
                    member.member_id(),
                    rclaw_llm::web::web_payload_digest(
                        &history_digest,
                        &crate::groups::web_member_current_text(
                            &room.name,
                            &member.label,
                            &question,
                        ),
                        &[],
                    ),
                )
            })
            .collect()
    };
    let seats_bound: Option<std::collections::BTreeMap<String, String>> = preview
        .get("seats")
        .and_then(|value| serde_json::from_value(value.clone()).ok());
    // 账号/代际/发布身份取同一份快照（R19-03）：确认写入发布身份，跨重启
    // 接管历史授权时用它证明仍是同一份持久凭据。
    let Some((credential_snapshot, generation)) = web.credential_snapshot(vendor) else {
        return Err("登录态已变化，请重新确认".to_string());
    };
    let fingerprint = rclaw_llm::web::catalog::account_fingerprint(vendor, &credential_snapshot);
    if fingerprint.is_empty() {
        return Err(format!(
            "{} 的账号身份无法确认，请重新登录后再试",
            vendor.label()
        ));
    }
    // r2-P0-2：同预览——清言账号作用域要求手机凭据可用（旧网页凭据实际
    // 以游客 token 发送）。
    if vendor == rclaw_llm::web::WebVendor::Glm && !web.has_app_account(vendor) {
        return Err(format!(
            "{} 的账号身份无法确认，请重新登录后再试",
            vendor.label()
        ));
    }
    let publish_id = rclaw_runtime::web_models::credential_publish_id(vendor, &credential_snapshot);
    let same = |field: &str, expected: &str| {
        preview
            .get(field)
            .and_then(|value| value.as_str())
            .unwrap_or("")
            == expected
    };
    let next_seq = if summary {
        None
    } else {
        Some(room.next_seq as i64)
    };
    let order_ok = summary
        || (preview.get("question_seq").and_then(|value| value.as_i64()) == next_seq
            && preview.get("draft_digest").and_then(|value| value.as_str())
                == Some(draft_digest.as_str()));
    let seats_ok = summary || seats_bound.as_ref() == Some(&seats.iter().cloned().collect());
    let member_ok = summary_member
        .as_deref()
        .map(|member_id| same("member_id", member_id))
        .unwrap_or(true);
    if !same("vendor", vendor.id())
        || !same("fingerprint", &fingerprint)
        || !same("history_digest", &history_digest)
        || !same("payload_digest", &payload)
        || preview.get("generation").and_then(|value| value.as_u64()) != Some(generation)
        || !order_ok
        || !seats_ok
        || !member_ok
    {
        return Err("预览后房间内容或账号已变化，请重新确认".to_string());
    }
    // 绑定键：成员={room}，总结={room}/summary/{member_id}（confirm 内部再拼 vendor）。
    // 目标席位进入键：同厂商的另一个席位不能共用这次确认（R3 P1-02）。
    let binding_scope = if summary {
        format!(
            "{id}/summary/{}",
            summary_member.as_deref().unwrap_or_default()
        )
    } else {
        id.clone()
    };
    // 绑定写入走**同一厂商闸门**（R20-03）：确认与入轮/派发共享代际，
    // 期间换号/轮换/进屏障即拒绝（不留下与入轮快照不一致的绑定）。
    let write = web.commit_with(vendor, generation, || {
        slash.confirm_web_egress_full(
            "group",
            &binding_scope,
            vendor,
            &preview_id,
            &fingerprint,
            generation,
            &history_digest,
            history.len(),
            &payload,
            // 群聊的确认暂不共享「单轮投影摘要」（R6 单独处理）；空串表示未绑定。
            "",
            preview
                .get("history_seq")
                .and_then(|value| value.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_i64())
                        .collect::<Vec<_>>()
                })
                .as_deref(),
            next_seq,
            &draft_digest,
            Some(seats.as_slice()),
            // 群聊按席位/序号/正文绑定，不按票据 send_id（B06 单聊语义）。
            "",
            &publish_id,
            // 总结席位：同一个厂商的另一个席位不能共用这次确认（R3 P1-02）。
            summary_member.as_deref().unwrap_or(""),
            // 群聊席位没有单聊预览的会话行身份。
            None,
        )
    });
    match write {
        Some(result) => result?,
        None => return Err("登录态已变化，请重新确认".to_string()),
    }
    Ok(())
}

/// 取消进行中的群聊编排：置取消令牌（轮间检查）+ 向正在执行的成员轮会话
/// 投递 /cancel（立即打断长 turn，不必等到 600s 超时）。
#[tauri::command]
pub async fn group_cancel(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let cancelled = state.group_runs.cancel(&id);
    // 取消只由编排器下发一次静默控制帧（成员轮 timeout/取消路径），
    // 这里不再额外投递用户 `/cancel`（避免重复取消与用户命令回执）。
    let _ = &app;
    if cancelled {
        Ok(())
    } else {
        Err("该群聊当前没有进行中的编排".into())
    }
}

// ---------------------------------------------------------------------------
// 技能运行面：会话内嵌媒体读取、脚本审批、技能配置编辑。
// ---------------------------------------------------------------------------

/// 会话内嵌图片载荷（前端以 data URL 渲染）。
#[derive(Debug, Serialize)]
pub struct MediaPayload {
    pub mime: String,
    pub base64: String,
    /// 这份数据是不是「按对象核对过的字节」。核不了时按老行为读路径出图，这时是
    /// `false`——界面不能把「读到了」当成「核对通过」（别撤掉「内容对不上」的标记）。
    pub verified: bool,
    /// 字节 SHA-256（64 位 hex，小写）。只有内置文档阅读器的 `media_doc_read`
    /// 返回：作为「读时哈希」交给前端，保存（`media_doc_write`）时回传做并发
    /// 写校验——编辑期间文件被 agent/其它程序改写就拒绝落盘。其它载荷不携带。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// 仅 `media_doc_read` 的普通工作区文档返回：当前文件系统是否支持安全原子
    /// 交换保存（Android 旧 API/不支持 RENAME_EXCHANGE 的卷为 false，阅读器应
    /// 保持只读，避免进入编辑后保存必失败）。其它载荷不携带。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writable: Option<bool>,
    /// 仅 `media_doc_read` 的普通工作区文档返回：打开时读到的文件对象身份。
    /// 保存（`media_doc_write` / Android 任务窗 meta）必须原样回传，保存时
    /// 要求当前对象身份与打开时一致（防字节相同的替换对象被旧编辑器覆盖）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// 本次读取命中的工作区根（项目工作目录或存储根，绝对路径）。只有
    /// `media_doc_read` 返回：保存（`media_doc_write`）回传它把写回钉死在
    /// 同一棵树——双根下两树同名同内容的文件，哈希校验无法区分，只有根身份
    /// 能防「读 A 树写 B 树」（codex R1 P1-03）。由 Rust 产出，前端不得指定；
    /// 保存侧仍会校验它确实属于该会话的候选根集合。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// 实际命中的完整工作区相对路径（`media_doc_read` 的本地读取返回：精确
    /// 命中 = 请求路径原样；技能包短路径兜底命中 = `skills/<技能>/<path>`）。
    /// 前端保存（`media_doc_write`）与系统打开（`open_media`）回传它——后端
    /// 只做精确解析，不再重新搜索（防止读后新增同名文件导致「读 A 写 B」，
    /// codex 方案评审 P1）。blob 对象分支不携带。
    // serde 字段名与前端 MediaPayload.resolvedPath 对齐（codex R1 P0-01：结构体
    // 无 rename 时序列化键是 snake_case 的 `resolved_path`，前端读不到）。
    #[serde(rename = "resolvedPath", skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
}

const MEDIA_MAX_BYTES: u64 = 25 * 1024 * 1024;
const MEDIA_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];

/// 预览图长边上限（2K 屏的 1x 显示足够；放大看原图由前端按需加载全图）。
const MEDIA_PREVIEW_MAX_EDGE: u32 = 1440;
/// 预览解码时允许的原图最大宽/高与像素缓冲分配上限。image 默认只有 512 MiB 的分配
/// 上限、无宽高上限：一张 100 KB 的 11000×11000 纯色 PNG 会先申请 ~480 MB 的 RGBA
/// 缓冲，Android 上会被 LMK 直接杀掉整个进程。前端对会话里每个图片标记都会自动请求预览。
const MEDIA_DECODE_MAX_EDGE: u32 = 8192;
const MEDIA_DECODE_MAX_ALLOC: u64 = 128 * 1024 * 1024;
/// 未核对预览的磁盘缓存目录（相对数据根）：只是画面复用，**不代表核对通过**。核对过的
/// 预览不落盘（见 [`PREVIEW_MEMORY`]）——磁盘文件谁都能改，拿它当「核对过的字节」的
/// 预览就是假的。
const MEDIA_PREVIEW_CACHE_DIR: &str = "cache/preview";

/// 核对过的预览的进程内缓存：键是内容地址，值是编码好的缩略图。由这次核对过的输入
/// 生成，进程退出即失效（磁盘上的缓存文件可能被别的进程改写，不能承担 `verified`）。
static PREVIEW_MEMORY: std::sync::Mutex<Vec<(String, &'static str, Vec<u8>)>> =
    std::sync::Mutex::new(Vec::new());
/// 进程内预览缓存的总字节上限。
const PREVIEW_MEMORY_BUDGET: usize = 16 * 1024 * 1024;

/// 记一份核对过的预览（同一键先删再追加；超预算的条目直接不记，先丢最旧的腾地方）。
fn remember_memory_preview(key: &str, mime: &'static str, bytes: &[u8]) {
    // 单条就超过预算的（很小的原图也可能上 MB）：记进去会把整个缓存挤空，不记。
    if bytes.len() > PREVIEW_MEMORY_BUDGET {
        return;
    }
    let Ok(mut cache) = PREVIEW_MEMORY.lock() else {
        return;
    };
    cache.retain(|(known, _, _)| known != key);
    let mut total: usize = cache.iter().map(|(_, _, bytes)| bytes.len()).sum();
    while total + bytes.len() > PREVIEW_MEMORY_BUDGET && !cache.is_empty() {
        let (_, _, dropped) = cache.remove(0);
        total = total.saturating_sub(dropped.len());
    }
    cache.push((key.to_string(), mime, bytes.to_vec()));
}

/// 取一份核对过的预览（命中挪到队尾）。
fn read_memory_preview(key: &str) -> Option<(Vec<u8>, &'static str)> {
    let mut cache = PREVIEW_MEMORY.lock().ok()?;
    let at = cache.iter().position(|(known, _, _)| known == key)?;
    let entry = cache.remove(at);
    let found = (entry.2.clone(), entry.1);
    cache.push(entry);
    Some(found)
}

/// 生成（带磁盘缓存）媒体的屏幕级预览图：大图解码后按长边缩到上限再编码
/// JPEG，避免前端解码 12MP 原图（真机实测 4032×3024 全图解码 + 光栅 2~3s，
/// 是会话里点开图片卡顿的根因）。缓存键 = 路径 + 文件大小 + mtime 的哈希，
/// 文件更新自动失效；GIF（动画丢帧）与小图（长边不超上限）原样返回不重编码。
/// 带会话上下文的媒体读取：给了 `chat_id`/`blob` 就按对象核对一下这个文件——内联卡
/// 与画廊都是按路径读的，清单核对过之后文件仍可能被别的程序改写，读之前再对它一次。
/// 没有登记、读不出密钥时核不了，按老行为继续。
#[cfg_attr(target_os = "android", allow(dead_code))]
async fn check_media_read(
    state: &AppState,
    chat_id: Option<String>,
    blob: Option<String>,
    path: &str,
    fresh: bool,
) -> Result<Option<String>, String> {
    let (Some(chat_id), Some(blob)) = (chat_id, blob) else {
        return Ok(None);
    };
    let Some(engine) = state.sync() else {
        return Ok(None);
    };
    let check_path = path.to_string();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        engine.check_attachment_read(CHANNEL_DESKTOP, &chat_id, &blob, &check_path, fresh)
    })
    .await
    .map_err(|e| format!("核对附件失败: {e}"))?;
    match outcome {
        rclaw_sync::AttachmentReadCheck::Verified { pin } => Ok(Some(pin)),
        rclaw_sync::AttachmentReadCheck::Unverifiable => Ok(None),
        rclaw_sync::AttachmentReadCheck::Mismatch => {
            Err("这份文件已经不是这条消息引用的那一份了（可能被就地改写过）".into())
        }
    }
}

/// 只看摘要缓存的核对（不读文件）：海报帧用。
async fn check_media_read_cached(
    state: &AppState,
    chat_id: Option<String>,
    blob: Option<String>,
    path: &str,
) -> Result<Option<String>, String> {
    let (Some(chat_id), Some(blob)) = (chat_id, blob) else {
        return Ok(None);
    };
    let Some(engine) = state.sync() else {
        return Ok(None);
    };
    let check_path = path.to_string();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        engine.check_attachment_read_cached(CHANNEL_DESKTOP, &chat_id, &blob, &check_path)
    })
    .await
    .map_err(|e| format!("核对附件失败: {e}"))?;
    match outcome {
        rclaw_sync::AttachmentReadCheck::Verified { pin } => Ok(Some(pin)),
        rclaw_sync::AttachmentReadCheck::Unverifiable => Ok(None),
        rclaw_sync::AttachmentReadCheck::Mismatch => {
            Err("这份文件已经不是这条消息引用的那一份了（可能被就地改写过）".into())
        }
    }
}

#[cfg_attr(target_os = "android", allow(dead_code))]
async fn verify_media_read(
    state: &AppState,
    chat_id: Option<String>,
    blob: Option<String>,
    path: &str,
    fresh: bool,
) -> Result<(), String> {
    check_media_read(state, chat_id, blob, path, fresh)
        .await
        .map(|_| ())
}

#[tauri::command]
pub async fn media_preview(
    state: State<'_, AppState>,
    path: String,
    chat_id: Option<String>,
    blob: Option<String>,
) -> Result<MediaPayload, String> {
    let home = state.home.clone();
    // 同步附件：读到内存里、核对过的那份字节直接拿去编码（不再「核对路径 → 重新打开
    // 路径」）。核不了（没有登记/密钥）时按老行为走路径。
    let verified = match (chat_id.clone(), blob.clone(), state.sync()) {
        (Some(chat_id), Some(blob), Some(engine)) => {
            let source = path.clone();
            let outcome = tauri::async_runtime::spawn_blocking(move || {
                engine.read_attachment_bytes(
                    CHANNEL_DESKTOP,
                    &chat_id,
                    &blob,
                    &source,
                    MEDIA_MAX_BYTES,
                )
            })
            .await
            .map_err(|e| format!("读取媒体任务失败: {e}"))?;
            match outcome {
                rclaw_sync::AttachmentBytes::Bytes(bytes) => Some(bytes),
                rclaw_sync::AttachmentBytes::TooLarge => {
                    return Err(format!(
                        "媒体超过大小上限（{} MB）",
                        MEDIA_MAX_BYTES / 1024 / 1024
                    ))
                }
                rclaw_sync::AttachmentBytes::Rejected => {
                    return Err("这份文件已经不是这条消息引用的那一份了（可能被就地改写过）".into())
                }
                // 核对读取暂时失败：不退回按路径重读（重读时路径可能已经换成
                // 另一份文件，显示出来的就不是这条消息引用的内容了）。
                rclaw_sync::AttachmentBytes::Failed => {
                    return Err("读取媒体失败（权限或 I/O），稍后再试".into())
                }
                rclaw_sync::AttachmentBytes::Unverifiable => None,
            }
        }
        _ => None,
    };
    // 核对过的同步附件：预览缓存的键带上对象名（内容寻址）——同一个路径上换成同长度、
    // 同一秒写下的另一个版本时，不能拿到旧缩略图。
    let seed = blob.map(|blob| format!("sync-blob:{blob}"));
    tauri::async_runtime::spawn_blocking(move || {
        media_preview_blocking(&home, &path, seed, verified)
    })
    .await
    .map_err(|e| format!("生成预览任务失败: {e}"))?
}

fn media_preview_blocking(
    home: &std::path::Path,
    path: &str,
    seed: Option<String>,
    verified: Option<Vec<u8>>,
) -> Result<MediaPayload, String> {
    if path.contains("..") || path.contains('\\') || path.starts_with('/') {
        return Err("非法媒体路径".into());
    }
    let extension = path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !MEDIA_EXTENSIONS.contains(&extension.as_str()) {
        return Err(format!("不支持的媒体类型: {extension}"));
    }
    let cache_seed = seed.unwrap_or_else(|| path.to_string());
    if let Some(bytes) = verified {
        return image_preview_bytes(&bytes, &cache_seed, &extension);
    }
    let root = home.join("agent");
    let full = root
        .join(path)
        .canonicalize()
        .map_err(|e| format!("媒体文件不存在: {e}"))?;
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("工作区不可用: {e}"))?;
    if !full.starts_with(&root_canon) {
        return Err("媒体路径越出工作区".into());
    }
    image_preview_payload(home, &full, &cache_seed, &extension)
}

/// 由「核对过的字节」出预览：字节已经和登记的对象对过，缓存键只按对象名（内容寻址），
/// 不再掺路径的 mtime——路径上换成了同长度的另一个文件也影响不到这份内容。
fn image_preview_bytes(
    bytes: &[u8],
    cache_seed: &str,
    extension: &str,
) -> Result<MediaPayload, String> {
    if bytes.len() as u64 > MEDIA_MAX_BYTES {
        return Err(format!(
            "媒体超过大小上限（{} MB）",
            MEDIA_MAX_BYTES / 1024 / 1024
        ));
    }
    let mime = match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/gif",
    };
    if mime == "image/gif" {
        return Ok(MediaPayload {
            mime: mime.into(),
            base64: encode_base64(bytes),
            verified: true,
            writable: None,
            sha256: None,
            workspace: None,
            identity: None,
            resolved_path: None,
        });
    }
    let key: String = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(cache_seed.as_bytes());
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update([b'p']);
        hasher.finalize()[..12]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    // 同一份内容已经算过就直接用（重开会话、画廊来回滑不重解码）。只认进程内缓存：
    // 磁盘上的缩略图可能被别的进程改写，不能承担「核对过」的说法。
    if let Some((cached, cache_mime)) = read_memory_preview(&key) {
        return Ok(MediaPayload {
            mime: cache_mime.into(),
            base64: encode_base64(&cached),
            verified: true,
            writable: None,
            sha256: None,
            workspace: None,
            identity: None,
            resolved_path: None,
        });
    }
    let (encoded, out_mime) = match encode_preview(bytes)? {
        // 原图已足够小：原样返回。MIME 取本次引用的扩展名（同一份内容引用成不同后缀
        // 时不能借别的后缀的 MIME），也不进缓存——缓存键里没有后缀。
        None => {
            return Ok(MediaPayload {
                mime: mime.into(),
                base64: encode_base64(bytes),
                verified: true,
                writable: None,
                sha256: None,
                workspace: None,
                identity: None,
                resolved_path: None,
            })
        }
        Some((encoded, out_mime)) => (encoded, out_mime),
    };
    remember_memory_preview(&key, out_mime, &encoded);
    Ok(MediaPayload {
        mime: out_mime.into(),
        base64: encode_base64(&encoded),
        verified: true,
        writable: None,
        sha256: None,
        workspace: None,
        identity: None,
        resolved_path: None,
    })
}

/// 预览图的核心：`full` 是调用方已经校验过的图片文件，`extension` 是它的小写扩展名
/// （在 [`MEDIA_EXTENSIONS`] 里），`cache_seed` 参与缓存键——工作区文件用相对路径，同步
/// 缓存里的文件快照用附件对象名（`commands::sync`）。缓存一律落在工作区的预览缓存目录。
fn image_preview_payload(
    home: &std::path::Path,
    full: &std::path::Path,
    cache_seed: &str,
    extension: &str,
) -> Result<MediaPayload, String> {
    let meta = std::fs::metadata(full).map_err(|e| format!("读取媒体失败: {e}"))?;
    if meta.len() > MEDIA_MAX_BYTES {
        return Err(format!(
            "媒体超过大小上限（{} MB）",
            MEDIA_MAX_BYTES / 1024 / 1024
        ));
    }
    let mime = match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/gif",
    };
    let original = std::fs::read(full).map_err(|e| format!("读取媒体失败: {e}"))?;

    // GIF 帧序列会被单帧解码丢掉动画：原样返回。
    if mime == "image/gif" {
        return Ok(MediaPayload {
            mime: mime.into(),
            base64: encode_base64(&original),
            verified: false,
            writable: None,
            sha256: None,
            workspace: None,
            identity: None,
            resolved_path: None,
        });
    }

    // 缓存命中（键含 mtime+大小，文件更新自动失效）。
    let mtime = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let key: String = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(cache_seed.as_bytes());
        hasher.update(meta.len().to_le_bytes());
        hasher.update(mtime.to_le_bytes());
        hasher.finalize()[..12]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let cache_dir = home.join(MEDIA_PREVIEW_CACHE_DIR);
    // 无 alpha → .jpg，带 alpha → .png（JPEG 无透明）：读缓存两种后缀都试，
    // 否则透明图永远不命中、每次打开都重新解码整张原图。
    let cache_base = cache_dir.join(&key);
    if let Some((cached, cache_mime)) = read_preview_cache(&cache_base) {
        return Ok(MediaPayload {
            mime: cache_mime.into(),
            base64: encode_base64(&cached),
            verified: false,
            writable: None,
            sha256: None,
            workspace: None,
            identity: None,
            resolved_path: None,
        });
    }

    image_preview_encode(home, &original, &key, mime, false)
}

/// 读预览缓存：缓存文件名旁边记着内容的 SHA-256（`.sha` 后缀），对得上才算数。缓存是
/// 派生物，被本机程序改写过就不能再当成「这份内容」的预览——否则调用方标出去的
/// `verified` 会是假的。
fn read_preview_cache(cache_base: &std::path::Path) -> Option<(Vec<u8>, &'static str)> {
    for (extension, mime) in [("jpg", "image/jpeg"), ("png", "image/png")] {
        let path = cache_base.with_extension(extension);
        let (Ok(bytes), Ok(sidecar)) = (
            std::fs::read(&path),
            std::fs::read_to_string(path.with_extension(format!("{extension}.sha"))),
        ) else {
            continue;
        };
        if rclaw_sync::crypto::sha256_hex(&bytes) == sidecar.trim() {
            return Some((bytes, mime));
        }
    }
    None
}

/// 写预览缓存与它的内容摘要（摘要后写：读的一方要求两者对得上，先写摘要会让读到的
/// 旧内容配上新摘要）。
///
/// 先写同目录的临时文件（不跟随链接、必须新建），写完再改名到正式名字：读的一方要么
/// 看不到、要么看到完整的一份。
fn write_preview_cache(path: &std::path::Path, bytes: &[u8]) {
    fn publish(path: &std::path::Path, bytes: &[u8]) {
        let tmp = path.with_extension(format!(
            "{}.tmp-{}",
            path.extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("bin"),
            rclaw_sync::ids::random_hex::<4>()
        ));
        let write = open_for_write_nofollow(&tmp, true).and_then(|mut file| {
            use std::io::Write as _;
            file.write_all(bytes)
        });
        if let Err(e) = write {
            let _ = std::fs::remove_file(&tmp);
            tracing::debug!("预览缓存写不上: {e}");
            return;
        }
        // Windows 上 rename 不覆盖已有文件：先删一次（缓存被并发读到最多是重新编码）。
        let _ = std::fs::remove_file(path);
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            tracing::debug!("预览缓存发布失败: {e}");
        }
    }
    publish(path, bytes);
    let digest = rclaw_sync::crypto::sha256_hex(bytes);
    if let Some(extension) = path.extension().and_then(|ext| ext.to_str()) {
        let sidecar = path.with_extension(format!("{extension}.sha"));
        publish(&sidecar, digest.as_bytes());
    }
}

/// 解码 → 缩到上限 → 编码。长边本就不超上限时返回 `None`（原图已足够小，原样返回，
/// 不重编码损质量）；否则返回（编码后的字节, MIME）。
fn encode_preview(original: &[u8]) -> Result<Option<(Vec<u8>, &'static str)>, String> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MEDIA_DECODE_MAX_EDGE);
    limits.max_image_height = Some(MEDIA_DECODE_MAX_EDGE);
    limits.max_alloc = Some(MEDIA_DECODE_MAX_ALLOC);
    let mut reader = image::ImageReader::new(std::io::Cursor::new(original))
        .with_guessed_format()
        .map_err(|e| format!("识别图片格式失败: {e}"))?;
    reader.limits(limits);
    let img = reader.decode().map_err(|e| match e {
        // 解码上限（宽高或内存预算）不是文件坏了：统一报「超过预览解码限制」，
        // 界面不给无意义的重试。
        image::ImageError::Limits(_) => "图片超过预览解码限制".to_string(),
        other => format!("解码图片失败: {other}"),
    })?;
    if img.width() <= MEDIA_PREVIEW_MAX_EDGE && img.height() <= MEDIA_PREVIEW_MAX_EDGE {
        return Ok(None);
    }
    let thumb = img.thumbnail(MEDIA_PREVIEW_MAX_EDGE, MEDIA_PREVIEW_MAX_EDGE);
    // 带 alpha 的缩略图编码 PNG（JPEG 无透明，会衬黑底）；缓存后缀同步跟随。
    let has_alpha = thumb.color().has_alpha();
    let mut encoded = Vec::new();
    if has_alpha {
        let encoder = image::codecs::png::PngEncoder::new(&mut encoded);
        thumb
            .write_with_encoder(encoder)
            .map_err(|e| format!("编码预览失败: {e}"))?;
    } else {
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 82);
        thumb
            .write_with_encoder(encoder)
            .map_err(|e| format!("编码预览失败: {e}"))?;
    }
    Ok(Some((
        encoded,
        if has_alpha { "image/png" } else { "image/jpeg" },
    )))
}

/// 未核对预览的磁盘缓存版：解码 → 缩到上限 → 编码并写缓存（键 `key`）。
fn image_preview_encode(
    home: &std::path::Path,
    original: &[u8],
    key: &str,
    mime: &str,
    verified: bool,
) -> Result<MediaPayload, String> {
    let Some((encoded, out_mime)) = encode_preview(original)? else {
        return Ok(MediaPayload {
            mime: mime.into(),
            base64: encode_base64(original),
            verified,
            writable: None,
            sha256: None,
            workspace: None,
            identity: None,
            resolved_path: None,
        });
    };
    let cache_dir = home.join(MEDIA_PREVIEW_CACHE_DIR);
    let cache_path = cache_dir
        .join(key)
        .with_extension(if out_mime == "image/png" {
            "png"
        } else {
            "jpg"
        });
    let _ = std::fs::create_dir_all(&cache_dir);
    write_preview_cache(&cache_path, &encoded); // 缓存写失败只影响下次，不挡返回
    Ok(MediaPayload {
        mime: out_mime.into(),
        base64: encode_base64(&encoded),
        verified,
        writable: None,
        sha256: None,
        workspace: None,
        identity: None,
        resolved_path: None,
    })
}

/// 读取 agent 工作区内的媒体文件（相对 `agent/` 的路径，如 `media/x.png`），
/// 供会话流内嵌预览。路径校验：归一后必须仍位于 `agent/` 之内。
#[tauri::command]
pub async fn media_base64(
    state: State<'_, AppState>,
    path: String,
    chat_id: Option<String>,
    blob: Option<String>,
) -> Result<MediaPayload, String> {
    // 同步附件：读到内存里、核对过的那份字节直接编码（同一次读里算的摘要）。
    if let (Some(chat_id), Some(blob), Some(engine)) = (chat_id.clone(), blob.clone(), state.sync())
    {
        let source = path.clone();
        let outcome = tauri::async_runtime::spawn_blocking(move || {
            engine.read_attachment_bytes(CHANNEL_DESKTOP, &chat_id, &blob, &source, MEDIA_MAX_BYTES)
        })
        .await
        .map_err(|e| format!("读取媒体任务失败: {e}"))?;
        match outcome {
            rclaw_sync::AttachmentBytes::Bytes(bytes) => {
                let mime = media_mime(&path)?;
                return Ok(MediaPayload {
                    mime: mime.into(),
                    base64: encode_base64(&bytes),
                    verified: true,
                    writable: None,
                    sha256: None,
                    workspace: None,
                    identity: None,
                    resolved_path: None,
                });
            }
            rclaw_sync::AttachmentBytes::TooLarge => {
                return Err(format!(
                    "媒体超过大小上限（{} MB）",
                    MEDIA_MAX_BYTES / 1024 / 1024
                ))
            }
            rclaw_sync::AttachmentBytes::Rejected => {
                return Err("这份文件已经不是这条消息引用的那一份了（可能被就地改写过）".into())
            }
            // 核对读取暂时失败：不退回按路径重读（理由同上），报可重试错误。
            rclaw_sync::AttachmentBytes::Failed => {
                return Err("读取媒体失败（权限或 I/O），稍后再试".into())
            }
            rclaw_sync::AttachmentBytes::Unverifiable => {}
        }
    }
    // 最大 25MB 的同步读 + 编码挪到阻塞线程池（与同文件其他命令一致），
    // 避免卡住 Tauri 命令线程（低端安卓设备上明显）。
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || media_base64_blocking(&home, &path))
        .await
        .map_err(|e| format!("读取媒体任务失败: {e}"))?
}

/// 扩展名 → MIME（只认预览支持的图片类型）。
fn media_mime(path: &str) -> Result<&'static str, String> {
    let extension = path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !MEDIA_EXTENSIONS.contains(&extension.as_str()) {
        return Err(format!("不支持的媒体类型: {extension}"));
    }
    Ok(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/gif",
    })
}

fn media_base64_blocking(home: &std::path::Path, path: &str) -> Result<MediaPayload, String> {
    if path.contains("..") || path.contains('\\') || path.starts_with('/') {
        return Err("非法媒体路径".into());
    }
    let extension = path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !MEDIA_EXTENSIONS.contains(&extension.as_str()) {
        return Err(format!("不支持的媒体类型: {extension}"));
    }
    let root = home.join("agent");
    let full = root.join(path);
    // 归一后必须在 agent/ 之内（防符号链接/相对段逃逸）。
    let full = full
        .canonicalize()
        .map_err(|e| format!("媒体文件不存在: {e}"))?;
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("工作区不可用: {e}"))?;
    if !full.starts_with(&root_canon) {
        return Err("媒体路径越出工作区".into());
    }
    let meta = std::fs::metadata(&full).map_err(|e| format!("读取媒体失败: {e}"))?;
    if meta.len() > MEDIA_MAX_BYTES {
        return Err(format!(
            "媒体超过大小上限（{} MB）",
            MEDIA_MAX_BYTES / 1024 / 1024
        ));
    }
    let mime = match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/gif",
    };
    let bytes = std::fs::read(&full).map_err(|e| format!("读取媒体失败: {e}"))?;
    Ok(MediaPayload {
        mime: mime.into(),
        base64: encode_base64(&bytes),
        verified: false,
        writable: None,
        sha256: None,
        workspace: None,
        identity: None,
        resolved_path: None,
    })
}

/// 标准库没有 base64：手写编码（3 字节 → 4 字符）。
fn encode_base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// 内置文档阅读器支持的格式（md 文本 + xlsx 工作簿）；其余扩展名仍走 open_media
/// 交系统应用。
const DOC_EXTENSIONS: [&str; 4] = ["md", "markdown", "xlsx", "xls"];

/// 扩展名 → MIME（只认内置阅读器支持的文档类型）。
fn doc_mime(path: &str) -> Result<&'static str, String> {
    let extension = path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !DOC_EXTENSIONS.contains(&extension.as_str()) {
        return Err(format!("不支持的文档类型: {extension}"));
    }
    Ok(match extension.as_str() {
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "xls" => "application/vnd.ms-excel",
        _ => "text/markdown",
    })
}

/// 文档卡候选工作区根（项目工作目录的读侧对齐，v2.8.82 真机实测修复）：turn
/// 侧在会话归属配置了工作目录的项目时把整个 turn 切到项目目录——agent 写的
/// `reports/…` 落在那棵树；读侧若仍锚存储根，项目会话的文档卡全部「文件不
/// 存在」（os error 2）。与 turn 同口径解析（`rclaw_runtime::turn::
/// validate_workspace_hint` 同一把校验），返回按优先序的候选根：
/// - 归属项目且目录有效：[项目根, 存储根]——项目会话的卡可能同时引用两棵树
///   （turn 写进项目目录的报告，与存储沙箱的 media/… 附件）；
/// - 未归属 / 纯分组 / 已存目录值非法（turn 侧落存储）：[存储根]；
/// - 归属项目但目录失效：明确报错——turn 侧此时是 Unavailable（工具被禁写），
///   两棵树都没有文件，静默回落只会给出误导性 ENOENT；
/// - DB 错误：明确报错（fail-closed，与 runtime 把 Err 归一 Unavailable 同哲学）；
/// - 无会话上下文 / agent 未启动：[存储根]（升级前行为）。
///
/// DB 查询与目录物理校验（canonicalize / is_dir）都在阻塞池——断开的网络盘
/// 不得占住 worker（与 turn 侧 R3-P3-05 同理由）。
async fn doc_workspace_roots(
    state: &AppState,
    chat_id: Option<&str>,
) -> Result<Vec<std::path::PathBuf>, String> {
    let storage_root = storage_workspace_root(&state.home);
    let Some(chat_id) = chat_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return Ok(vec![storage_root]);
    };
    let Some(session) = state.session() else {
        // agent 未启动：无从查归属，按存储根（与升级前行为一致）。
        return Ok(vec![storage_root]);
    };
    // P2-06（codex R5）：Layout::base 全项目语义 = agent 根（存储根），不是
    // 数据根 home——回退构造传存储根（canonical），否则合法项目目录会被误判
    // 为「在存储子树内」而拒绝。
    let layout = state
        .layout()
        .unwrap_or_else(|| rclaw_store::fs::Layout::new(&storage_root));
    let chat_id = chat_id.to_string();
    let source = tauri::async_runtime::spawn_blocking(move || {
        session
            .projects()
            .project_dir_source(CHANNEL_DESKTOP, &chat_id)
    })
    .await
    .map_err(|e| format!("读取项目归属任务失败: {e}"))?;
    match source {
        Ok(rclaw_store::project::DirSource::Project(dir)) => {
            let physical = tauri::async_runtime::spawn_blocking(move || {
                rclaw_runtime::turn::validate_workspace_hint(&dir, &layout)
            })
            .await
            .map_err(|e| format!("校验项目目录任务失败: {e}"))?;
            match physical {
                Some(project_root) => Ok(vec![project_root, storage_root]),
                None => Err("项目目录配置非法或已失效，无法读取该项目会话的文档".into()),
            }
        }
        Ok(rclaw_store::project::DirSource::None)
        | Ok(rclaw_store::project::DirSource::MemberWithoutDir) => Ok(vec![storage_root]),
        // 已存目录值非法（store 归一）：turn 侧显式转 Unavailable（工具拒绝读写，
        // access.rs）——文件哪儿都没有，明确报错不降格存储根（codex R1 P1-01）。
        Ok(rclaw_store::project::DirSource::Unavailable(reason)) => Err(format!(
            "项目目录不可用（{reason}），无法读取该项目会话的文档"
        )),
        Err(e) => Err(format!("读取项目归属失败: {e}")),
    }
}

/// 带技能包相对路径兜底的候选根定位结果（v2.8.83）。
#[derive(Debug)]
struct LocatedDoc {
    /// 命中的候选根（canonical，与候选根字符串一致）。
    root: std::path::PathBuf,
    /// 候选根在调用方 roots 里的下标。
    root_index: usize,
    /// 通过守卫的完整工作区相对路径：精确命中 = 传入 path 原样；兜底命中 =
    /// `skills/<技能>/<path>`。保存 / 系统打开 / 任务窗身份都按这个路径走。
    rel: String,
    /// 实际文件的 canonical 绝对路径（本次 I/O 用）。
    full: std::path::PathBuf,
}

/// 复核候选根仍是 canonical 身份（未被删除 / 重定向）：读侧解析、媒体解析与
/// 兜底阶段二共用（根消失分类为 Denied，不当作「该树没有」）。
fn verify_root_identity(root: &std::path::Path) -> Result<(), DocResolveError> {
    let root_canon = match canonicalize_classified(root, "工作区不可用") {
        Ok(canon) => canon,
        Err(DocResolveError::Missing(m)) => return Err(DocResolveError::Denied(m)),
        Err(other) => return Err(other),
    };
    if root_canon != root {
        return Err(DocResolveError::Denied(
            "工作区根身份已改变，请重新打开文档".into(),
        ));
    }
    Ok(())
}

/// 把相对路径按**分量**追加到 `base`（逐分量 `push`，不保留 `rel` 里的正斜杠，
/// 避免 Windows 上 `base.join("media/cache/…")` 产生混分隔符、与句柄最终路径
/// 比较误判，codex R2 P1-01）；只接受纯普通分量的相对路径（绝对 / 父目录 /
/// 当前目录 / 前缀分量一律拒绝）。
fn join_relative_components(
    base: &std::path::Path,
    rel: &str,
) -> Result<std::path::PathBuf, String> {
    let mut out = base.to_path_buf();
    let mut any = false;
    for comp in std::path::Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(part) => {
                out.push(part);
                any = true;
            }
            _ => return Err(format!("非法相对路径: {rel}")),
        }
    }
    if !any {
        return Err("相对路径为空".into());
    }
    Ok(out)
}

/// 工作区相对路径首个**有效分量**是否为 `skills`（按平台口径：Windows 大小写
/// 不敏感——NTFS 上 `Skills/a/x.md` 与 `skills/a/x.md` 是同一目录），返回
/// `skills/` 之后的剩余部分（codex R1 P2-02）。
/// v2.8.83（codex R4 P2-01）：识别前缀时跳过前导空段与单点段——文件系统会把
/// `./skills/...`、`.//./skills/...` 解析成 `skills/...`，前导 `.` 不能让技能
/// 路径逃过包内守卫（命中后由 `skill_pkg_of` 对原始路径执行
/// `validate_workspace_rel_path`，非法拼写直接拒绝）。
fn skills_prefix_rest(rel: &str) -> Option<&str> {
    let mut rest = rel;
    loop {
        let (first, tail) = rest.split_once('/')?;
        if first.is_empty() || first == "." {
            rest = tail;
            continue;
        }
        let is_skills = if cfg!(windows) {
            first.eq_ignore_ascii_case("skills")
        } else {
            first == "skills"
        };
        return is_skills.then_some(tail);
    }
}

/// 聊天文档卡正则（parseMediaItems reDoc）支持的文档扩展名：媒体动作的技能
/// 包短路径兜底只对这些扩展名启用（图片 / 视频 / 音频 / 未识别类型不猜路径，
/// codex R1 P2-03）。
fn is_chat_doc_card_ext(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "csv"
            | "tsv"
            | "md"
            | "markdown"
            | "txt"
            | "log"
            | "json"
            | "html"
            | "htm"
            | "pdf"
            | "zip"
            | "xls"
            | "xlsx"
            | "doc"
            | "docx"
            | "ppt"
            | "pptx"
    )
}

/// 技能包短路径兜底的来源判定（v2.8.83，codex R1 P2-03）：只对「普通聊天文档
/// 来源」启用——会话上下文非空白、无同步附件 blob、非媒体回执（storageOnly）、
/// 无阅读器绑定（workspace）。文件面板 / 导出等无 chatId 的调用、blob 卡、
/// 回执卡与已有绑定的系统打开 / 保存一律不启用。
fn skill_fallback_source_allowed(
    chat_id: Option<&str>,
    blob: Option<&str>,
    storage_only: Option<bool>,
    workspace: Option<&str>,
) -> bool {
    chat_id.is_some_and(|id| !id.trim().is_empty())
        && blob.is_none()
        && storage_only != Some(true)
        && workspace.is_none_or(|w| w.is_empty())
}

/// 技能包短路径兜底的输入校验：必须是安全的工作区相对路径——非空、无 `\`、
/// 不以 `/` 开头、必须有目录段（文档卡路径都带目录；无目录的裸名不猜技能包），
/// 复用 [`validate_workspace_rel_path`] 的平台分量守卫（Windows 非法字符 /
/// DOS 设备名 / 尾点空格等），拒绝空段 / `.` / `..` / 点开头段 / 控制字符，
/// 且不能已带 `skills` 前缀（首段按平台口径识别；完整路径不二次补前缀）。
fn skill_fallback_rel_safe(rel: &str) -> bool {
    if rel.is_empty() || rel.contains('\\') || rel.starts_with('/') {
        return false;
    }
    if !rel.contains('/') || validate_workspace_rel_path(rel).is_err() {
        return false;
    }
    if skills_prefix_rest(rel).is_some() {
        return false;
    }
    for seg in rel.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || seg.chars().any(char::is_control)
        {
            return false;
        }
    }
    true
}

/// 技能目录名段：保守只认普通单段（非空、非点开头、无分隔符 / 控制字符）。
fn skill_segment_ok(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
}

/// 元数据是否表示「链接重定向」（符号链接 / Windows 重解析点）。
fn is_redirect_meta(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// 技能包身份识别（`SKILL.md` 文件或包内 `skills/` 目录；与 skill_sync 的
/// `is_skill_dir` 同口径）。逐标记用 `symlink_metadata` 判定：明确不存在或
/// 类型不符 → 不算该标记；链接 / 重解析点 → 不算标记；其它元数据错误不吞
/// （读不到就无法证明「没有该标记」，fail-closed 报错）。任一真实有效标记即
/// 认包。（codex R1 P1-01：`is_file()/is_dir()` 会吞错并跟随链接。）
fn skill_pkg_marker_present(pkg_dir: &std::path::Path) -> Result<bool, DocResolveError> {
    let mut present = false;
    for (marker, want_dir) in [("SKILL.md", false), ("skills", true)] {
        let p = pkg_dir.join(marker);
        match std::fs::symlink_metadata(&p) {
            Ok(meta) => {
                if is_redirect_meta(&meta) {
                    continue;
                }
                if (want_dir && meta.is_dir()) || (!want_dir && meta.is_file()) {
                    present = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(DocResolveError::Denied(format!("读取技能目录失败: {e}"))),
        }
    }
    Ok(present)
}

/// 逐段检查 `base/rel` 的每个前缀都不是链接重定向，且类型正确：中间分量必须
/// 是目录、叶子必须是普通文件（明确的目录 / 非目录中间分量 → `Missing` 非命中，
/// 不计入候选；特殊文件（FIFO/设备等）→ `Denied`；读元数据错误同样 `Denied`，
/// 不吞错）。
fn check_no_redirect_components(base: &std::path::Path, rel: &str) -> Result<(), DocResolveError> {
    let segs: Vec<&str> = rel.split('/').collect();
    let mut cur = base.to_path_buf();
    for (index, seg) in segs.iter().enumerate() {
        if seg.is_empty() || *seg == "." || *seg == ".." {
            return Err(DocResolveError::Denied("非法文档路径".into()));
        }
        cur.push(seg);
        let is_leaf = index + 1 == segs.len();
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_redirect_meta(&meta) {
                    return Err(DocResolveError::Denied(
                        "技能包路径包含链接重定向，已拒绝".into(),
                    ));
                }
                if is_leaf {
                    if meta.is_dir() {
                        // 明确是目录：不算文件命中（codex R1 P2-01）。
                        return Err(DocResolveError::Missing(
                            "文档文件不存在: 目标是目录".into(),
                        ));
                    }
                    if !meta.is_file() {
                        return Err(DocResolveError::Denied("文档路径不是普通文件".into()));
                    }
                } else if !meta.is_dir() {
                    // 中间分量按类型分类（codex R3 P2-01）：普通文件占用中间分量
                    // 明确不是该路径的命中（可继续找别的包/根）；其他类型（FIFO /
                    // 设备等特殊文件）→ Denied，不静默跳过。
                    if meta.is_file() {
                        return Err(DocResolveError::Missing(
                            "文档文件不存在: 上级路径不是目录".into(),
                        ));
                    }
                    return Err(DocResolveError::Denied(
                        "技能包路径包含特殊文件，已拒绝".into(),
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(DocResolveError::Missing(format!("文档文件不存在: {e}")));
            }
            Err(e) => {
                return Err(DocResolveError::Denied(format!("读取技能包路径失败: {e}")));
            }
        }
    }
    Ok(())
}

/// 路径是否含独立的父目录段（`..`）：按 `/` 分量判断而不是子串 `contains("..")`
/// ——普通名称内部的连续点是合法文件名（如技能包名 `a..b`、`report..md`；
/// codex R3 P2-02）。
fn has_parent_segment(path: &str) -> bool {
    path.split('/').any(|seg| seg == "..")
}

/// 技能包路径统一判定（v2.8.83，codex R3 P1-02）：`rel` 形如
/// `skills/<技能>/<至少一段>`（首段按平台口径识别）时返回 `Ok(Some(<技能>))`；
/// 非技能路径 / `skills/<单段>` 返回 `Ok(None)`（不做链接 / 包边界守卫）。
/// 带 `skills/` 前缀但原始分量非法（空段 / `.` / `..` / 平台分量违规）→
/// `Err(Denied)`：文件系统会把 `skills//a/x.md`、`skills/./a/x.md` 解析成
/// `skills/a/x.md`，不能因包名判空而跳过包内守卫（codex R3 P1-02）；分量校验
/// 复用 [`validate_workspace_rel_path`]（允许包名内部连续点 `a..b`，P2-02）。
fn skill_pkg_of(rel: &str) -> Result<Option<&str>, DocResolveError> {
    let Some(rest) = skills_prefix_rest(rel) else {
        return Ok(None);
    };
    validate_workspace_rel_path(rel).map_err(|_| DocResolveError::Denied("非法文档路径".into()))?;
    let mut segs = rest.split('/');
    let Some(pkg) = segs.next() else {
        return Ok(None);
    };
    if pkg.is_empty() || pkg.starts_with('.') || segs.next().is_none() {
        return Ok(None);
    }
    Ok(Some(pkg))
}

/// 技能包路径的**规范化前**逐段守卫（v2.8.83，codex R1 P1-02 / R2 P1-04）：
/// 当 `rel` 是 `skills/<技能>/...` 时先逐段检查链接 / 类型——
/// - 悬空链接、链接指向缺失目标、链接重定向、特殊文件 → `Denied`（必须在
///   canonicalize 之前判成拒绝，不能落成 Missing 让别包顶成唯一命中）；
/// - 明确不存在的普通分量 / 叶子是目录 / 中间分量是普通文件 → `Missing`
///   （非命中，可继续查找；中间分量是普通文件也不等 canonicalize 的
///   NotADirectory 分类，codex R2 P2-01）。
///
/// 非技能包路径直接 `Ok`（既有宽口径不变）。
fn precheck_skill_pkg_components(base: &std::path::Path, rel: &str) -> Result<(), DocResolveError> {
    if skill_pkg_of(rel)?.is_none() {
        return Ok(());
    }
    check_no_redirect_components(base, rel)
}

/// 技能包路径的**规范化后**边界守卫：真实目标必须仍落在 `base/skills/<技能>/`
/// 内（包内别名不得换包 / 出包；包边界按平台路径口径比较）。读（精确 / 兜底 /
/// 任务窗锁内重读）、保存、媒体打开全部复用。
fn check_skill_pkg_boundary(
    base: &std::path::Path,
    rel: &str,
    full: &std::path::Path,
) -> Result<(), DocResolveError> {
    let Some(pkg) = skill_pkg_of(rel)? else {
        return Ok(());
    };
    let pkg_root = base.join("skills").join(pkg);
    if !path_key_starts_with(full, &pkg_root) {
        return Err(DocResolveError::Denied(
            "技能包路径指向所属技能包之外，已拒绝".into(),
        ));
    }
    Ok(())
}

/// 候选根定位（v2.8.83 技能包短路径兜底）：
/// - 阶段一：按 roots 原顺序精确解析 `resolve_one(root, rel)`——第一个 Ok
///   选定（`rel` 原样保留：精确命中不转成链接真身，保存侧叶子链接禁写仍能
///   拦住）；`Missing` 继续下一根；`Denied`（非法 / 越界 / 根失效）立即返回。
/// - 阶段二（仅 `allow_skill_fallback` 且阶段一全部 Missing）：先复核各根
///   身份仍有效（根消失 / 重定向 → Denied，不当成没有技能目录），再枚举
///   `<root>/skills/` 的直接子目录（真实目录、非点开头、技能包身份见
///   [`skill_pkg_marker_present`]），用同一 `resolve_one` 尝试
///   `skills/<技能>/<rel>`。跨根合计恰好一个命中才采用；零个返回阶段一最后
///   的 `Missing`（错误文案与升级前一致）；两个及以上拒绝（歧义）。
///
/// 技能目录读取 / 枚举 / 识别出错、候选被守卫拒绝都 fail-closed 报错，不吞错
/// （否则「唯一命中」不可证明）；返回唯一结果前复核参与查找的根仍有效。
fn locate_in_roots(
    roots: &[std::path::PathBuf],
    rel: &str,
    allow_skill_fallback: bool,
    resolve_one: &dyn Fn(&std::path::Path, &str) -> Result<std::path::PathBuf, DocResolveError>,
) -> Result<LocatedDoc, DocResolveError> {
    let mut last_err = String::new();
    for (index, root) in roots.iter().enumerate() {
        match resolve_one(root, rel) {
            Ok(full) => {
                // codex R9 #21：查找/代数核对用的相对路径必须由已验证的 canonical
                // 文件与根反推（拒绝沿用调用方的 `output/./x` 等非规范拼写），
                // Windows 统一反斜杠为正斜杠；无法归一 fail-closed。
                let canonical_rel = host_doc_rel_under(root, &full).ok_or_else(|| {
                    DocResolveError::Denied("文档路径无法归一，请重新打开文档".into())
                })?;
                return Ok(LocatedDoc {
                    root: root.clone(),
                    root_index: index,
                    rel: canonical_rel,
                    full,
                });
            }
            // P1-01（codex R2）：只有「该树没有此文件」才试下一根；守卫拒绝 /
            // 越界 / 权限 / 根失效立即返回，不静默换树。
            Err(DocResolveError::Missing(e)) => last_err = e,
            Err(DocResolveError::Denied(e)) => return Err(DocResolveError::Denied(e)),
        }
    }
    if !allow_skill_fallback || !skill_fallback_rel_safe(rel) {
        return Err(DocResolveError::Missing(last_err));
    }
    let mut hits: Vec<LocatedDoc> = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        // 阶段一之后根可能消失 / 被重定向：先复核根身份再查看 skills 目录
        // （NotFound 的 skills 只在根身份有效时才等于「确实没有技能目录」，
        // codex R1 P1-03）。
        verify_root_identity(root)?;
        let skills_dir = root.join("skills");
        let dir_meta = match std::fs::symlink_metadata(&skills_dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(DocResolveError::Denied(format!("读取技能目录失败: {e}"))),
        };
        if is_redirect_meta(&dir_meta) {
            return Err(DocResolveError::Denied(
                "技能目录被链接重定向，已拒绝兜底查找".into(),
            ));
        }
        if !dir_meta.is_dir() {
            // 与逐段守卫同一分类（codex R3 P2-01）：普通文件占位 = 没有技能目录；
            // 特殊文件（FIFO / 设备等）→ Denied，不静默跳过。
            if dir_meta.is_file() {
                continue;
            }
            return Err(DocResolveError::Denied(
                "技能目录不是普通目录，已拒绝兜底查找".into(),
            ));
        }
        let entries = std::fs::read_dir(&skills_dir)
            .map_err(|e| DocResolveError::Denied(format!("读取技能目录失败: {e}")))?;
        let mut names: Vec<String> = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|e| DocResolveError::Denied(format!("读取技能目录失败: {e}")))?;
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if !skill_segment_ok(name) {
                continue;
            }
            let pkg_dir = entry.path();
            // 只枚举真实的直接子目录；符号链接 / Windows 联接不是候选条目。
            // symlink_metadata 错误不吞：读不到元数据就无法证明候选唯一。
            let pkg_meta = match std::fs::symlink_metadata(&pkg_dir) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(DocResolveError::Denied(format!("读取技能目录失败: {e}"))),
            };
            if is_redirect_meta(&pkg_meta) {
                continue;
            }
            if !pkg_meta.is_dir() {
                // 普通文件不是技能包目录；特殊文件 → Denied（无法证明候选唯一）。
                if pkg_meta.is_file() {
                    continue;
                }
                return Err(DocResolveError::Denied(
                    "技能目录包含特殊文件，已拒绝兜底查找".into(),
                ));
            }
            if !skill_pkg_marker_present(&pkg_dir)? {
                continue;
            }
            names.push(name.to_string());
        }
        names.sort();
        for name in names {
            let candidate_rel = format!("skills/{name}/{rel}");
            // 平台分量守卫同样作用于拼接后的路径（Windows 非法字符 / 设备名等）。
            if validate_workspace_rel_path(&candidate_rel).is_err() {
                continue;
            }
            // 候选路径的逐段链接 / 类型 / 包边界守卫在 resolve_one 内
            // （resolve_workspace_doc_path / resolve_media_file 都带
            // check_skill_pkg_containment），这里不再重复。
            match resolve_one(root, &candidate_rel) {
                Ok(full) => {
                    let canonical_rel = host_doc_rel_under(root, &full).ok_or_else(|| {
                        DocResolveError::Denied("文档路径无法归一，请重新打开文档".into())
                    })?;
                    hits.push(LocatedDoc {
                        root: root.clone(),
                        root_index: index,
                        rel: canonical_rel,
                        full,
                    });
                }
                Err(DocResolveError::Missing(_)) => continue,
                Err(DocResolveError::Denied(e)) => return Err(DocResolveError::Denied(e)),
            }
        }
    }
    match hits.len() {
        0 => Err(DocResolveError::Missing(last_err)),
        1 => {
            // 返回唯一结果前复核参与查找的根仍有效：扫描期间根消失 / 被重定向
            // 时「其它根没有候选」不成立，拒绝而非把别树结果当唯一（P1-03）。
            for root in roots {
                verify_root_identity(root)?;
            }
            Ok(hits.remove(0))
        }
        _ => Err(DocResolveError::Denied(format!(
            "多个技能包里都有该文件（{}），无法确定指向哪一份；请确认来源后用完整路径打开",
            hits.iter()
                .map(|hit| format!(
                    "{}: {}",
                    if roots.len() > 1 && hit.root_index == 0 {
                        "项目"
                    } else {
                        "存储"
                    },
                    hit.rel
                ))
                .collect::<Vec<_>>()
                .join("、")
        ))),
    }
}

/// 共享敏感文档策略（codex R9 #25）：敏感配置/凭据文件名与目录按 `/`、`\` 两种
/// 分隔符归一校验；聊天卡 / Android 任务窗的读取、编辑、系统打开都必须拒绝。
fn ensure_doc_not_sensitive(path: &str) -> Result<(), String> {
    if rclaw_store::path_util::is_sensitive_document_rel(path) {
        return Err("敏感配置/凭据文档不在聊天/任务窗读写范围内".into());
    }
    Ok(())
}

/// 完整 canonical 路径（含祖先目录）的敏感策略（codex R10 #34）：与文档浏览器
/// 的 `record_is_sensitive` 同一口径——授权工作区根位于 `secrets` 等敏感目录下时，
/// 聊天/安卓任务窗读写也不能只看相对路径而放过其中的普通文件名。
fn ensure_doc_path_not_sensitive(path: &std::path::Path) -> Result<(), String> {
    if rclaw_store::path_util::is_sensitive_document_path(&path.to_string_lossy()) {
        return Err("敏感配置/凭据文档不在聊天/任务窗读写范围内".into());
    }
    Ok(())
}

/// 读内置阅读器文档原始字节：同步附件登记（`chat_id`+`blob`）先按对象核对再读
/// （与 media_base64 同一纪律）；普通路径按候选根守卫读文件（带技能包短路径
/// 兜底，仅聊天文档来源允许）。返回字节 + verified + 命中的根 + 实际相对路径。
struct DocReadPayload {
    bytes: Vec<u8>,
    verified: bool,
    /// 本地文件对象身份（dev:ino / Windows file id）；blob 对象分支为空串。
    identity: String,
    /// 命中的工作区根；blob 对象分支为空 PathBuf（根身份 None）。
    root_used: std::path::PathBuf,
    /// 实际命中的完整工作区相对路径（blob 分支 = 传入 path 原样）。
    resolved_rel: String,
}

async fn read_doc_bytes(
    roots: &[std::path::PathBuf],
    sync: Option<rclaw_sync::SyncEngine>,
    path: &str,
    chat_id: Option<&str>,
    blob: Option<&str>,
    allow_skill_fallback: bool,
) -> Result<DocReadPayload, String> {
    // 提前判一次扩展名：同步分支与本地分支都要拒绝不支持的类型。
    doc_mime(path)?;
    // codex R9 #25：所有标识路径先过共享敏感策略（含请求拼写与实际归一后的路径）。
    ensure_doc_not_sensitive(path)?;
    ensure_doc_path_not_sensitive(std::path::Path::new(path))?;
    // 同步附件：读到内存里、核对过的那份字节直接用（同一次读里算的摘要）。
    if let (Some(chat_id), Some(blob), Some(engine)) = (chat_id, blob, sync) {
        let source = path.to_string();
        let chat_id = chat_id.to_string();
        let blob = blob.to_string();
        let outcome = tauri::async_runtime::spawn_blocking(move || {
            engine.read_attachment_bytes(CHANNEL_DESKTOP, &chat_id, &blob, &source, MEDIA_MAX_BYTES)
        })
        .await
        .map_err(|e| format!("读取文档任务失败: {e}"))?;
        match outcome {
            rclaw_sync::AttachmentBytes::Bytes(bytes) => {
                // 对象核对的字节不落任何一棵工作区树，根身份返回 None。
                return Ok(DocReadPayload {
                    bytes,
                    verified: true,
                    identity: String::new(),
                    root_used: std::path::PathBuf::new(),
                    resolved_rel: path.to_string(),
                });
            }
            rclaw_sync::AttachmentBytes::TooLarge => {
                return Err(format!(
                    "文档超过大小上限（{} MB）",
                    MEDIA_MAX_BYTES / 1024 / 1024
                ))
            }
            rclaw_sync::AttachmentBytes::Rejected => {
                return Err("这份文件已经不是这条消息引用的那一份了（可能被就地改写过）".into())
            }
            // 核对读取暂时失败：不退回按路径重读（理由同上），报可重试错误。
            rclaw_sync::AttachmentBytes::Failed => {
                return Err("读取文档失败（权限或 I/O），稍后再试".into())
            }
            rclaw_sync::AttachmentBytes::Unverifiable => {}
        }
    }
    let roots = roots.to_vec();
    let path = path.to_string();
    // P2-01（codex R1）：按根「先解析后读」——解析失败（该树无此文件）才试下
    // 一棵树；解析命中后的读取错误（超限/权限/非普通文件）立即返回，绝不落到
    // 另一棵树的同名文件上（否则项目树 25MB 超限会被存储树小同名顶替）。
    tauri::async_runtime::spawn_blocking(move || -> Result<DocReadPayload, String> {
        let located = locate_in_roots(
            &roots,
            &path,
            allow_skill_fallback,
            &resolve_workspace_doc_path,
        )
        .map_err(|e| e.to_string())?;
        // 实际解析后的 canonical 相对路径（含技能包兜底展开）同样受敏感策略约束。
        ensure_doc_not_sensitive(&located.rel)?;
        // codex R10 #34：完整 canonical 路径（含祖先目录）同样受敏感策略约束。
        ensure_doc_path_not_sensitive(&located.full)?;
        let (bytes, identity) = read_regular_file_capped_with_identity(&located.full)?;
        Ok(DocReadPayload {
            bytes,
            verified: false,
            identity,
            root_used: located.root,
            resolved_rel: located.rel,
        })
    })
    .await
    .map_err(|e| format!("读取文档任务失败: {e}"))?
}

/// 读工作区文档原文（内置 md / xlsx 阅读器取数）：字节 base64 返回，文本由前端
/// 解码。同步附件登记（`chat_id`+`blob`）先按对象核对再读，与 media_base64 同一
/// 纪律；普通路径按 media_base64_blocking 同样的守卫读工作区文件。
/// 核对聊天/任务文档链接与文档代数：带 `doc_id` 的新链接必须指向当前可用记录、
/// 记录的文件身份必须与本次打开核对的**对象身份**一致（codex R7 #12：重扫前
/// 同路径被换成新对象时，旧代 ID 不得授权新对象），且该代数未被墓碑化；旧版仅
/// 路径链接在路径存在历史墓碑时视为歧义拒绝；任何查询错误都 fail-closed。
/// `expected_identity` 为空（无法取得对象身份）一律拒绝——绝不把「核不了」
/// 当成「一致」。
fn check_chat_doc_link_generation(
    session: &rclaw_store::SessionStore,
    root_key: &str,
    rel_path: &str,
    doc_id: Option<&str>,
    expected_identity: &str,
) -> Result<(), String> {
    let docs = session.documents();
    let expected_identity = expected_identity.trim();
    if expected_identity.is_empty() {
        return Err("无法核对文档对象身份，请重新打开文档".to_string());
    }
    match doc_id.map(str::trim).filter(|value| !value.is_empty()) {
        Some(doc_id) => {
            let record = docs
                .get(doc_id)
                .map_err(|e| format!("核对文档代数失败: {e}"))?
                .ok_or_else(|| "文档代数已失效，请从文档浏览器打开新文档".to_string())?;
            if record.kind != "file"
                || record.status != "available"
                || record.root_key != root_key
                || record.rel_path != rel_path
            {
                return Err("文档代数与路径不一致，请从文档浏览器重新打开".to_string());
            }
            // codex R8 #15：空 file_identity 是不可核对的绑定，不能当作一致放行。
            let recorded_identity = record.file_identity.trim();
            if recorded_identity.is_empty() {
                return Err(
                    "文档索引缺少对象身份，无法确认文档代数；请重新扫描或从文档浏览器打开新文档"
                        .to_string(),
                );
            }
            if recorded_identity != expected_identity {
                return Err(
                    "文档代数指向的是替换前的旧对象，请重新扫描或从文档浏览器打开新文档"
                        .to_string(),
                );
            }
            match docs.tombstone_for_doc_id(doc_id) {
                Ok(Some(_)) => Err(
                    "文档已删除（旧链接不再指向同路径后来重建的文件）；请从文档浏览器打开新文档"
                        .to_string(),
                ),
                Ok(None) => Ok(()),
                Err(error) => Err(format!("核对文档删除状态失败: {error}")),
            }
        }
        None => {
            // 无代数提示：路径有历史墓碑 → 歧义拒绝（旧路径链接不得指向重建文件）。
            match docs.tombstone_any_for_path(root_key, rel_path) {
                Ok(true) => {
                    return Err(
                        "文档已删除或旧链接无法确认文档代数；请从文档浏览器打开新文档".to_string(),
                    )
                }
                Ok(false) => {}
                Err(error) => return Err(format!("核对文档删除状态失败: {error}")),
            }
            // codex R8 #15：无 ID 分支同样必须核对活动索引记录的对象身份——索引
            // 文件在首次重扫前被换成新对象时，旧路径链接不得读/打开新对象；空
            // 身份同样不可核对，按 fail-closed 拒绝。
            if let Some(record) = docs
                .find_by_path(root_key, rel_path)
                .map_err(|e| format!("核对文档索引身份失败: {e}"))?
            {
                if record.kind == "file" {
                    let recorded_identity = record.file_identity.trim();
                    if recorded_identity.is_empty() {
                        return Err(
                            "文档索引缺少对象身份，无法确认当前文件；请重新扫描或从文档浏览器打开新文档"
                                .to_string(),
                        );
                    }
                    if recorded_identity != expected_identity {
                        return Err(
                            "文件已在重新扫描前被替换，旧链接不再指向当前对象；请重新扫描或从文档浏览器打开新文档"
                                .to_string(),
                        );
                    }
                }
            }
            Ok(())
        }
    }
}

#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri 按前端现有字段名逐项绑定命令参数，合并参数将改变 IPC 协议"
)]
pub async fn media_doc_read(
    state: State<'_, AppState>,
    path: String,
    chat_id: Option<String>,
    blob: Option<String>,
    storage_only: Option<bool>,
    workspace: Option<String>,
    resolved_path: Option<String>,
    doc_id: Option<String>,
) -> Result<MediaPayload, String> {
    // P1-02（codex R1）：同步附件卡的对象分流先行于项目归属查询——blob 卡的
    // 字节按对象核对取得，不落工作区树，项目目录失效不得挡住核对成功的读取。
    // blob 卡（含核对不了时的路径兜底）按定义锚存储根，恒单根。P2-04：媒体
    // 回执卡（runtime 校验字节在存储沙箱）也钉存储根，防项目目录同名顶替。
    let roots = if blob.is_some() || storage_only == Some(true) {
        vec![storage_workspace_root(&state.home)]
    } else {
        doc_workspace_roots(&state, chat_id.as_deref()).await?
    };
    let sync = state.sync();
    // 技能包短路径兜底（v2.8.83）：只对普通聊天文档来源启用——blob 同步附件与
    // 媒体回执（storageOnly）恒走精确路径 / 对象流程，不猜路径；空白会话 / 无
    // 会话上下文不启用（共用来源判定，codex R1 P2-03）。
    let mut allow_skill_fallback =
        skill_fallback_source_allowed(chat_id.as_deref(), blob.as_deref(), storage_only, None);
    // v2.8.83（codex R2 P1-02）：任务窗宿主失败回退应用内阅读器时带回的定位绑定
    // （命中的根 + 完整相对路径）。blob 卡继续走对象核对（绑定不参与）；普通工作区
    // 文档先校验绑定根仍在当前会话候选根集合内（原始字符串直比，同保存侧口径），
    // 再只在该根精确读绑定路径——不再重新搜索、也不开技能包兜底；绑定失效直接
    // 拒绝（失效的绑定若回退重搜，可能在另一棵树选到同名/同展开路径的另一份）。
    let mut read_roots = roots;
    let mut read_path = path.clone();
    let mut bound = false;
    if blob.is_none() {
        match (workspace.as_deref(), resolved_path.as_deref()) {
            (Some(bound_ws), Some(bound_rel)) => {
                validate_workspace_rel_path(bound_rel)
                    .map_err(|_| "文档定位信息已失效，请重新打开文档".to_string())?;
                let hit = read_roots
                    .iter()
                    .find(|candidate| candidate.to_string_lossy() == bound_ws)
                    .cloned()
                    .ok_or_else(|| "文档所在工作区已变化，请重新打开文档".to_string())?;
                read_roots = vec![hit];
                read_path = bound_rel.to_string();
                allow_skill_fallback = false;
                bound = true;
            }
            (None, None) => {}
            _ => return Err("文档定位信息不完整，请重新打开文档".into()),
        }
    }
    let read = read_doc_bytes(
        &read_roots,
        sync,
        &read_path,
        chat_id.as_deref(),
        blob.as_deref(),
        allow_skill_fallback,
    )
    .await
    .map_err(|e| {
        if bound {
            format!("{e}（文档定位信息已失效，请重新打开文档）")
        } else {
            e
        }
    })?;
    let mime = doc_mime(&read_path)?;
    // 聊天文档链接：带文档代数（docId）时绑定该代；旧版路径链接有墓碑时视为
    // 歧义并拒绝；墓碑/身份查询失败也一律拒绝（不能把错误当作无墓碑）。会话
    // 状态不可用不跳过校验（codex R7 #12）——fail-closed。
    // 所有工作区落点读取（含同步附件核对失败回退工作区字节，codex R8 #15）都
    // 必须核对活动索引身份/代数；同步附件成功按对象核对读取时 root_used 为空。
    // codex R9 #24：聊天卡可写性必须有已验证来源/编辑信任（未知来源只读）。
    let mut edit_trusted = false;
    if !read.root_used.as_os_str().is_empty() {
        let session = state.session().ok_or("agent 尚未启动，无法核对文档代数")?;
        let root_key = read.root_used.to_string_lossy();
        check_chat_doc_link_generation(
            &session,
            &root_key,
            &read.resolved_rel,
            doc_id.as_deref(),
            &read.identity,
        )?;
        edit_trusted =
            doc_record_edit_trusted(&session, &root_key, &read.resolved_rel, &read.identity)?;
    }
    let workspace = if read.root_used.as_os_str().is_empty() {
        None
    } else {
        Some(read.root_used.to_string_lossy().into_owned())
    };
    let resolved_full = read.root_used.join(&read.resolved_rel);
    let writable = blob.is_none()
        && !read.root_used.as_os_str().is_empty()
        && edit_trusted
        && documents::platform_atomic_save_supported(
            resolved_full.parent().unwrap_or(read.root_used.as_path()),
        );
    Ok(MediaPayload {
        mime: mime.into(),
        base64: encode_base64(&read.bytes),
        verified: read.verified,
        // 读时哈希：内置阅读器 md 编辑保存时的并发写校验基线。
        writable: Some(writable),
        sha256: Some(doc_sha256_hex(&read.bytes)),
        // P1-03：命中的工作区根随载荷返回，保存时回传钉死同一棵树。
        workspace: workspace.clone(),
        // 实际命中的完整工作区相对路径（技能包短路径兜底命中时是
        // `skills/<技能>/<path>`）：保存 / 系统打开回传它，后端只做精确解析，
        // 不再重新搜索（codex 方案评审 P1）。
        identity: if blob.is_none() && !read.identity.is_empty() {
            Some(read.identity.clone())
        } else {
            None
        },
        resolved_path: workspace.map(|_| read.resolved_rel),
    })
}

/// 限量读取普通文件（codex P1-2）：打开后按句柄元数据核对仍是普通文件且未超
/// 上限，再按「上限+1」截断读取——读到的字节数超过上限即拒绝，文件在
/// metadata 与读取之间增长也逃不过；目录/FIFO/设备文件在 `open_regular_file`
/// 等价的句柄检查处被拒（Windows 上 `metadata().is_file()` + Unix 上
/// `file_type().is_file()`，不跟随到目录阻塞读）。
fn read_regular_file_capped_with_identity(
    full: &std::path::Path,
) -> Result<(Vec<u8>, String), String> {
    use std::io::Read;
    // open_regular_file：O_NONBLOCK（Unix，FIFO 不挂死）+ 普通文件核对
    // （codex R1 P1-6；JNI 保存持打开锁期间尤其不能卡）。
    let file =
        rclaw_tools::files::open_regular_file(full).map_err(|e| format!("读取文档失败: {e}"))?;
    // 句柄真实落点核对（v2.8.83，codex R1 P1-02）：解析（含技能包守卫）与打开
    // 之间父目录可能被换成指向别处的链接——核对打开句柄的真实路径仍是 `full`，
    // 之后一律从该句柄读取（不再按路径重开）。核对不了同样 fail-closed。
    let real = handle_path(&file).ok_or_else(|| "无法核对文档真实路径".to_string())?;
    let real = normalize_handle_path(real);
    if !same_path_key(&real, full) {
        return Err("文档路径在打开时发生变化，请重试".to_string());
    }
    let meta = file.metadata().map_err(|e| format!("读取文档失败: {e}"))?;
    if !meta.is_file() {
        return Err("文档路径不是普通文件".into());
    }
    if meta.len() > MEDIA_MAX_BYTES {
        return Err(format!(
            "文档超过大小上限（{} MB）",
            MEDIA_MAX_BYTES / 1024 / 1024
        ));
    }
    let identity = rclaw_store::document::file_object_identity_from_handle(&file);
    if identity.is_empty() {
        return Err("无法核对文档对象身份".to_string());
    }
    let mut reader = file.take(MEDIA_MAX_BYTES + 1);
    let mut out = Vec::new();
    reader
        .read_to_end(&mut out)
        .map_err(|e| format!("读取文档失败: {e}"))?;
    if out.len() as u64 > MEDIA_MAX_BYTES {
        return Err(format!(
            "文档超过大小上限（{} MB）",
            MEDIA_MAX_BYTES / 1024 / 1024
        ));
    }
    Ok((out, identity))
}

/// 字节 SHA-256 的完整小写 hex（内置文档阅读器读/写两侧的并发写校验共用）。
fn doc_sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// 内置阅读器可编辑的文档类型：只有 Markdown（xlsx/xls 解析已按预览上限截断，
/// 允许写回会静默清掉截断后的数据，绝不开放）。
fn is_markdown_doc(path: &str) -> bool {
    let extension = match path.rsplit('.').next() {
        // 无扩展名（整体就是一个不含点的名字）不算扩展名匹配：`md` 这个文件名
        // 不能因为 rsplit 把自己当扩展名而通过（codex 方案评审 P0-1）。
        Some(extension) if path.contains('.') => extension.to_ascii_lowercase(),
        _ => String::new(),
    };
    extension == "md" || extension == "markdown"
}

/// 存储工作区根（canonical 形态）：`home/agent` 的 canonicalize 结果。文档卡
/// 双根解析的候选根一律以 canonical 形态参与——resolve 时「重新 canonicalize
/// 的根 == 候选根字符串」即身份未变的判据（codex R4 P1-02：候选根形成后目录
/// 被换成指向存储的链接时，canonicalize 会重解释身份，字符串直比才能识破）。
/// canonicalize 失败（目录不存在）保持原样，由 resolve 侧按「工作区不可用」
/// fail-closed。
pub(crate) fn storage_workspace_root(home: &std::path::Path) -> std::path::PathBuf {
    let root = home.join("agent");
    root.canonicalize().unwrap_or(root)
}

/// 双根解析错误分类（codex R2 P1-01）：/// 双根解析错误分类（codex R2 P1-01）：只有 `Missing`（该树没有这个文件）允许
/// 尝试下一根；路径非法/守卫拒绝/越界/权限/根失效一律立即返回——静默换树会把
/// 守卫拒绝的项目文件顶成存储同名文件。
#[derive(Debug)]
enum DocResolveError {
    /// 该树没有此文件（canonicalize NotFound）：双根可试下一根。
    Missing(String),
    /// 路径非法 / 守卫拒绝 / 越界 / 权限 / 根失效：立即返回，不换树。
    Denied(String),
}

impl std::fmt::Display for DocResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DocResolveError::Missing(m) | DocResolveError::Denied(m) => f.write_str(m),
        }
    }
}

/// canonicalize 的 io 错误分类：NotFound = 该树没有；其余（权限/网络/I-O）拒绝。
fn canonicalize_classified(
    path: &std::path::Path,
    what: &str,
) -> Result<std::path::PathBuf, DocResolveError> {
    path.canonicalize().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            DocResolveError::Missing(format!("{what}: {e}"))
        } else {
            DocResolveError::Denied(format!("{what}: {e}"))
        }
    })
}

/// 解析工作区文档的绝对路径（读/写共用守卫：拒穿越与反斜杠，canonicalize 后
/// 必须仍落在工作区内且文件存在）。`base` 即工作区根本身（存储根或项目工作
/// 目录——双根解析由调用方按序尝试，见 [`doc_workspace_roots`]）。
fn resolve_workspace_doc_path(
    base: &std::path::Path,
    path: &str,
) -> Result<std::path::PathBuf, DocResolveError> {
    if has_parent_segment(path) || path.contains('\\') || path.starts_with('/') {
        return Err(DocResolveError::Denied("非法文档路径".into()));
    }
    doc_mime(path).map_err(DocResolveError::Denied)?;
    ensure_doc_not_sensitive(path).map_err(DocResolveError::Denied)?;
    let root = base;
    // P1-04（codex R3）：**先复核根**——根消失（项目目录被删/网络盘断开）时
    // 文件路径的 canonicalize 也会 NotFound，若先查文件会把「根失效」误分类成
    // Missing 而跨树回退，命中存储同名文件。根复核失败一律 Denied。
    // 身份一致性（codex R4 P1-02）：候选根本身已是 canonical 形态——重新
    // canonicalize 后若与候选根字符串不等，说明目录在候选形成后被换成指向
    // 其它树的链接（身份被重解释），拒绝而非沿用新身份做 containment。
    verify_root_identity(root)?;
    // 技能包路径：**规范化之前**先逐段核链接与类型（悬空链接 / 链接重定向必须在
    // canonicalize 前落成 Denied，不能变成 Missing 让别包顶成唯一命中；codex R2
    // P1-04 / P2-01）。
    precheck_skill_pkg_components(root, path)?;
    let full = root.join(path);
    let full = canonicalize_classified(&full, "文档文件不存在")?;
    // 归一后必须在 agent/ 之内（防符号链接/相对段逃逸）。
    if !full.starts_with(root) {
        return Err(DocResolveError::Denied("文档路径越出工作区".into()));
    }
    // 技能包边界（规范化之后）：真实目标必须仍在该技能包内（包内别名不得换包）。
    check_skill_pkg_boundary(root, path, &full)?;
    Ok(full)
}

/// 保存侧的更严路径解析（codex 方案评审 P0-1）：读侧守卫之外，再要求——
/// 逐段普通分量（复用新建/重命名同源的 `validate_workspace_rel_path`，拦 Windows
/// 备用数据流 / DOS 设备名 / 尾点等）；请求名必须是 Markdown；任何段不以点开头
/// （`.attachments` 冻结副本等运行时目录不可写，与 agent 写工具同一政策）；叶子
/// 不是符号链接；**跟随链接后的真实目标**扩展名也必须是 Markdown（别名落到
/// 非 Markdown 文件/运行时保留文件上一律拒绝——哈希相符只说明字节一致，不说明
/// 目标合法）。
fn resolve_workspace_doc_save_path(
    base: &std::path::Path,
    path: &str,
) -> Result<std::path::PathBuf, String> {
    validate_workspace_rel_path(path).map_err(|e| format!("非法文档路径: {e}"))?;
    ensure_doc_not_sensitive(path)?;
    if !is_markdown_doc(path) {
        return Err("只支持保存 Markdown 文档（xlsx 请用系统应用编辑）".into());
    }
    if path.split('/').any(|segment| segment.starts_with('.')) {
        return Err("不允许保存到点开头的运行时目录（如 .attachments）".into());
    }
    let root = base;
    let joined = root.join(path);
    // 叶子是符号链接 → 拒绝：canonicalize 会把链接解到真身，真身即使合法，
    // 「链接名被换成别的文件」也是用户不可见的重定向，fail-closed。
    if joined
        .symlink_metadata()
        .map(|meta| meta.is_symlink())
        .unwrap_or(false)
    {
        return Err("不支持通过符号链接保存文档".into());
    }
    // 技能包路径：规范化前先逐段核链接与类型（与读侧同序；悬空链接 / 重定向在
    // canonicalize 前落成 Denied，codex R2 P1-04）。
    precheck_skill_pkg_components(root, path).map_err(|e| e.to_string())?;
    let full = joined
        .canonicalize()
        .map_err(|e| format!("文档文件不存在: {e}"))?;
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("工作区不可用: {e}"))?;
    // 身份一致性（codex R4 P1-02，同读侧）：候选根是 canonical 形态，重新
    // canonicalize 不等 = 目录被重定向（如换成指向存储的链接），拒绝。
    if root_canon != root {
        return Err("工作区根身份已改变，请重新打开文档".into());
    }
    if !full.starts_with(&root_canon) {
        return Err("文档路径越出工作区".into());
    }
    // 技能包边界（规范化之后；与读侧 / 兜底 / 任务窗重读同一把尺子）：包内别名
    // 不得换包 / 出包，边界按平台路径口径比较（codex R1 P1-02）。
    check_skill_pkg_boundary(root, path, &full).map_err(|e| e.to_string())?;
    // 解析后（跟随一切链接/别名到真身）再核对：真实相对路径不得落入点开头的
    // 运行时目录（父目录别名把保存引到 .attachments 内也算命中，codex P1-1）。
    let rel_from_root = full
        .strip_prefix(&root_canon)
        .map_err(|_| "文档路径越出工作区".to_string())?;
    if let Some(canonical_rel) = host_doc_rel_under(&root_canon, &full) {
        ensure_doc_not_sensitive(&canonical_rel)?;
    } else {
        return Err("文档路径无法归一，已拒绝".into());
    }
    if rel_from_root
        .components()
        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
    {
        return Err("不允许保存到点开头的运行时目录（如 .attachments）".into());
    }
    let real_name = full
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !is_markdown_doc(&real_name) {
        return Err("保存目标不是 Markdown 文档（路径别名被拒绝）".into());
    }
    // 运行时保留对象（codex R1 P1-5）：真实落点命中 state.sqlite 族或
    // bots/groups 群房间子树一律拒绝（别名落点也要拦，复用既有判定）。
    if is_state_db_target(root, &full) || is_room_state_target(root, &full) {
        return Err("保存目标命中运行时保留文件，已拒绝".into());
    }
    Ok(full)
}

/// 保存路径解析失败时的引导：`文档文件不存在` 往往是旧任务窗 / 旧阅读器仍
/// 持有回退前的短路径，或文件已被移动 / 删除——保存只做精确解析不换目标，
/// 明确提示重开文档拿到最新路径（v2.8.83）。
fn save_resolve_hint(err: String) -> String {
    if err.contains("文档文件不存在") {
        format!("{err}（文档可能已移动或来源已过期，请重新打开文档后再保存）")
    } else {
        err
    }
}

/// 读工作区文档文件（路径守卫 + 大小上限），返回原始字节。
/// 内置阅读器 Markdown 保存核心（调用方必须已持有该规范路径的
/// [`rclaw_tools::files::workspace_file_mutation_lock`]，与 agent 的 write/edit
/// 工具同一把锁——重读→哈希校验→原子替换整个临界区串行化，codex 方案评审
/// P0-2）。以「读时哈希」做并发写校验：当前磁盘字节与前端持有的基线哈希不一致
/// （编辑期间被 agent/其它程序改写）就拒绝覆盖。原子写，返回新内容的 SHA-256 hex。
fn save_workspace_doc_locked(
    root: &std::path::Path,
    rel_path: &str,
    full: &std::path::Path,
    content: &[u8],
    expected_sha256: &str,
    expected_previous_identity: Option<&str>,
) -> Result<(String, String), String> {
    // NUL 与读侧「疑似二进制只读」同一策略（codex R1 P2-5）：md 正文不该有 NUL。
    if content.contains(&0u8) {
        return Err("内容包含 NUL 字符（疑似二进制），无法保存".into());
    }
    if content.len() as u64 > MEDIA_MAX_BYTES {
        return Err(format!(
            "内容超过大小上限（{} MB）",
            MEDIA_MAX_BYTES / 1024 / 1024
        ));
    }
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("缺少有效的读时哈希，无法安全保存（请重新打开文档）".into());
    }
    // 旧文件也限量读（P1-2）：metadata 与读取之间增长逃不过「上限+1」截断。
    let (current, before_identity) = read_regular_file_capped_with_identity(full)?;
    let previous = expected_previous_identity.filter(|value| !value.trim().is_empty());
    if let Some(previous) = previous {
        if before_identity != previous {
            return Err("文件对象已被外部替换，保存被拒绝；请关闭后重新打开文档再编辑".into());
        }
    }
    if doc_sha256_hex(&current) != expected {
        return Err(
            "文档已被其它程序（或 agent）改写，保存被拒绝；请关闭后重新打开文档再编辑".into(),
        );
    }
    // 与 document_save 同口径的原子 CAS 替换（同目录独占临时文件 + 交换/备份
    // 替换 + 双侧身份/摘要复核）：不覆盖外部写者的并发更新，冲突时双方版本都保留。
    let (new_version, new_identity) = documents::atomic_replace_verified(
        root,
        rel_path,
        previous.unwrap_or(""),
        &expected,
        content,
    )?;
    Ok((new_version, new_identity))
}

fn host_doc_rel_under(root: &std::path::Path, full: &std::path::Path) -> Option<String> {
    let rel = full.strip_prefix(root).ok()?;
    #[cfg(windows)]
    {
        let text = rel.to_str()?.replace('\\', "/");
        let text = text.trim_start_matches('/');
        if text.is_empty()
            || text
                .split('/')
                .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        {
            return None;
        }
        Some(text.to_string())
    }
    #[cfg(not(windows))]
    {
        let mut parts: Vec<&str> = Vec::new();
        for component in rel.components() {
            match component {
                std::path::Component::Normal(segment) => {
                    let text = segment.to_str()?;
                    if text.is_empty() || text == "." || text == ".." {
                        return None;
                    }
                    parts.push(text);
                }
                _ => return None,
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("/"))
        }
    }
}

/// 从同一已打开句柄计算保存后版本/大小/修改时间/对象身份（锁内防路径替换）。
fn saved_file_facts_from_handle(
    full: &std::path::Path,
) -> Result<(String, i64, i64, String), String> {
    use std::io::Read;
    let file = rclaw_tools::files::open_regular_file(full)
        .map_err(|e| format!("读取保存结果失败: {e}"))?;
    let real = handle_path(&file)
        .map(normalize_handle_path)
        .ok_or_else(|| "无法核对保存结果真实路径".to_string())?;
    if !same_path_key(&real, full) {
        return Err("保存结果路径发生变化".to_string());
    }
    let meta = file
        .metadata()
        .map_err(|e| format!("读取保存结果失败: {e}"))?;
    if !meta.is_file() {
        return Err("保存结果不是普通文件".to_string());
    }
    let modified_at = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let identity = rclaw_store::document::file_object_identity_from_handle(&file);
    if identity.is_empty() {
        return Err("无法取得保存后的文件对象身份".into());
    }
    let mut reader = file.take(MEDIA_MAX_BYTES.saturating_add(1));
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取保存结果失败: {e}"))?;
    if bytes.len() as u64 > MEDIA_MAX_BYTES {
        return Err("保存结果超过大小上限".to_string());
    }
    let version = doc_sha256_hex(&bytes);
    Ok((version, bytes.len() as i64, modified_at, identity))
}

/// 可信保存后共享的索引刷新路径（聊天卡异步保存 / Android JNI 阻塞保存 / 文件工具）：
/// 仅在写前记录身份已知且写后版本与本次写入一致时刷新；记录缺失/重建不复活旧 ID。
pub(crate) fn refresh_trusted_document_index(
    session: &rclaw_store::SessionStore,
    base: &std::path::Path,
    full: &std::path::Path,
    saved_version: &str,
    previous_identity: Option<&str>,
    installed_identity: &str,
) -> Result<(), String> {
    let Some(previous) = previous_identity.filter(|value| !value.trim().is_empty()) else {
        return Ok(());
    };
    let Some(rel) = host_doc_rel_under(base, full) else {
        return Err("保存路径不在工作区根内，索引未刷新".into());
    };
    let root_key = base.to_string_lossy().into_owned();
    let (actual_version, size, modified_at, new_identity) = saved_file_facts_from_handle(full)?;
    if actual_version != saved_version.trim().to_ascii_lowercase() {
        return Err("保存后文件版本与写入版本不一致，索引未刷新".into());
    }
    if new_identity != installed_identity {
        return Err("保存后的文件对象与本次写入对象不一致，索引未刷新".into());
    }
    let outcome = session
        .documents()
        .update_trusted_existing_outcome(
            &root_key,
            &rel,
            size,
            &actual_version,
            modified_at,
            previous,
            &new_identity,
            None,
        )
        .map_err(|e| e.to_string())?;
    match outcome {
        rclaw_store::document::TrustedExistingUpdate::Updated => Ok(()),
        // 「该路径没有索引行」≠「刷新失败」（codex R7 #45）：本就未入索引的
        // 普通文件没有可刷新的对象，静默成功即可，绝不能入队一条永远无法
        // 解析的核对记录。既有记录存在但身份/状态不匹配才是真失败。
        rclaw_store::document::TrustedExistingUpdate::NoIndexRow => Ok(()),
        rclaw_store::document::TrustedExistingUpdate::Rejected => {
            Err("文档索引记录已变化或待核对，未刷新".into())
        }
    }
}

/// 可信保存已落盘但索引刷新失败时把核对记录持久入队（替代仅记日志），
/// 由后续扫描/打开时按当前文件对象身份条件刷新索引。返回 Err 表示入队失败
/// （codex R7 #13：调用方必须把失败暴露给编辑器，不允许静默成功——否则后续
/// 扫描会把已保存的新身份当成外部替换退役掉）。文件事实（大小/修改时间）在
/// 替换现场尽力捕获；读取失败时入队不携带事实（值为 null），由重放侧在锁内
/// 重新核对补齐，绝不因瞬时元数据故障把整条记录丢掉。
fn enqueue_trusted_document_reconciliation(
    session: &rclaw_store::SessionStore,
    base: &std::path::Path,
    full: &std::path::Path,
    previous_identity: &str,
    installed_identity: &str,
    saved_version: &str,
) -> Result<(), String> {
    let Some(rel) = host_doc_rel_under(base, full) else {
        return Err("无法归一文档路径，待核对记录未入队".into());
    };
    let metadata = std::fs::metadata(full).ok();
    let (size, modified_at) = match metadata.as_ref() {
        Some(metadata) => {
            let modified_at = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
                .unwrap_or(0);
            (Some(metadata.len() as i64), Some(modified_at))
        }
        None => (None, None),
    };
    let root_key = base.to_string_lossy().into_owned();
    documents::record_document_reconciliation(
        session,
        serde_json::json!({
            "root_key": root_key,
            "rel_path": rel,
            "previous_identity": previous_identity,
            "new_identity": installed_identity,
            "version": saved_version.trim().to_ascii_lowercase(),
            "size": size,
            "modified_at": modified_at,
        }),
    )
    .map_err(|error| format!("写入待核对记录失败: {error}"))
}

/// 保存时在路径锁内重新验证当前会话对工作区的授权。
struct DocSaveContext {
    session: rclaw_store::SessionStore,
    home: std::path::PathBuf,
    chat_id: Option<String>,
}

/// 内置阅读器 Markdown 保存（`media_doc_read` 的写回侧）：更严路径解析 +
/// 与 agent 写工具同一把规范路径锁 + [`save_workspace_doc_locked`]。返回
/// `(新内容 SHA-256 hex, 新文件对象身份)`——身份随版本一起回传，编辑器把
/// 两个基线字段成组更新（codex R7 #9：原子替换会换对象，只更新哈希会让
/// 下一次保存把应用自己的上一次保存误判成外部替换）。
async fn save_workspace_doc_with_lock(
    roots: &[std::path::PathBuf],
    workspace: Option<String>,
    path: &str,
    content: &[u8],
    expected_sha256: &str,
    expected_identity: Option<String>,
    context: DocSaveContext,
) -> Result<(String, String), String> {
    let DocSaveContext {
        session,
        home,
        chat_id,
    } = context;
    // P2-03（codex R1）+ P2-04（codex R2）：绑定校验、选根、锁内复核、原子落盘
    // 整体在阻塞池——项目工作目录可能是网络盘，同步 canonicalize/读写不得占住
    // async worker。tokio Mutex 的 blocking_lock 不依赖 runtime，阻塞池内取锁与
    // async 写者互斥，锁序不变（本函数只取规范路径锁）。
    let roots = roots.to_vec();
    let path = path.to_string();
    let content = content.to_vec();
    let expected_sha256 = expected_sha256.to_string();
    let expected_identity = expected_identity
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    tauri::async_runtime::spawn_blocking(move || {
        // P1-03（codex R1）+ P1-02（codex R2）：绑定根 = 读取时命中的根身份，
        // 与候选根按**原始字符串直比**（同会话内同一构造方产出，值稳定）——
        // 禁止通过重新解析旧路径改变身份（项目目录被换成指向存储的链接时，
        // canonicalize 会把记录值重解释成存储根，身份即被偷换）。
        let bound_root = match workspace.as_deref() {
            Some(w) if !w.is_empty() => {
                let hit = roots
                    .iter()
                    .find(|candidate| candidate.to_string_lossy() == w);
                Some(
                    hit.ok_or("文档所在工作区已变化，请重新打开文档后再保存")?
                        .clone(),
                )
            }
            // 空串/None：见下方多根拒绝。
            _ => None,
        };
        // P2-01（codex R2）：多根（项目会话）且无有效绑定时直接拒绝——双根
        // 同名同内容时哈希无法区分，无绑定的遍历保存就是「读 A 树写 B 树」。
        // 正常前端恒回传 workspace；缺绑定 = 客户端过期或异常，重开即可。
        if bound_root.is_none() && roots.len() > 1 {
            return Err("文档所在工作区待确认，请重新打开文档后再保存".into());
        }
        // 双根选树：文件在哪棵树就写哪棵。绑定根唯一——守卫拒绝就报错，
        // 绝不静默换树（codex R1 P1-03）。
        let order: &[std::path::PathBuf] = match &bound_root {
            Some(bound) => std::slice::from_ref(bound),
            None => &roots,
        };
        let mut chosen_base = None;
        let mut chosen_full = None;
        let mut last_err = String::new();
        for base in order {
            match resolve_workspace_doc_save_path(base, &path) {
                Ok(full) => {
                    chosen_base = Some(base.clone());
                    chosen_full = Some(full);
                    break;
                }
                Err(e) => last_err = e,
            }
        }
        let (Some(base), Some(full)) = (chosen_base, chosen_full) else {
            return Err(save_resolve_hint(last_err));
        };
        let lock = rclaw_tools::files::workspace_file_mutation_lock(&full.to_string_lossy());
        let _guard = lock.blocking_lock();
        // 锁内复核（codex R1 P1-5）：等锁期间父目录别名/链接可能被换——重新解析
        // 并确认仍解析到同一真实文件，否则拒绝重试。
        let full_now = resolve_workspace_doc_save_path(&base, &path).map_err(save_resolve_hint)?;
        if full_now != full {
            return Err("保存目标在等待期间被移动，已取消（请重试）".into());
        }
        ensure_doc_path_not_sensitive(&full)?;
        // 锁内按当前授权复核项目工作目录（codex R7 #10 / R8 #12）：等锁期间
        // 项目可能被删除/取消目录授权，或会话已从项目 P 移到 Q——必须按发起
        // 会话**当前归属**的项目重新判定，而不是接受任意仍配置的项目；会话
        // 身份缺失时只允许存储根。取数前捕获的授权快照不作数。
        ensure_doc_save_base_authorized(&session, &home, chat_id.as_deref(), &base)?;
        let expected_identity = expected_identity
            .ok_or_else(|| "缺少读时文件身份，请重新打开文档后再保存".to_string())?;
        let rel_path = host_doc_rel_under(&base, &full)
            .ok_or_else(|| "保存目标路径无法归一，已取消保存".to_string())?;
        // codex R9 #25：请求路径与实际 canonical 相对路径都过共享敏感策略。
        ensure_doc_not_sensitive(&path)?;
        ensure_doc_not_sensitive(&rel_path)?;
        // codex R9 #24：未知/未验证来源不得经聊天卡保存获得可写与编辑信任
        // （必须在写盘前按现有索引记录的来源/身份复核）。
        let root_key = base.to_string_lossy();
        // codex R10 #27：先把本路径待核对的受信任迁移链落到索引，避免上一次
        // 保存返回的新身份（B）因索引仍停 A 而把本次保存永久拒掉。
        documents::reconcile_pending_edit_transition(&session, &root_key, &rel_path)?;
        if !doc_record_edit_trusted(&session, &root_key, &rel_path, &expected_identity)? {
            return Err("文档来源未验证或对象已变化，只读不可编辑；请重新扫描或打开文档".into());
        }
        let (new_version, new_identity) = save_workspace_doc_locked(
            &base,
            &rel_path,
            &full,
            &content,
            &expected_sha256,
            Some(&expected_identity),
        )?;
        // 可信保存路径（聊天卡阅读器编辑）已原子替换文件对象：在仍持锁时把既有
        // 文档索引的文件身份与事实刷新到新值，保留收藏/来源/查看历史，避免随后的
        // 扫描把它当作外部替换而墓碑化/重键。核对入队失败必须对编辑器可见
        // （codex R7 #13）：文件已落盘、基线已推进，但核对记录丢失会让下一次
        // 扫描把本次保存退役掉——按「已保存 + 版本」的明确错误回报。
        if let Err(error) = refresh_trusted_document_index(
            &session,
            &base,
            &full,
            &new_version,
            Some(&expected_identity),
            &new_identity,
        ) {
            if let Err(enqueue_error) = enqueue_trusted_document_reconciliation(
                &session,
                &base,
                &full,
                &expected_identity,
                &new_identity,
                &new_version,
            ) {
                return Err(format!(
                    "文件已保存（新版本 {new_version}），但索引核对记录写入失败，未刷新索引；请重新扫描文档核对: {enqueue_error}"
                ));
            }
            tracing::warn!("保存后文档索引刷新失败，已入队待核对: {error}");
        }
        Ok((new_version, new_identity))
    })
    .await
    .map_err(|e| format!("保存文档任务失败: {e}"))?
}

/// 内置阅读器 Markdown 保存（`media_doc_read` 的写回侧）：见
/// [`save_workspace_doc_with_lock`]。`path` 是读取时回传的 `resolvedPath`
/// （精确命中 = 原请求路径；技能包短路径兜底 = `skills/<技能>/<path>`）——
/// 保存只做精确解析，不再重新搜索，原目标消失就拒绝（codex 方案评审 P1）。
/// 返回新内容的 SHA-256 与**新安装的文件对象身份**（codex R7 #9：前端把两个
/// 基线字段成组更新，下一次保存才不会拒绝应用自己的上一次保存）。
#[derive(Debug, serde::Serialize)]
pub struct MediaDocWriteResult {
    pub version: String,
    pub identity: String,
}

#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri 按前端现有字段名逐项绑定命令参数，合并参数将改变 IPC 协议"
)]
pub async fn media_doc_write(
    state: State<'_, AppState>,
    path: String,
    content: String,
    expected_sha256: String,
    expected_identity: Option<String>,
    blob: Option<String>,
    chat_id: Option<String>,
    workspace: Option<String>,
    storage_only: Option<bool>,
) -> Result<MediaDocWriteResult, String> {
    // 来源绑定（codex R3 P1-5）：同步附件引用（blob）的文档只读——读写两侧
    // 同政策，不给绕过 UI 的调用留口子。磁盘哈希校验保持不变。
    if blob.is_some() {
        return Err("本文档为同步附件引用（只读），无法保存".into());
    }
    // P2-03（codex R2）：媒体回执卡（storageOnly）钉存储根——不查项目归属，
    // 项目目录失效不影响已打开的存储来源文档保存。
    let roots = if storage_only == Some(true) {
        vec![storage_workspace_root(&state.home)]
    } else {
        doc_workspace_roots(&state, chat_id.as_deref()).await?
    };
    // P1-03（codex R1）+ P2-04（codex R2）：读取时命中的根身份（MediaPayload
    // .workspace，Rust 产出）回传钉死同一棵树；绑定校验（canonicalize 对比）在
    // 保存阻塞闭包内做，不占 async worker。
    // codex R8 #12：会话存储必填（缺会话不跳过锁内授权复核），并把发起会话身份
    // 与数据目录一起带入锁内，按会话当前归属重新判定项目授权。
    let session = state.session().ok_or("agent 尚未启动，无法核对文档授权")?;
    let home = state.home.clone();
    let (version, identity) = save_workspace_doc_with_lock(
        &roots,
        workspace,
        &path,
        content.as_bytes(),
        &expected_sha256,
        expected_identity,
        DocSaveContext {
            session,
            home,
            chat_id,
        },
    )
    .await?;
    Ok(MediaDocWriteResult { version, identity })
}

/// 解析聊天卡对应的当前文档代数（codex R7 #11）：卡片生产方只有路径/blob，
/// 文档删除重建后同一历史路径被墓碑挡住——这里按「来源会话 + 消息 + 路径/blob」
/// 找到当前可用记录的 doc_id，让打开/复核路由能绑定新代数。找不到或歧义
/// （同会话同消息命中多个不同 doc_id）返回 None，调用方按旧路径语义处理。
#[tauri::command]
pub async fn media_doc_resolve_card(
    state: State<'_, AppState>,
    path: String,
    chat_id: Option<String>,
    blob: Option<String>,
    msg_id: Option<i64>,
    storage_only: Option<bool>,
) -> Result<Option<String>, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    // codex R10 #63：先按授权候选根解析 canonical 根 + 路径，再在索引里按
    // (root_key, rel_path) 精确选代次；不再丢弃 storage_only 后跨所有索引根
    // 比较原始相对拼写（同相对路径的 storage/project 文档会歧义/误选）。
    let roots = if blob.is_some() || storage_only == Some(true) {
        vec![storage_workspace_root(&state.home)]
    } else {
        doc_workspace_roots(&state, chat_id.as_deref()).await?
    };
    tauri::async_runtime::spawn_blocking(move || -> Result<Option<String>, String> {
        let docs = session.documents();
        let records = docs.list_records(true, true).map_err(|e| e.to_string())?;
        let origins = docs.list_all_origins().unwrap_or_default();
        let chat = chat_id.as_deref().map(str::trim).unwrap_or("");
        let path_norm = path.replace('\\', "/").trim_start_matches('/').to_string();
        // 授权根解析出的 (root_key, 完整相对路径) 集合（精确命中才参与匹配）。
        let mut resolved_pairs: Vec<(String, String)> = Vec::new();
        if !path_norm.is_empty() && blob.is_none() {
            for root in &roots {
                if let Ok(full) = resolve_media_file(root, &path_norm) {
                    if let Some(rel) = host_doc_rel_under(root, &full) {
                        resolved_pairs.push((root.to_string_lossy().into_owned(), rel));
                    }
                }
            }
        }
        let mut matched: Vec<String> = Vec::new();
        for record in records {
            if record.status != "available" {
                continue;
            }
            // blob 卡：按对象 + 来源会话精确匹配（媒体回执卡 storageOnly 也带 blob）。
            let blob_match = blob
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(|blob| {
                    record.kind == "sync_ref"
                        && record.sync_blob.as_deref() == Some(blob)
                        && record.sync_chat.as_deref() == Some(chat)
                })
                .unwrap_or(false);
            // 工作区卡：只有记录根与经授权解析出的 canonical 根一致、且完整
            // 相对路径精确相等才算（basename 不参与；也不跨根拼写比较）。
            let path_match = record.kind == "file"
                && !resolved_pairs.is_empty()
                && resolved_pairs.iter().any(|(root_key, rel)| {
                    record.root_key.as_str() == root_key.as_str()
                        && record.rel_path.as_str() == rel.as_str()
                });
            if !blob_match && !path_match {
                continue;
            }
            // 来源必须挂在同一会话上；带消息 id 时还要对上同一消息行。
            // 无会话上下文（chat 为空）时不按来源过滤，唯一性由聚合处判重。
            if !chat.is_empty() {
                let Some(record_origins) = origins.get(&record.doc_id) else {
                    continue;
                };
                let origin_hit = record_origins.iter().any(|origin| {
                    origin.chat_id == chat
                        && msg_id.is_none_or(|msg_id| origin.message_id == Some(msg_id))
                });
                if !origin_hit {
                    continue;
                }
            }
            if !matched.iter().any(|existing| existing == &record.doc_id) {
                matched.push(record.doc_id.clone());
            }
        }
        match matched.len() {
            1 => Ok(matched.pop()),
            _ => Ok(None),
        }
    })
    .await
    .map_err(|e| format!("解析文档卡失败: {e}"))?
}

/// 任务窗 JNI 保存（`NativeBridge.saveDocContent`）用：DOC_TASK_OPEN_LOCK 句柄。
/// JNI 保存取它的顺序是 OPEN_LOCK → 规范路径锁，与 doc_task_open（OPEN_LOCK，
/// 不碰路径锁）、media_doc_write（只有路径锁）无环，不会死锁。
#[cfg(all(target_os = "android", feature = "apk-host"))]
pub(crate) fn doc_task_open_lock() -> &'static std::sync::Mutex<()> {
    &DOC_TASK_OPEN_LOCK
}

/// JNI 线程（JavaBridge）上的阻塞版保存：与 async 版同一核心与同一把规范路径
/// 锁（tokio Mutex 的 blocking_lock 不依赖 runtime，能正确与 async 写者互斥）。
/// 桌面目标下唯一调用方是 doc_save 并发测试（android-gated 的 JNI 保存是
/// 安卓构建里的调用方）：非安卓目标允许 dead_code。
#[cfg_attr(
    not(all(target_os = "android", feature = "apk-host")),
    allow(dead_code)
)]
#[cfg(test)]
pub(crate) fn save_workspace_doc_with_lock_blocking(
    base: &std::path::Path,
    path: &str,
    content: &[u8],
    expected_sha256: &str,
) -> Result<String, String> {
    let full = resolve_workspace_doc_save_path(base, path).map_err(save_resolve_hint)?;
    let identity = rclaw_store::document::file_object_identity(&full);
    if identity.is_empty() {
        return Err("无法取得文件对象身份".to_string());
    }
    save_workspace_doc_with_lock_blocking_inner(
        base,
        path,
        content,
        expected_sha256,
        Some(&identity),
        None,
        None,
        None,
    )
    .map(|(version, _)| version)
}

/// 文档可编辑来源判定（codex R9 #24）：既有索引记录必须处于 available、对象身份
/// 与本次读/写对象一致，且已有确认来源（document_origin 非空）或持久编辑信任；
/// 未知/未验证来源（含无索引记录）不可编辑/保存，避免保存为未知来源新增编辑信任。
fn doc_record_edit_trusted(
    session: &rclaw_store::SessionStore,
    root_key: &str,
    rel_path: &str,
    expected_identity: &str,
) -> Result<bool, String> {
    let expected_identity = expected_identity.trim();
    if expected_identity.is_empty() {
        return Ok(false);
    }
    let docs = session.documents();
    let Some(record) = docs
        .find_by_path(root_key, rel_path)
        .map_err(|e| format!("读取文档来源失败: {e}"))?
    else {
        return Ok(false);
    };
    if record.kind != "file"
        || record.status != "available"
        || record.root_key != root_key
        || record.rel_path != rel_path
        || record.file_identity.trim().is_empty()
        || record.file_identity.trim() != expected_identity
    {
        return Ok(false);
    }
    if docs
        .edit_trusted(&record.doc_id)
        .map_err(|e| format!("读取文档编辑信任失败: {e}"))?
    {
        return Ok(true);
    }
    let origins = docs
        .list_origins(&record.doc_id)
        .map_err(|e| format!("读取文档来源失败: {e}"))?;
    Ok(!origins.is_empty())
}

/// 已验证索引文档 ID（codex R10 #15）：按根 + 完整相对路径查现有记录，要求
/// available/file 且对象身份与本次打开读到的一致；解析失败返回 None（调用方
/// 回退只读，不注册 docId 为空的可写任务窗/外部编辑快照）。
#[cfg(all(target_os = "android", feature = "apk-host"))]
fn verified_doc_id_for_path(
    session: &rclaw_store::SessionStore,
    root_key: &str,
    rel_path: &str,
    identity: &str,
) -> Result<Option<String>, String> {
    let identity = identity.trim();
    if identity.is_empty() || root_key.is_empty() || rel_path.is_empty() {
        return Ok(None);
    }
    let docs = session.documents();
    let Some(record) = docs
        .find_by_path(root_key, rel_path)
        .map_err(|e| format!("读取文档索引失败: {e}"))?
    else {
        return Ok(None);
    };
    if record.kind != "file"
        || record.status != "available"
        || record.root_key != root_key
        || record.rel_path != rel_path
        || record.file_identity.trim().is_empty()
        || record.file_identity.trim() != identity
    {
        return Ok(None);
    }
    let doc_id = record.doc_id.trim();
    Ok((!doc_id.is_empty()).then(|| doc_id.to_string()))
}

/// 任务窗查看记账的来源消息行 id（codex R9 #48 + R10 #58）：**使用用户点击的
/// 消息 id**，并对照采用文档的来源记录校验（不再由后端从本会话第一条 origin
/// 反推成另一条消息）；校验不过/未携带一律留空，查看侧退回不带消息区分的严格
/// 字段核对，绝不把查看记到错误消息上。
#[cfg(all(target_os = "android", feature = "apk-host"))]
fn doc_task_clicked_message_id(
    session: &rclaw_store::SessionStore,
    chat_id: &str,
    doc_id: &str,
    blob: &str,
    root_key: &str,
    rel_path: &str,
    clicked_msg_id: Option<i64>,
) -> Option<i64> {
    let clicked = clicked_msg_id.filter(|value| *value > 0)?;
    if chat_id.is_empty() {
        return None;
    }
    let docs = session.documents();
    let record = if !doc_id.is_empty() {
        docs.get(doc_id).ok()??
    } else if !blob.is_empty() {
        // blob 卡：按 blob + 来源会话 + 完整存储路径找唯一记录（歧义不猜）。
        let records = docs.list_records(true, true).ok()?;
        let path_norm = rel_path.replace('\\', "/");
        let path_norm = path_norm.trim_start_matches('/').to_string();
        let mut hits = records.into_iter().filter(|record| {
            record.kind == "sync_ref"
                && record.status == "available"
                && record.sync_blob.as_deref() == Some(blob)
                && record.sync_chat.as_deref() == Some(chat_id)
                && doc_record_origin_message_id(&docs, record, chat_id) == Some(clicked)
                && {
                    let tail = record
                        .sync_path
                        .as_deref()
                        .and_then(|sync_path| sync_path.rsplit('\u{1f}').next())
                        .unwrap_or("")
                        .replace('\\', "/");
                    let tail = tail.trim_start_matches('/');
                    !path_norm.is_empty() && tail == path_norm
                }
        });
        let record = hits.next()?;
        if hits.next().is_some() {
            return None;
        }
        record
    } else {
        if root_key.is_empty() || rel_path.is_empty() {
            return None;
        }
        docs.find_by_path(root_key, rel_path).ok()??
    };
    if record.kind == "sync_ref" {
        return (doc_record_origin_message_id(&docs, &record, chat_id) == Some(clicked))
            .then_some(clicked);
    }
    let origins = docs.list_origins(&record.doc_id).ok()?;
    origins
        .iter()
        .any(|origin| origin.chat_id == chat_id && origin.message_id == Some(clicked))
        .then_some(clicked)
}

/// 单条记录的来源消息 id：sync_ref 的消息行 id 内嵌在 sync_path
/// （`sid\u{1f}message_id\u{1f}path`）；工作区记录取本会话 conversation 来源里
/// 带消息 id 的那条（与查看确认侧同构）。
#[cfg(all(target_os = "android", feature = "apk-host"))]
fn doc_record_origin_message_id(
    docs: &rclaw_store::document::DocumentStore,
    record: &rclaw_store::document::DocumentRecord,
    chat_id: &str,
) -> Option<i64> {
    if record.kind == "sync_ref" {
        let sync_path = record.sync_path.as_deref()?;
        let mut fields = sync_path.splitn(3, '\u{1f}');
        let (_sid, message_id, path) = (fields.next()?, fields.next()?, fields.next()?);
        if path.is_empty() {
            return None;
        }
        return message_id.parse::<i64>().ok();
    }
    let origins = docs.list_origins(&record.doc_id).ok()?;
    origins
        .iter()
        .find(|origin| {
            origin.origin_type == "conversation"
                && origin.chat_id == chat_id
                && origin.message_id.is_some()
        })
        .and_then(|origin| origin.message_id)
}

/// 桌面阅读器保存（聊天卡/文件面板）的锁内当前授权复核（codex R8 #12）：
/// 存储根恒可写；项目根必须等于**发起会话当前归属项目**的有效目录（会话从 P
/// 移到 Q 后 P 即使仍配置也不再授权本会话的排队保存；会话身份缺失/纯分组/
/// 项目失效一律拒绝）。与 `doc_workspace_roots` 的读侧口径一致，但每次保存
/// 在文件锁内重查当前归属。
fn ensure_doc_save_base_authorized(
    session: &rclaw_store::SessionStore,
    home: &std::path::Path,
    chat_id: Option<&str>,
    base: &std::path::Path,
) -> Result<(), String> {
    let storage = storage_workspace_root(home);
    if same_path_key(&storage, base) {
        return Ok(());
    }
    let Some(chat_id) = chat_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return Err("文档所属项目工作区授权已移除，请重新打开文档后再保存".into());
    };
    let layout = session.layout();
    let source = session
        .projects()
        .project_dir_source(CHANNEL_DESKTOP, chat_id)
        .map_err(|e| format!("读取项目授权失败: {e}"))?;
    let authorized = match source {
        rclaw_store::project::DirSource::Project(dir) => {
            rclaw_runtime::turn::validate_workspace_hint(&dir, layout)
                .is_some_and(|root| same_path_key(&root, base))
        }
        _ => false,
    };
    if authorized {
        Ok(())
    } else {
        Err("文档所属项目工作区授权已移除，请重新打开文档后再保存".into())
    }
}

/// Android 任务窗 JNI 保存：与异步保存共享同一可信索引刷新路径（写前记录身份
/// → 写后身份/版本核对 → 条件刷新），避免合法 Android 编辑被浏览器当成外部替换。
/// codex R9 #7/#24/#25：携带采纳的 chat 身份与 home，锁内按会话当前归属项目
/// 授权（与 media_doc_write 同一 `ensure_doc_save_base_authorized`），并复核
/// 来源编辑信任与敏感文档策略。
#[cfg_attr(
    not(all(target_os = "android", feature = "apk-host")),
    allow(dead_code)
)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn save_workspace_doc_with_lock_blocking_and_index(
    base: &std::path::Path,
    path: &str,
    content: &[u8],
    expected_sha256: &str,
    expected_identity: &str,
    session: &rclaw_store::SessionStore,
    home: &std::path::Path,
    chat_id: Option<&str>,
) -> Result<(String, String), String> {
    save_workspace_doc_with_lock_blocking_inner(
        base,
        path,
        content,
        expected_sha256,
        Some(expected_identity),
        Some(session),
        Some(home),
        chat_id,
    )
}

#[allow(clippy::too_many_arguments)]
fn save_workspace_doc_with_lock_blocking_inner(
    base: &std::path::Path,
    path: &str,
    content: &[u8],
    expected_sha256: &str,
    expected_identity: Option<&str>,
    session: Option<&rclaw_store::SessionStore>,
    home: Option<&std::path::Path>,
    chat_id: Option<&str>,
) -> Result<(String, String), String> {
    // 身份检查要求调用方传入 **canonical** 候选根（JNI：meta.base / validate
    // 返回值 / canonical 存储根；测试传 canonical 化后的临时目录根）。入口不再
    // canonicalize——项目根被换成指向存储的链接时，入口重解释会绕过身份检查
    // （codex R5 P1-01）。
    let full = resolve_workspace_doc_save_path(base, path).map_err(save_resolve_hint)?;
    let lock = rclaw_tools::files::workspace_file_mutation_lock(&full.to_string_lossy());
    let _guard = lock.blocking_lock();
    // 锁内复核（同上）：等锁期间目标身份可能变化。
    let full_now = resolve_workspace_doc_save_path(base, path).map_err(save_resolve_hint)?;
    if full_now != full {
        return Err("保存目标在等待期间被移动，已取消（请重试）".into());
    }
    ensure_doc_path_not_sensitive(&full)?;
    let expected_identity = expected_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "缺少读时文件身份，请重新打开文档后再保存".to_string())?;
    if let Some(session) = session {
        // codex R9 #7：与 media_doc_write 相同的锁内会话级项目授权（聊天 P→Q
        // 后旧安卓任务不得再写 P）；home 缺失时 fail-closed（仅存储根无法判定）。
        if let Some(home) = home {
            ensure_doc_save_base_authorized(session, home, chat_id, base)?;
        } else {
            return Err("缺少数据目录，无法核对文档项目授权".into());
        }
    }
    let rel_path = host_doc_rel_under(base, &full)
        .ok_or_else(|| "保存目标路径无法归一，已取消保存".to_string())?;
    // codex R9 #25：敏感配置/凭据文档拒绝保存（请求路径与实际归一后的路径）。
    ensure_doc_not_sensitive(path)?;
    ensure_doc_not_sensitive(&rel_path)?;
    // codex R9 #24：未知/未验证来源不得经保存新增编辑信任。
    if let Some(session) = session {
        let root_key = base.to_string_lossy();
        // codex R10 #27：同样先应用本路径待核对的受信任身份迁移链。
        documents::reconcile_pending_edit_transition(session, &root_key, &rel_path)?;
        if !doc_record_edit_trusted(session, &root_key, &rel_path, expected_identity)? {
            return Err("文档来源未验证或对象已变化，只读不可编辑；请重新打开文档".into());
        }
    }
    let (new_version, new_identity) = save_workspace_doc_locked(
        base,
        &rel_path,
        &full,
        content,
        expected_sha256,
        Some(expected_identity),
    )?;
    if let Some(session) = session {
        if let Err(error) = refresh_trusted_document_index(
            session,
            base,
            &full,
            &new_version,
            Some(expected_identity),
            &new_identity,
        ) {
            // 入队失败必须可见（codex R7 #13）：按「已保存 + 版本」的明确错误
            // 回报，不静默成功——否则后续扫描会把本次保存当成外部替换退役。
            if let Err(enqueue_error) = enqueue_trusted_document_reconciliation(
                session,
                base,
                &full,
                expected_identity,
                &new_identity,
                &new_version,
            ) {
                return Err(format!(
                    "文件已保存（新版本 {new_version}），但索引核对记录写入失败，未刷新索引；请重新扫描文档核对: {enqueue_error}"
                ));
            }
            tracing::warn!("Android 保存后文档索引刷新失败，已入队待核对: {error}");
        }
    }
    Ok((new_version, new_identity))
}

/// Android 独立文档任务窗打开结果（v2.8.83，codex R1 P2-04）：
/// - `launched=true`：任务窗已拉起，`verified` = 字节通过同步附件核对。
/// - `launched=false`：未拉起。`fallback=true` 表示任务窗宿主 / 桥接失败（可自动
///   回退应用内阅读器；`workspace` / `resolved_path` 带回已定位的绑定，回退阅读器
///   沿用它，避免二次搜索选到另一份）；`fallback=false` 表示定位类失败（缺文件 /
///   歧义 / 守卫拒绝 / 根失效）——直接提示、不自动回退重搜。
#[derive(Debug, Serialize)]
pub struct DocTaskOpenResult {
    pub launched: bool,
    pub verified: bool,
    pub message: Option<String>,
    pub fallback: bool,
    pub workspace: Option<String>,
    // serde 键名与前端对齐（camelCase，同 MediaPayload.resolvedPath）。
    #[serde(rename = "resolvedPath")]
    pub resolved_path: Option<String>,
}

/// `doc_task_open` 的落盘/清理/拉起串行锁：载荷与 meta 的清理、写入、拉起
/// DocTaskActivity 必须成一组，否则连续点两张文档卡会互相清掉文件或让
/// meta/Intent 与载荷内容错配。
#[cfg(all(target_os = "android", feature = "apk-host"))]
static DOC_TASK_OPEN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 一份已发布的文档任务代次（载荷/meta/指针全部原子落盘后的产物）。
#[cfg(all(target_os = "android", feature = "apk-host"))]
pub(crate) struct PublishedDocTask {
    /// 内容标识（字节 SHA-256 前 12 字节 hex）：载荷文件按它寻址。
    pub content_id: String,
    /// 全量 SHA-256（md 编辑保存的「读时哈希」基线）。
    pub content_sha256: String,
    /// 文档身份（path|chatId|blob 哈希）：回滚与 JNI 保存方定位同篇文件用。
    pub doc_key: String,
    /// 代次串（与指针/meta 文件名一致）。
    pub gen: String,
    pub payload: String,
    pub meta_path: std::path::PathBuf,
    pub pointer_path: std::path::PathBuf,
    /// latest 指针本轮是否被重写（false = 指针滞留/不可读被跳过，Activity 有
    /// 本篇最新代扫描兜底）。回滚路径用。
    pub pointer_written: bool,
    pub prev_pointer: Option<String>,
}

/// 文档身份串哈希：`path|chatId|blob|workspace` 身份串的 SHA-256 前 12 字节 hex
/// （与桌面 readerId 同口径，JSON 数组序列化避免分隔符歧义）。同一篇（同路径同
/// 来源同树）再点复用原任务卡，不同文档（哪怕内容相同）各自一张卡、各自一份
/// meta。workspace 是选中的工作区根（canonical 绝对路径串，codex R1 P1-05）——
/// 双根下两树同名文档必须各自成卡，否则存储旧代的脏稿保存会按最新 meta 写进
/// 另一棵树。`workspace` None 仅兼容测试路径。
#[cfg(all(target_os = "android", feature = "apk-host"))]
pub(crate) fn doc_task_doc_key(
    path: &str,
    chat_id: Option<&str>,
    blob: Option<&str>,
    workspace: Option<&std::path::Path>,
) -> String {
    use sha2::{Digest, Sha256};
    let workspace_str = workspace
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let identity = serde_json::to_vec(&(
        path,
        chat_id.unwrap_or(""),
        blob.unwrap_or(""),
        workspace_str.as_str(),
    ))
    .unwrap_or_else(|_| {
        format!(
            "{path}|{}|{}|{}",
            chat_id.unwrap_or(""),
            blob.unwrap_or(""),
            workspace_str,
        )
        .into_bytes()
    });
    Sha256::digest(&identity)
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// meta gen 代次串（`nanos-pid-seq` 十六进制三元组）→ 可比较值；解析失败的份
/// 当作最旧（不参与最新代竞选）。
#[cfg(all(target_os = "android", feature = "apk-host"))]
pub(crate) fn doc_task_gen_key(gen: &str) -> (u64, u64, u64) {
    let parts: Vec<u64> = gen
        .split('-')
        .map(|part| u64::from_str_radix(part, 16).unwrap_or(0))
        .collect();
    (
        *parts.first().unwrap_or(&0),
        *parts.get(1).unwrap_or(&0),
        *parts.get(2).unwrap_or(&0),
    )
}

/// gen 串 → 可比较三元组（android_host 退役旧代用，pub(crate) 供 JNI 侧调用）。
#[cfg(all(target_os = "android", feature = "apk-host"))]
pub(crate) fn doc_task_gen_key_of(gen: &str) -> (u64, u64, u64) {
    doc_task_gen_key(gen)
}

/// 定位本篇文档最新有效代的 meta 路径：latest 指针 + 本篇全部代次扫描两路
/// 候选（均核对 revoked 标记、meta 可读、JSON 合法、payload 在盘——悬空指针/
/// 无载荷/失效代跳过），按 gen 取最新有效代；全部无效返回 None（保存侧
/// fail-closed）。任务窗编辑保存（JNI）凭它做同篇/可写复核（codex R3 P1-2）。
#[cfg(all(target_os = "android", feature = "apk-host"))]
pub(crate) fn doc_task_latest_meta_path(
    home: &std::path::Path,
    doc_key: &str,
) -> Option<std::path::PathBuf> {
    let payload_dir = home.join("doc_task");
    let prefix = format!("meta-{doc_key}-");
    let mut candidates: Vec<((u64, u64, u64), std::path::PathBuf)> = Vec::new();
    let mut push_candidate = |meta_path: std::path::PathBuf| {
        let name = match meta_path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name.to_string(),
            None => return,
        };
        let gen = match name
            .strip_prefix(&prefix)
            .and_then(|n| n.strip_suffix(".json"))
        {
            Some(gen) => gen.to_string(),
            None => return,
        };
        // revoked 标记的失效代不参与（Rust 回滚写、Activity 扫描同规则；命名
        // `revoked-{doc_key}-{gen}.json` 三方一致——codex R4 P1-1）。
        if payload_dir
            .join(format!("revoked-{doc_key}-{gen}.json"))
            .is_file()
        {
            return;
        }
        candidates.push((doc_task_gen_key(&gen), meta_path));
    };
    // ① latest 指针（内容为最新代 meta 路径，单写者原子重写）。
    let pointer_path = payload_dir.join(format!("latest-{doc_key}.json"));
    if let Ok(pointer_text) = std::fs::read_to_string(&pointer_path) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&pointer_text) {
            if let Some(meta_path) = value.get("meta").and_then(|x| x.as_str()) {
                push_candidate(std::path::PathBuf::from(meta_path));
            }
        }
    }
    // ② 本篇全部代次扫描（指针滞留/失效时的兜底）。
    if let Ok(entries) = std::fs::read_dir(&payload_dir) {
        for entry in entries.flatten() {
            // DirEntry::file_name 返回 OsString（非 Option），走 lossy 转换
            // （codex R4 P0-2：OsString 没有 and_then，android 块 E0599）。
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&prefix) && name.ends_with(".json") {
                push_candidate(payload_dir.join(&name));
            }
        }
    }
    // 候选有效性（codex R1 P1-3 / R3 P1-2）：meta 可读、JSON 合法、payload 在盘，
    // 按 gen 取最新有效代；全部无效才返回 None（保存侧 fail-closed）。
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.dedup_by(|a, b| a.1 == b.1);
    for (_, path) in candidates {
        let valid = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| {
                v.get("payload")
                    .and_then(|x| x.as_str())
                    .map(std::path::PathBuf::from)
            })
            .map(|payload| payload.is_file())
            .unwrap_or(false);
        if valid {
            return Some(path);
        }
    }
    None
}

/// 载荷孤儿回收（必须在 DOC_TASK_OPEN_LOCK 锁内调用）：删除不被任何现存 meta
/// 引用的 payload-*。引用扫描 fail-safe——任何读取/解析失败放弃整轮回收。
#[cfg(all(target_os = "android", feature = "apk-host"))]
pub(crate) fn reclaim_doc_task_orphans(home: &std::path::Path) {
    let payload_dir = home.join("doc_task");
    let mut referenced_payloads: Vec<std::path::PathBuf> = Vec::new();
    let mut scan_failed = false;
    if let Ok(entries) = std::fs::read_dir(&payload_dir) {
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    scan_failed = true;
                    break;
                }
            };
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_meta = p.is_file() && (name.starts_with("meta-") || name == "meta.json");
            if !is_meta {
                continue;
            }
            let referenced = std::fs::read_to_string(&p)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| {
                    v.get("payload")
                        .and_then(|x| x.as_str())
                        .map(std::path::PathBuf::from)
                });
            match referenced {
                Some(referenced) => referenced_payloads.push(referenced),
                None => {
                    scan_failed = true;
                    break;
                }
            }
        }
    } else {
        scan_failed = true;
    }
    if scan_failed {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(&payload_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_payload = p.is_file() && name.starts_with("payload-") && !name.ends_with(".tmp");
            if !is_payload {
                continue;
            }
            if !referenced_payloads.iter().any(|r| r == &p) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// 载荷文件内容核对（codex R8 #6）：必须是非链接普通文件且 SHA-256 与本次发布
/// 内容一致才允许复用内容寻址载荷；既有共享载荷被外部改写/破坏时不得复用。
#[cfg(all(target_os = "android", feature = "apk-host"))]
fn doc_task_payload_matches(path: &std::path::Path, expected_sha256: &str) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || is_redirect_meta(&meta) {
        return false;
    }
    std::fs::read(path)
        .map(|existing| doc_sha256_hex(&existing) == expected_sha256)
        .unwrap_or(false)
}

/// 发布一份文档任务代次（载荷内容寻址落盘 + meta 原子写 + latest 指针原子重写 +
/// .tmp 残片清理）。调用方必须已持有 [`DOC_TASK_OPEN_LOCK`]——指针「只由锁内
/// 单写者写」的不变量靠它维持；任务窗编辑保存（JNI saveDocContent）发布新代时
/// 同样先取这把锁。返回的 [`PublishedDocTask`] 携带回滚与 Activity 状态同步所需
/// 的全部句柄。
#[cfg(all(target_os = "android", feature = "apk-host"))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_doc_task_generation(
    home: &std::path::Path,
    doc_key: &str,
    display: &str,
    path: &str,
    theme: &str,
    bytes: &[u8],
    extension: &str,
    writable: bool,
    workspace_base: &std::path::Path,
    file_identity: &str,
    doc_id: &str,
    blob: &str,
    chat_id: &str,
    msg_id: &str,
) -> Result<PublishedDocTask, String> {
    let payload_dir = home.join("doc_task");
    std::fs::create_dir_all(&payload_dir).map_err(|e| format!("创建文档任务目录失败: {e}"))?;
    // 两类标识分离：
    // - 内容标识 content_id = 文档字节 SHA-256 前 12 字节 hex：载荷文件按它
    //   寻址（同内容复用同一文件）；meta 里带回给 Activity，onNewIntent 凭
    //   它判断同文档内容变化是否重载。
    let content_id: String = {
        use sha2::{Digest, Sha256};
        Sha256::digest(bytes)
            .iter()
            .take(12)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    // 全量 SHA-256：md 编辑保存（任务窗 writeContent 桥）的「读时哈希」基线。
    let content_sha256 = doc_sha256_hex(bytes);
    // 内容寻址载荷保持**不可变**（codex R8 #6）：既有同名文件必须先核对
    // 非链接普通文件 + 内容摘要一致才复用；不符（旧版外部编辑破坏/被替换）时
    // 不覆盖共享文件，改写本篇独立的随机后缀载荷，meta 指向新副本。
    let canonical_payload = payload_dir.join(format!("payload-{content_id}.{extension}"));
    let write_payload = |target: &std::path::Path| -> Result<(), String> {
        let tmp_path = payload_dir.join(format!(
            ".payload-{}.tmp",
            rclaw_sync::ids::random_hex::<8>()
        ));
        std::fs::write(&tmp_path, bytes).map_err(|e| format!("写入文档载荷失败: {e}"))?;
        if let Err(e) = std::fs::rename(&tmp_path, target) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("写入文档载荷失败: {e}"));
        }
        if !doc_task_payload_matches(target, &content_sha256) {
            return Err("写入文档载荷后内容校验失败".to_string());
        }
        Ok(())
    };
    let canonical_missing = matches!(
        std::fs::symlink_metadata(&canonical_payload),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    );
    let payload_path = if canonical_missing {
        write_payload(&canonical_payload)?;
        canonical_payload
    } else if doc_task_payload_matches(&canonical_payload, &content_sha256) {
        canonical_payload
    } else {
        let unique_payload = payload_dir.join(format!(
            "payload-{content_id}-{}.{extension}",
            rclaw_sync::ids::random_hex::<8>()
        ));
        write_payload(&unique_payload)?;
        unique_payload
    };
    let payload = payload_path.to_string_lossy().to_string();
    // latest 指针路径与旧内容备份（先于 gen 计算：gen 取「now 与上一代
    // nanos+1」较大者，系统时钟回拨不会让代次排序反向）。
    let pointer_path = payload_dir.join(format!("latest-{doc_key}.json"));
    let pointer_exists = pointer_path.exists();
    let prev_pointer: Option<String> = if pointer_exists {
        std::fs::read_to_string(&pointer_path).ok()
    } else {
        None
    };
    // 指针存在但读不到：本轮跳过指针更新（绝不覆盖未知内容）；Activity
    // 冷重建有「扫描本篇最新有效 meta」兜底，不依赖指针。
    let pointer_unreadable = pointer_exists && prev_pointer.is_none();
    let prev_gen_nanos: u64 = prev_pointer
        .as_deref()
        .and_then(|prev| serde_json::from_str::<serde_json::Value>(prev).ok())
        .and_then(|v| v.get("gen").and_then(|x| x.as_str()).map(String::from))
        .and_then(|g| {
            g.split('-')
                .next()
                .and_then(|n| u64::from_str_radix(n, 16).ok())
        })
        .unwrap_or(0);
    // gen 高水位不只看指针：指针写失败滞留/读取失败时，磁盘上本篇现存
    // meta 的最大 gen 仍是事实高水位（读失败的份当作缺席，残余窗口极窄）。
    let mut high_water = prev_gen_nanos;
    let meta_prefix = format!("meta-{doc_key}-");
    if let Ok(entries) = std::fs::read_dir(&payload_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !p.is_file() || !name.starts_with(&meta_prefix) || !name.ends_with(".json") {
                continue;
            }
            let nanos = std::fs::read_to_string(&p)
                .ok()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v.get("gen").and_then(|x| x.as_str()).map(String::from))
                .and_then(|g| {
                    g.split('-')
                        .next()
                        .and_then(|n| u64::from_str_radix(n, 16).ok())
                });
            if let Some(n) = nanos {
                high_water = high_water.max(n);
            }
        }
    }
    // 每篇每代一份 meta 原子落盘（文件名 = 文档身份 + 代次，永不重写已有
    // 文件——并发下 Activity/Rust 各持有各自代次路径，无同一文件竞争）：
    // 最近任务冷重建时 DocTaskActivity 按 EXTRA_META 指向的这份恢复显示
    // 信息；contentId 供 onNewIntent 判断同文档内容变化是否重载。sha256 与
    // writable 供任务窗 md 编辑保存（读时哈希基线 + 可写性判定，都是 Rust
    // 侧权威产出，JS 不得指定）。
    let gen = {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        // as u64：nanos 自 1970 起到 2554 年才溢出 64 位，届时需换排序口径。
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let base = now_nanos.max(high_water.saturating_add(1));
        format!(
            "{base:x}-{:x}-{:x}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        )
    };
    let meta_path = payload_dir.join(format!("meta-{doc_key}-{gen}.json"));
    let meta_json = serde_json::json!({
        "display": display,
        "path": path,
        "payload": payload.as_str(),
        "theme": theme,
        "contentId": content_id.as_str(),
        "gen": gen.as_str(),
        "sha256": content_sha256.as_str(),
        "writable": writable,
        "identity": file_identity,
        "docKey": doc_key,
        // 文档卡工作区根（v2.8.82 项目工作目录读侧对齐）：本篇在打开时命中的
        // 那棵树（项目工作目录或存储根）。任务窗编辑保存（JNI saveDocContent）
        // 凭它把改动写回同一棵树——否则项目会话的文档会写错树。v2.8.81 及更早
        // 的 meta 无此字段 = 存储根（JNI 侧按缺省回退，保持旧行为）。
        "base": workspace_base.to_string_lossy(),
        // 查看记账的身份绑定（codex R8 #40）：精确文档记录 ID + 同步附件/会话
        // 来源，让查看事件按对象/同步引用身份匹配而不是按路径猜。
        // codex R9 #48：来源消息行 id（打开时从索引来源解析，十进制串或空）——
        // 查看确认按它把候选限定到同一来源消息，不按路径/basename 猜。
        "docId": doc_id,
        "blob": blob,
        "chatId": chat_id,
        "msgId": msg_id,
    });
    let meta_tmp = payload_dir.join(format!("meta-{doc_key}-{gen}.json.tmp"));
    std::fs::write(&meta_tmp, meta_json.to_string())
        .map_err(|e| format!("写入文档任务元数据失败: {e}"))?;
    if let Err(e) = std::fs::rename(&meta_tmp, &meta_path) {
        let _ = std::fs::remove_file(&meta_tmp);
        return Err(format!("写入文档任务元数据失败: {e}"));
    }
    // latest 指针原子重写（每篇一份、只由锁内单写者写，内容含 meta 路径与
    // 代次）：冷重建时 Activity 在指针与 extras 之外还会扫描本篇全部代次
    // 取最新有效代，指针滞留/失效不再导致恢复旧代。
    let pointer_written = if pointer_unreadable {
        false
    } else {
        let pointer_tmp = payload_dir.join(format!("latest-{doc_key}.json.tmp"));
        let pointer_json = serde_json::json!({
            "meta": meta_path.to_string_lossy(),
            "gen": gen.as_str(),
        });
        let ok = std::fs::write(&pointer_tmp, pointer_json.to_string()).is_ok()
            && std::fs::rename(&pointer_tmp, &pointer_path).is_ok();
        if !ok {
            let _ = std::fs::remove_file(&pointer_tmp);
        }
        ok
    };
    // 只清理中断写入留下的 .tmp 残片；载荷/meta 的生命周期归用户管——
    // 顶栏 ✕ 关闭任务窗时由 Activity 删本篇 meta（代次独占），这里不做
    // 时限回收。
    if let Ok(entries) = std::fs::read_dir(&payload_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if p.is_file() && name.ends_with(".tmp") {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    // 新代已发布：清除残留的「已采用身份」回退记录，但 codex R9 #8 下若该回退
    // 记录的身份与摘要正好等于本代发布的事实（保存成功但快照失败后重开同一份
    // 文件），保留记录让仍停在旧代的脏稿可验证推进；身份/摘要不匹配才清理。
    let adopted_path = payload_dir.join(format!("adopted-{doc_key}.json"));
    if let Ok(raw) = std::fs::read_to_string(&adopted_path) {
        let keep = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .is_some_and(|value| {
                let identity_matches =
                    value.get("identity").and_then(|x| x.as_str()) == Some(file_identity);
                let sha_matches = value
                    .get("sha256")
                    .and_then(|x| x.as_str())
                    .is_some_and(|sha| sha.eq_ignore_ascii_case(&content_sha256));
                identity_matches && sha_matches
            });
        if !keep {
            let _ = std::fs::remove_file(&adopted_path);
        }
    }
    Ok(PublishedDocTask {
        content_id,
        content_sha256,
        doc_key: doc_key.to_string(),
        gen,
        payload,
        meta_path,
        pointer_path,
        pointer_written,
        prev_pointer,
    })
}

/// Android 独立文档任务窗：读文档（与 media_doc_read 同一核对口径）写入私有
/// 载荷 `doc_task/payload-<内容哈希>.<ext>`（内容寻址：同内容复用同一文件，
/// 缺失才写，`.tmp → rename` 原子发布），并把本篇元数据原子写入
/// `doc_task/meta-<文档身份哈希>-<代次>.json`（文件名含代次、永不重写已有
/// 文件），原子重写 `latest-<文档身份哈希>.json` 指针（冷重建时系统可能沿用
/// 首次 Intent extras——首代 meta——Activity 优先读指针拿最新代），再拉起
/// `DocTaskActivity`。每篇文档以「文档身份哈希（path|chatId|blob）」为 Intent
/// data 稳定标识：intoExisting 按 filterEquals 复用同文档任务、不同文档各开
/// 一张最近任务卡，可同时保留多篇。文件生命周期归用户管：Activity 顶栏 ✕
/// 关闭只删自己那份 meta（代次独占、无并发对象）；载荷孤儿由本命令（单写
/// 者、锁内）按「现存 meta 引用」回收（引用扫描 fail-safe、兼容旧版
/// meta.json），Activity 不删载荷，无跨进程竞态；不做时限回收。仅 Android
/// APK 宿主可用；其它平台返回错误（桌面走应用内阅读器，桌面支持同时保留多
/// 篇）。
#[tauri::command]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri 按前端现有字段名逐项绑定命令参数，合并参数将改变 IPC 协议"
)]
pub async fn doc_task_open(
    state: State<'_, AppState>,
    path: String,
    display: String,
    chat_id: Option<String>,
    blob: Option<String>,
    theme: Option<String>,
    storage_only: Option<bool>,
    doc_id: Option<String>,
    msg_id: Option<i64>,
) -> Result<DocTaskOpenResult, String> {
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        // 定位类失败（缺文件 / 歧义 / 守卫拒绝 / 根失效）：直接提示，不自动回退
        // 应用内阅读器——回退会按原路径再搜一遍，目录变化时可能开到另一份文件
        // （codex R1 P2-04）。
        let locate_fail = |message: String| DocTaskOpenResult {
            launched: false,
            verified: false,
            message: Some(message),
            fallback: false,
            workspace: None,
            resolved_path: None,
        };
        if let Err(e) = doc_mime(&path) {
            return Ok(locate_fail(e));
        }
        // codex R9 #25：请求路径先过共享敏感文档策略（实际解析后的路径在 read 后
        // 再核对；历史同步附件来源检查由 documents.rs 覆盖 item.rel_path）。
        if let Err(e) = ensure_doc_not_sensitive(&path) {
            return Ok(locate_fail(e));
        }
        let home = state.home.clone();
        // P1-02（codex R1）：blob 卡先走对象分流（read_doc_bytes 内），且候选根
        // 恒为存储根——blob 引用的文档按定义在存储侧，项目目录失效不得挡住核对
        // 成功的读取；普通工作区文档才查询双根（项目目录优先）。
        let roots = if blob.is_some() || storage_only == Some(true) {
            vec![storage_workspace_root(&home)]
        } else {
            match doc_workspace_roots(&state, chat_id.as_deref()).await {
                Ok(roots) => roots,
                Err(e) => return Ok(locate_fail(e)),
            }
        };
        let sync = state.sync();
        // 技能包短路径兜底（v2.8.83）：只对普通聊天文档来源启用——blob 同步附件
        // 与媒体回执（storageOnly）恒走精确路径 / 对象流程，不猜路径；空白会话 /
        // 无会话上下文不启用（共用来源判定，codex R1 P2-03）。
        let allow_skill_fallback =
            skill_fallback_source_allowed(chat_id.as_deref(), blob.as_deref(), storage_only, None);
        let read = match read_doc_bytes(
            &roots,
            sync,
            &path,
            chat_id.as_deref(),
            blob.as_deref(),
            allow_skill_fallback,
        )
        .await
        {
            Ok(read) => read,
            Err(e) => return Ok(locate_fail(e)),
        };
        // codex R9 #25：实际解析后的 canonical 相对路径同样受敏感策略约束。
        if let Err(e) = ensure_doc_not_sensitive(&read.resolved_rel) {
            return Ok(locate_fail(e));
        }
        // codex R10 #34：完整 canonical 路径（含祖先目录）同样受敏感策略约束。
        if !read.root_used.as_os_str().is_empty() {
            let full_path = read.root_used.join(&read.resolved_rel);
            if let Err(e) = ensure_doc_path_not_sensitive(&full_path) {
                return Ok(locate_fail(e));
            }
        }
        // 任何工作区落点读取（含同步附件核对失败回退工作区字节，codex R8 #15）
        // 都要核对文档代数与活动索引身份；同步附件成功按对象读取时 root_used
        // 为空，跳过。codex R9 #24：未知/未验证来源（或对象不一致）只读。
        let mut edit_trusted = false;
        if !read.root_used.as_os_str().is_empty() {
            let Some(session) = state.session() else {
                return Ok(locate_fail("agent 尚未启动，无法核对文档代数".into()));
            };
            let root_key = read.root_used.to_string_lossy();
            if let Err(error) = check_chat_doc_link_generation(
                &session,
                &root_key,
                &read.resolved_rel,
                doc_id.as_deref(),
                &read.identity,
            ) {
                return Ok(locate_fail(error));
            }
            match doc_record_edit_trusted(&session, &root_key, &read.resolved_rel, &read.identity) {
                Ok(trusted) => edit_trusted = trusted,
                Err(error) => return Ok(locate_fail(error)),
            }
        }
        let extension = path.rsplit('.').next().unwrap_or("md").to_ascii_lowercase();
        let theme = theme
            .filter(|t| {
                matches!(
                    t.as_str(),
                    "light" | "starry" | "forest" | "sakura" | "cream" | "salt"
                )
            })
            .unwrap_or_else(|| "dark".to_string());
        let display = display.chars().take(160).collect::<String>();
        let workspace_str = if read.root_used.as_os_str().is_empty() {
            None
        } else {
            Some(read.root_used.to_string_lossy().into_owned())
        };

        // P2-03（codex R1）：锁内整段（重读/发布/回滚/回收）全是同步文件 I/O，
        // 项目工作目录可能是网络盘——整体移入阻塞池，锁也在闭包内自取，不跨
        // await 持有 std 锁。锁序不变：OPEN_LOCK 内不取路径锁。
        let resolved_full = read.root_used.join(&read.resolved_rel);
        let save_supported = blob.is_none()
            && !read.root_used.as_os_str().is_empty()
            && documents::platform_atomic_save_supported(
                resolved_full.parent().unwrap_or(read.root_used.as_path()),
            );
        let chat_id_clone = chat_id.clone();
        let blob_clone = blob.clone();
        // meta 身份绑定字段（codex R8 #40 + R10 #15）：精确文档记录 ID 提示 +
        // 同步附件来源。未显式传入 docId 时，按本次已核对的根+路径+对象身份解析
        // 已验证索引 ID；解析不到则保持空串（可写性判据会回退只读）。
        let meta_doc_id = {
            let requested = doc_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let resolved = if requested.is_some() {
                requested
            } else if !read.root_used.as_os_str().is_empty() {
                let root_key_str = read.root_used.to_string_lossy();
                state.session().and_then(|session| {
                    verified_doc_id_for_path(
                        &session,
                        &root_key_str,
                        &read.resolved_rel,
                        &read.identity,
                    )
                    .ok()
                    .flatten()
                })
            } else {
                None
            };
            resolved.unwrap_or_default()
        };
        let meta_blob = blob_clone.clone().unwrap_or_default();
        let meta_chat = chat_id_clone.clone().unwrap_or_default();
        // codex R9 #48 + R10 #58：查看记录使用**用户点击的消息 id**，并对照采用
        // 文档的来源校验。仅未点击具体消息时允许空值；未核实的点击不记查看。
        let meta_msg_id: String = {
            let root_key_str = read.root_used.to_string_lossy().into_owned();
            state
                .session()
                .and_then(|session| {
                    doc_task_clicked_message_id(
                        &session,
                        meta_chat.trim(),
                        &meta_doc_id,
                        &meta_blob,
                        &root_key_str,
                        &read.resolved_rel,
                        msg_id,
                    )
                })
                .map(|value| value.to_string())
                .unwrap_or_else(|| {
                    if msg_id.is_some() {
                        "invalid".into()
                    } else {
                        String::new()
                    }
                })
        };
        let first_root = read.root_used;
        let resolved_rel = read.resolved_rel;
        let bytes = read.bytes;
        let verified = read.verified;
        let read_identity = read.identity;
        // 已定位的绑定（宿主 / 桥接失败回退应用内阅读器时沿用，避免二次搜索）。
        let resolved_rel_result = resolved_rel.clone();
        let outcome = tauri::async_runtime::spawn_blocking(
            move || -> Result<(bool, String), (bool, String)> {
                let _guard = DOC_TASK_OPEN_LOCK
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // 可写性：只有「无同步附件引用」的普通工作区文档可编辑（chatId/blob 引用
                // 的文档被原地改写后，原消息按内容寻址的校验会永久失配，卡片再也打不开
                // ——codex 方案评审 P1-2，与 agent 写工具的冻结副本禁令同一政策）。
                // chatId 只是会话上下文（聊天卡片恒带 sessionKey），不影响可写性。
                // codex R9 #24：未知/未验证来源（无索引记录 / 无来源且无编辑信任 /
                // 对象身份不一致）不得经聊天卡打开变可写。
                // codex R10 #15：可写任务窗/外部编辑快照必须绑定到已验证索引 ID；
                // docId 为空（无记录/身份不符/解析失败）一律回退只读。
                let writable = blob_clone.is_none()
                    && save_supported
                    && edit_trusted
                    && !meta_doc_id.trim().is_empty();
                // P1-3：取数（锁外）与发布（锁内）之间，可写文档可能已被编辑保存——
                // 锁内重读发布，保证发布的代次不比磁盘旧。首读命中（含技能包短路径
                // 兜底）已带回选中的根与完整相对路径：锁内只按该根 + 该相对路径
                // **精确**重读（不再重新搜索，codex 方案评审：取数与发布之间新增
                // 同名文件不得把发布带偏）；选中的根一并交给发布（meta.base），
                // 任务窗保存凭它同树回写。失败按定位类（fallback=false）直接提示。
                let workspace_base;
                let bytes = if writable {
                    let full = resolve_workspace_doc_path(&first_root, &resolved_rel)
                        .map_err(|e| (false, e.to_string()))?;
                    ensure_doc_path_not_sensitive(&full).map_err(|e| (false, e))?;
                    // 锁内重读（codex R7 #1）：必须用带对象身份的限量读取——
                    // 重读命中「另一个对象」（取数与发布之间文件被外部替换成
                    // 新 inode）时，首读的身份（read_identity）已不成立，发布它
                    // 会让任务窗保存以旧对象身份校验失败、或把 A 的字节配上 B
                    // 的身份。身份不符按定位类失败直接拒绝重试。
                    let (fresh, fresh_identity) =
                        read_regular_file_capped_with_identity(&full).map_err(|e| (false, e))?;
                    if fresh_identity != read_identity {
                        return Err((
                            false,
                            "文档对象在打开期间被替换，请重新打开后再试".to_string(),
                        ));
                    }
                    workspace_base = first_root;
                    fresh
                } else {
                    // 只读：同步附件引用按存储根记身份；普通本地文件（例如 Android
                    // 无原子交换能力的卷）仍保留读出时命中的根，只读不改写身份归属。
                    workspace_base = if blob_clone.is_some() || first_root.as_os_str().is_empty() {
                        storage_workspace_root(&home)
                    } else {
                        first_root
                    };
                    bytes
                };
                // P1-05（codex R1）：文档身份纳入选中根——双根下两树同名文档
                // 各自一张任务卡、各自一份 meta；否则存储旧代的脏稿保存会按
                // 最新 meta（项目树）写进另一棵树。v2.8.83 起身份路径用展开后的
                // 完整相对路径（兜底命中 = `skills/<技能>/<path>`）：同一文件的
                // 短路径与完整路径复用同一张任务卡，同根不同技能包各自成卡。
                let doc_key = doc_task_doc_key(
                    &resolved_rel,
                    chat_id_clone.as_deref(),
                    blob_clone.as_deref(),
                    Some(&workspace_base),
                );
                let published = publish_doc_task_generation(
                    &home,
                    &doc_key,
                    &display,
                    &resolved_rel,
                    &theme,
                    &bytes,
                    &extension,
                    writable,
                    &workspace_base,
                    &read_identity,
                    &meta_doc_id,
                    &meta_blob,
                    &meta_chat,
                    &meta_msg_id,
                )
                .map_err(|e| (true, e))?;
                // 注意：打开成功 ≠ 旧代可退役——Activity 可能因脏稿拒收新代仍指向旧代
                // （codex R1 P1-1）。旧代退役只在任务窗编辑保存（页面确认接管）后发生。
                let meta = published.meta_path.to_string_lossy().to_string();
                rclaw_android::start_doc_task(
                    &display,
                    &resolved_rel,
                    &published.payload,
                    &theme,
                    &doc_key,
                    &meta,
                )
                .map_err(|e| {
                    // 任务窗拉起失败：本代 meta 没有对应任务，回滚 meta（删除失败
                    // 重试一次；仍删不掉改名为 failed- 前缀 tombstone——Activity
                    // 扫描与 GC 引用收集都不再把它当 meta，其载荷成为孤儿由下轮
                    // 回收）并把指针原子恢复到打开前的内容——恢复失败则删除指针，
                    // 不留悬空指向已删 meta（Activity 有本篇最新代扫描兜底）。
                    let payload_dir = home.join("doc_task");
                    if std::fs::remove_file(&published.meta_path).is_err() {
                        let failed =
                            payload_dir.join(format!("failed-{}-{}.json", doc_key, published.gen));
                        if std::fs::rename(&published.meta_path, &failed).is_err() {
                            let _ = std::fs::remove_file(&published.meta_path);
                            // 删除/隔离均失败：meta 仍是 meta- 前缀（会被 Activity
                            // 与 JNI 的代次扫描命中）——打 revoked 标记排除之
                            // （codex R1 P2-8）。
                            let revoked = payload_dir
                                .join(format!("revoked-{}-{}.json", doc_key, published.gen));
                            let _ = std::fs::write(&revoked, b"");
                        }
                    }
                    if published.pointer_written {
                        match published.prev_pointer.clone() {
                            Some(prev) if !prev.trim().is_empty() => {
                                let restore_tmp =
                                    payload_dir.join(format!("latest-{doc_key}.restore.tmp"));
                                let restored = std::fs::write(&restore_tmp, prev).is_ok()
                                    && std::fs::rename(&restore_tmp, &published.pointer_path)
                                        .is_ok();
                                if !restored {
                                    let _ = std::fs::remove_file(&restore_tmp);
                                    let _ = std::fs::remove_file(&published.pointer_path);
                                }
                            }
                            _ => {
                                let _ = std::fs::remove_file(&published.pointer_path);
                            }
                        }
                    }
                    (true, format!("打开文档任务窗失败: {e}"))
                })?;
                // 载荷孤儿回收（单写者、锁内；无时限 GC，用户口径「由用户自己关闭」）：
                // 删除不被任何现存 meta 引用的 payload-*（覆盖崩溃残留、写 meta 失败
                // 的孤儿；仍被引用的——含旧代次 meta 指向的旧载荷——一律保留）。
                crate::commands::reclaim_doc_task_orphans(&home);
                Ok((verified, doc_key))
            },
        )
        .await;
        match outcome {
            Ok(Ok((verified, _doc_key))) => {
                // 查看记录不再在启动回执当下写入（codex R7 #46）：Activity 接受
                // 启动 ≠ 页面成功展示（页面可能拒收新代/加载失败），也不覆盖
                // 系统最近任务重激活。查看改由页面完成展示后的显式确认回报
                // （NativeBridge.reportDocTaskViewed，携带实际采用的代次），
                // 原生端按 meta 核对后才记。
                Ok(DocTaskOpenResult {
                    launched: true,
                    verified,
                    message: None,
                    fallback: false,
                    workspace: workspace_str,
                    resolved_path: Some(resolved_rel_result),
                })
            }
            Ok(Err((fallback, message))) => Ok(DocTaskOpenResult {
                launched: false,
                verified: false,
                message: Some(message),
                fallback,
                workspace: workspace_str,
                resolved_path: Some(resolved_rel_result),
            }),
            Err(join_err) => Ok(DocTaskOpenResult {
                launched: false,
                verified: false,
                message: Some(format!("打开文档任务失败: {join_err}")),
                fallback: true,
                workspace: workspace_str,
                resolved_path: Some(resolved_rel_result),
            }),
        }
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        let _ = (
            state,
            path,
            display,
            chat_id,
            blob,
            theme,
            storage_only,
            doc_id,
            msg_id,
        );
        Err("独立文档任务窗仅 Android 可用".into())
    }
}

// 仅在非安卓宿主构建里被技能审批/配置命令的兜底分支调用；安卓（apk-host）
// 构建里这些分支整体消失，helper 若不随 cfg 消失就是 dead_code。
#[cfg(not(all(target_os = "android", feature = "apk-host")))]
fn reject_non_android<T>() -> Result<T, String> {
    Err("技能审批/配置编辑仅安卓 APK 内可用".into())
}

/// 待审批脚本条目。
#[derive(Debug, Serialize)]
pub struct SkillApprovalDto {
    pub script: String,
    pub has_baseline: bool,
}

/// 列出未获批准（无基线且无用户批准，或内容已偏离）的技能脚本。
#[tauri::command]
pub async fn skill_approvals_pending() -> Result<Vec<SkillApprovalDto>, String> {
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        let gate = rclaw_android::approval_gate().ok_or("技能闸门尚未就绪")?;
        let pending = tauri::async_runtime::spawn_blocking(move || {
            gate.store.pending_approvals(&gate.skills_dir)
        })
        .await
        .map_err(|e| format!("审批查询任务失败: {e}"))?;
        Ok(pending
            .into_iter()
            .map(|p| SkillApprovalDto {
                script: p.script,
                has_baseline: p.has_baseline,
            })
            .collect())
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        reject_non_android()
    }
}

/// 校验前端传来的相对脚本路径（防越界）。
#[cfg(all(target_os = "android", feature = "apk-host"))]
fn validate_relative_script(script: &str) -> Result<(), String> {
    if script.contains("..") || script.contains('\\') || script.starts_with('/') {
        return Err("非法脚本路径".into());
    }
    Ok(())
}

/// 批准脚本当前内容（写入用户批准位；无基线的新脚本同样适用）。
#[tauri::command]
pub async fn skill_approvals_approve(script: String) -> Result<(), String> {
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        validate_relative_script(&script)?;
        let gate = rclaw_android::approval_gate().ok_or("技能闸门尚未就绪")?;
        let path = gate.skills_dir.join(&script);
        tauri::async_runtime::spawn_blocking(move || {
            gate.store.approve_user_version(&gate.skills_dir, &path)
        })
        .await
        .map_err(|e| format!("审批任务失败: {e}"))?
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        let _ = script;
        reject_non_android()
    }
}

/// 撤销用户批准（回退到 APK 内置基线判定）。
#[tauri::command]
pub async fn skill_approvals_revoke(script: String) -> Result<(), String> {
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        validate_relative_script(&script)?;
        let gate = rclaw_android::approval_gate().ok_or("技能闸门尚未就绪")?;
        let path = gate.skills_dir.join(&script);
        tauri::async_runtime::spawn_blocking(move || {
            gate.store.revoke_user_approval(&path);
        })
        .await
        .map_err(|e| format!("撤销任务失败: {e}"))?;
        Ok(())
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        let _ = script;
        reject_non_android()
    }
}

/// 技能配置文件条目（相对 `agent/skills/` 的路径 + 大小）。
#[derive(Debug, Serialize)]
pub struct SkillConfigEntry {
    pub path: String,
    pub size: u64,
}

/// 枚举技能配置（`skills/*/config.toml` 与 `skills/*.toml` 顶层共享配置）。
#[tauri::command]
pub async fn skill_config_list() -> Result<Vec<SkillConfigEntry>, String> {
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        let gate = rclaw_android::approval_gate().ok_or("技能闸门尚未就绪")?;
        let scan = tauri::async_runtime::spawn_blocking(
            move || -> std::io::Result<Vec<SkillConfigEntry>> {
                let mut entries: Vec<SkillConfigEntry> = Vec::new();
                for entry in std::fs::read_dir(&gate.skills_dir)? {
                    let entry = entry?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if entry.file_type()?.is_dir() {
                        for inner in std::fs::read_dir(entry.path())? {
                            let inner = inner?;
                            if inner.file_name().to_string_lossy().ends_with(".toml") {
                                entries.push(SkillConfigEntry {
                                    path: format!("{name}/{}", inner.file_name().to_string_lossy()),
                                    size: inner.metadata().map(|m| m.len()).unwrap_or(0),
                                });
                            }
                        }
                    } else if name.ends_with(".toml") {
                        entries.push(SkillConfigEntry {
                            path: name,
                            size: entry.metadata().map(|m| m.len()).unwrap_or(0),
                        });
                    }
                }
                entries.sort_by(|a, b| a.path.cmp(&b.path));
                Ok(entries)
            },
        )
        .await
        .map_err(|e| format!("配置扫描任务失败: {e}"))?;
        scan.map_err(|e| format!("扫描技能配置失败: {e}"))
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        reject_non_android()
    }
}

/// 读取技能配置内容。
#[tauri::command]
pub async fn skill_config_read(path: String) -> Result<String, String> {
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        if path.contains("..") || path.contains('\\') || path.starts_with('/') {
            return Err("非法配置路径".into());
        }
        let gate = rclaw_android::approval_gate().ok_or("技能闸门尚未就绪")?;
        let full = gate.skills_dir.join(&path);
        tauri::async_runtime::spawn_blocking(move || {
            std::fs::read_to_string(&full).map_err(|e| format!("读取配置失败: {e}"))
        })
        .await
        .map_err(|e| format!("配置读取任务失败: {e}"))?
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        let _ = path;
        reject_non_android()
    }
}

/// 保存技能配置内容（直写文件、不经过技能脚本变更钩子；改动脚本后的安全
/// 由执行闸门的脚本哈希比对兜底——哈希不符即要求重新批准）。
#[tauri::command]
pub async fn skill_config_write(path: String, content: String) -> Result<(), String> {
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        if path.contains("..") || path.contains('\\') || path.starts_with('/') {
            return Err("非法配置路径".into());
        }
        let gate = rclaw_android::approval_gate().ok_or("技能闸门尚未就绪")?;
        let full = gate.skills_dir.join(&path);
        tauri::async_runtime::spawn_blocking(move || {
            // 原子写：技能配置含 api_key，截断窗口内被杀会整份归零。
            rclaw_store::atomic_write(&full, content.as_bytes())
                .map_err(|e| format!("保存配置失败: {e}"))
        })
        .await
        .map_err(|e| format!("配置保存任务失败: {e}"))?
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    {
        let _ = (path, content);
        reject_non_android()
    }
}

/// 校验并解析工作区相对媒体路径 → 绝对路径（open/save/share 共用：拒穿越与
/// 反斜杠，canonicalize 后必须仍落在 agent/ 工作区内且文件存在）。
/// 双根版 [`resolve_media_file`]（v2.8.82 项目工作目录读侧对齐 + v2.8.83 技能
/// 包短路径兜底）：走共用 [`locate_in_roots`]——先按候选根序精确解析，全部缺失
/// 且 `allow_skill_fallback` 时才跨根找唯一的 `skills/<技能>/<rel>`。返回定位
/// 结果（根下标 / 完整相对路径 / canonical 绝对路径）；错误文案与升级前一致。
fn resolve_media_in_roots(
    roots: &[std::path::PathBuf],
    rel: &str,
    allow_skill_fallback: bool,
) -> Result<LocatedDoc, String> {
    locate_in_roots(roots, rel, allow_skill_fallback, &resolve_media_file)
        .map_err(|e| e.to_string())
}

/// 校验并解析工作区相对媒体路径 → 绝对路径。`base` 即工作区根本身（存储根或
/// 项目工作目录——双根解析由调用方按序尝试，见 [`doc_workspace_roots`]；存储
/// 沙箱副本入口传 `home/agent`，见 `commands/sync.rs`）。
/// 项目工作目录文件交给系统打开/转发前的**暂存副本**（v2.8.82）：FileProvider
/// 只声明了应用私有 files 目录（config_root "."），项目目录（在 files 之外）无法
/// 直接出 URI——把字节复制到 `files/.media_share/<rand>/<名>`，交给
/// openMediaUnderFiles / shareFileUnderFiles 打开/转发这份副本。返回 rel-under-files。
/// 顺带清理 24h 前的旧副本（外部应用通常当场读取；读不走的极长尾接受失效）。
/// 阻塞 I/O（调用方负责放入阻塞池）。文件不存在时返回 Err（消息透传）。
fn prune_media_share_dir(share_dir: &std::path::Path) {
    // 24h 前的旧副本清掉（按子目录 mtime；失败容忍——只是泄漏几个暂存文件）。
    if let Ok(entries) = std::fs::read_dir(share_dir) {
        let cutoff = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            .saturating_sub(24 * 3600);
        for entry in entries.flatten() {
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() < cutoff)
                .unwrap_or(false);
            if stale {
                if entry.path().is_dir() {
                    let _ = std::fs::remove_dir_all(entry.path());
                } else {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// 把一份**已打开且已核对**的句柄流式复制到 `.media_share/<rand>/<name>`（该
/// 句柄是唯一数据源，不再按路径二次打开；codex R10 #32）。
fn copy_open_handle_to_media_share(
    home: &std::path::Path,
    src: &mut std::fs::File,
    name: &str,
) -> Result<String, String> {
    let share_dir = home.join(".media_share");
    prune_media_share_dir(&share_dir);
    let rand = rclaw_sync::ids::random_hex::<6>();
    let dest_dir = share_dir.join(&rand);
    std::fs::create_dir_all(&dest_dir).map_err(|e| format!("创建暂存目录失败: {e}"))?;
    let dest = dest_dir.join(name);
    let copied = (|| -> Result<(), String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut dest_file = options
            .open(&dest)
            .map_err(|e| format!("暂存副本失败: {e}"))?;
        std::io::copy(src, &mut dest_file).map_err(|e| format!("暂存副本失败: {e}"))?;
        dest_file
            .sync_all()
            .map_err(|e| format!("暂存副本失败: {e}"))?;
        Ok(())
    })();
    if let Err(e) = copied {
        let _ = std::fs::remove_dir_all(&dest_dir);
        return Err(e);
    }
    Ok(format!(".media_share/{rand}/{name}"))
}

/// 项目工作目录/工作区文件交给系统打开/转发前的暂存副本：打开核对句柄真实
/// 落点仍是 `full` 后，用同一句柄复制（不按路径重开）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn stage_media_share_copy(
    home: &std::path::Path,
    full: &std::path::Path,
) -> Result<String, String> {
    // 从核对过的同一句柄流式复制（codex R1 P1-02）：解析与复制之间父目录可能
    // 被换成指向别处的链接——先核对打开句柄的真实落点仍是 `full`，再复制该句柄。
    // P2-02（codex R2）：用 open_regular_file（Unix O_NONBLOCK + 句柄普通文件核对）
    // 打开，防解析后原位换成 FIFO 在 open 处阻塞、句柄类型不符合也拦得住。
    let mut src =
        rclaw_tools::files::open_regular_file(full).map_err(|e| format!("暂存副本失败: {e}"))?;
    let real = handle_path(&src).ok_or_else(|| "无法核对源文件真实路径".to_string())?;
    if !same_path_key(&normalize_handle_path(real), full) {
        return Err("源文件在复制前发生变化，请重试".to_string());
    }
    let name = full
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "share.bin".into());
    copy_open_handle_to_media_share(home, &mut src, &name)
}

/// 聊天文档卡的系统打开快照（codex R10 #32）：在**同一个已验证句柄**上完成
/// 身份取值 → 文档代数/索引身份校验 → 复制快照；阻止「先验证 A、再按路径交给
/// 系统或重新打开」之间 A 被替换成 B 而以 A 之名打开 B。返回 `.media_share/...`
/// 相对路径（Android 交 open_media_under_files，桌面用其绝对路径）。
fn stage_chat_doc_snapshot_validated(
    home: &std::path::Path,
    full: &std::path::Path,
    session: &rclaw_store::SessionStore,
    root_key: &str,
    rel_path: &str,
    doc_id: Option<&str>,
    expected_identity: Option<&str>,
) -> Result<String, String> {
    let mut src =
        rclaw_tools::files::open_regular_file(full).map_err(|e| format!("打开文档失败: {e}"))?;
    let real = handle_path(&src).ok_or_else(|| "无法核对源文件真实路径".to_string())?;
    if !same_path_key(&normalize_handle_path(real), full) {
        return Err("源文件在打开前发生变化，请重试".to_string());
    }
    let meta = src.metadata().map_err(|e| format!("打开文档失败: {e}"))?;
    if !meta.is_file() {
        return Err("文档不是普通文件".to_string());
    }
    let identity = rclaw_store::document::file_object_identity_from_handle(&src);
    if identity.is_empty() {
        return Err("无法核对文档对象身份".to_string());
    }
    if let Some(expected) = expected_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if identity != expected {
            return Err("文档内容已在打开后发生变化，请重新打开文档后再试".to_string());
        }
    }
    check_chat_doc_link_generation(session, root_key, rel_path, doc_id, &identity)?;
    let name = full
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "share.bin".into());
    copy_open_handle_to_media_share(home, &mut src, &name)
}

/// `full`（canonical）落在存储工作区（`home/agent`）内时返回它相对 agent 根的
/// 无损相对路径（正斜杠）：Android 打开 / 转发分流用——存储根命中走
/// `openMedia(rel)` / `shareFile(rel)`（Java 按 filesDir/agent 相对路径解析），
/// 项目工作目录命中走暂存副本。v2.8.83：必须传**解析后的实际相对路径**——
/// 技能包短路径兜底命中后原始请求路径在 Java 侧不存在（codex 方案评审 §4）。
/// 非 UTF-8 名称 / 路径分量异常 / 存储根不可用一律报错（绝不 lossy 转换，也
/// 不把失败误判成项目命中走暂存）；不在存储根内 → `Ok(None)`。
#[cfg(target_os = "android")]
fn storage_agent_relative(
    home: &std::path::Path,
    full: &std::path::Path,
) -> Result<Option<String>, String> {
    let agent_canon = home
        .join("agent")
        .canonicalize()
        .map_err(|e| format!("工作区不可用: {e}"))?;
    let Ok(rel) = full.strip_prefix(&agent_canon) else {
        return Ok(None);
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(seg) => {
                let Some(seg) = seg.to_str() else {
                    return Err("路径含非 UTF-8 名称，无法交给系统打开".into());
                };
                parts.push(seg);
            }
            _ => return Err("路径形态异常，无法交给系统打开".into()),
        }
    }
    if parts.is_empty() {
        return Err("路径形态异常，无法交给系统打开".into());
    }
    Ok(Some(parts.join("/")))
}

fn resolve_media_file(
    base: &std::path::Path,
    rel: &str,
) -> Result<std::path::PathBuf, DocResolveError> {
    if has_parent_segment(rel) || rel.contains('\\') || rel.starts_with('/') {
        return Err(DocResolveError::Denied("非法媒体路径".into()));
    }
    // codex R10 #33：媒体路径同样过共享敏感策略（请求相对路径 + 下方 canonical 源）。
    ensure_doc_not_sensitive(rel).map_err(DocResolveError::Denied)?;
    let root = base;
    // P1-04（codex R3）：先复核根（同 resolve_workspace_doc_path）——根失效
    // 不是「该树没有此文件」，禁止跨树回退。
    verify_root_identity(root)?;
    // 技能包路径：规范化前先逐段核链接与类型（与 resolve_workspace_doc_path 同序，
    // codex R2 P1-04）。
    precheck_skill_pkg_components(root, rel)?;
    let full = root.join(rel);
    let full = canonicalize_classified(&full, "媒体文件不存在")?;
    if !full.starts_with(root) {
        return Err(DocResolveError::Denied("媒体路径越出工作区".into()));
    }
    // 技能包边界：系统打开 / 保存 / 转发也只认包内真实目标（与读侧同一把尺子）。
    check_skill_pkg_boundary(root, rel, &full)?;
    // codex R10 #33/#34：完整 canonical 源路径（含祖先目录）同样过敏感策略。
    ensure_doc_path_not_sensitive(&full).map_err(DocResolveError::Denied)?;
    Ok(full)
}

/// 扩展名 → 保存类型（photo/video/audio 进相册；其余按文档进下载目录）。
fn media_kind_of(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" => "photo",
        "mp4" | "webm" | "m4v" | "mov" | "3gp" => "video",
        "m4a" | "aac" | "wav" | "mp3" | "ogg" | "opus" | "flac" => "audio",
        _ => "file",
    }
}

// ---------------------------------------------------------------------------
// 浏览器快捷入口（桌面：无头 ↔ 可见窗口切换；安卓：展开应用内浏览器面板）
// ---------------------------------------------------------------------------

/// 桌面 transport 句柄（agent.rs 装配时登记；「打开浏览器」命令切换形态用）。
/// get_or_init 单源：装配重试（首次启动失败→修配置再来）时命令侧与工具注册
/// 拿到的是同一个实例，不会出现按钮改 A 实例、内核持有 B 实例的分叉。
static BROWSER_TRANSPORT: std::sync::OnceLock<
    std::sync::Arc<rclaw_tools::cdp_browser::HeadlessChromiumTransport>,
> = std::sync::OnceLock::new();

/// 取（或首次创建）桌面浏览器 transport——命令层与 agent 装配共用唯一实例。
#[cfg_attr(target_os = "android", allow(dead_code))]
pub fn browser_transport_or_init(
    screenshot_dir: impl Into<std::path::PathBuf>,
) -> std::sync::Arc<rclaw_tools::cdp_browser::HeadlessChromiumTransport> {
    BROWSER_TRANSPORT
        .get_or_init(|| {
            std::sync::Arc::new(rclaw_tools::cdp_browser::HeadlessChromiumTransport::new(
                screenshot_dir,
            ))
        })
        .clone()
}

/// 「打开浏览器」按钮（桌面）：切到可见模式并重建会话——拉起真实浏览器窗口，
/// 用户手动上网与 agent 驱动共用同一实例/profile（cookie 信誉延续）。再点一次
/// 切回无头（窗口关闭，agent 侧照常）。安卓上改走 browser_overlay_expand。
#[tauri::command]
pub async fn browser_toggle_visible() -> Result<bool, String> {
    #[cfg(target_os = "android")]
    {
        rclaw_android::browser_overlay_expand()
            .map(|_| true)
            .map_err(|e| format!("展开浏览器面板失败: {e}"))
    }
    #[cfg(not(target_os = "android"))]
    {
        use rclaw_tools::cdp_browser::DevtoolsTransport as _;
        let transport = BROWSER_TRANSPORT
            .get()
            .ok_or_else(|| "浏览器尚未装配（运行时未就绪）".to_string())?;
        let next = !transport.is_visible();
        transport.set_visible(next);
        // 切形态必须重建实例：直接关 transport（不经 CdpBrowser.close 的 op
        // 锁——agent 的 park 过码会占锁 180s，按钮不能陪等）。关停会让在途
        // CDP 会话断开：park 走取消臂、普通工具下次调用自动重连；profile
        // 目录保留，cookie 信誉不丢。
        transport
            .shutdown()
            .await
            .map_err(|e| format!("切换浏览器形态失败: {e}"))?;
        // 无条件作废缓存的 CDP 会话（manager 退出有延迟，tx 短暂仍 open——
        // 不作废的话切回无头后的第一次工具调用会复用死通道而失败）。
        let browser = rclaw_tools::cdp_browser::shared_browser()
            .ok_or_else(|| "浏览器尚未装配".to_string())?;
        browser.invalidate_session().await;
        if next {
            // 立即拉起可见窗口（不等 agent 的下一次工具调用）。
            browser.ensure_session().await?;
        }
        Ok(next)
    }
}

/// 会话内点开工作区媒体：安卓经 FileProvider 拉起系统播放器/查看器，
/// 桌面用系统默认程序打开（路径校验同 media_base64）。路径按文档卡候选根
/// （项目工作目录优先、存储根兜底）解析——项目会话的系统打开与阅读器同根
/// （v2.8.82）。v2.8.83：普通聊天文档的首次打开带技能包短路径兜底
/// （`reports/...` → `skills/<技能>/reports/...`）；阅读器绑定（workspace 回传
/// 已解析路径）、blob / 媒体回执来源与非文档媒体只做精确解析。
#[tauri::command]
pub async fn open_media(
    state: State<'_, AppState>,
    path: String,
    chat_id: Option<String>,
    storage_only: Option<bool>,
    workspace: Option<String>,
    doc_id: Option<String>,
    expected_identity: Option<String>,
) -> Result<(), String> {
    // codex R10 #33：请求路径先过共享敏感策略（canonical 源路径在解析后再核）。
    ensure_doc_not_sensitive(&path)?;
    ensure_doc_path_not_sensitive(std::path::Path::new(&path))?;
    let roots = if storage_only == Some(true) {
        vec![storage_workspace_root(&state.home)]
    } else {
        doc_workspace_roots(&state, chat_id.as_deref()).await?
    };
    // v2.8.83：技能包短路径兜底只对「聊天文档卡首次打开」启用——有阅读器绑定
    // （workspace 回传已解析路径）、媒体回执（storageOnly）、非聊天文档卡扩展名
    // （图片 / 视频 / 音频 / 未知类型）与无会话上下文 / 空白会话的调用（文件面板 /
    // 导出）一律只做精确解析（codex 方案评审 §5 + R1 P2-03）。
    let allow_skill_fallback =
        skill_fallback_source_allowed(chat_id.as_deref(), None, storage_only, workspace.as_deref())
            && is_chat_doc_card_ext(&path);
    // P2-06（codex R2）：阅读器系统打开回传读取时命中的根（workspace），按保存
    // 侧同规则绑定（字符串直比候选根集）——系统打开与阅读器当前内容同树；聊天
    // 卡首次打开无 workspace，仍按候选根顺序。解析在阻塞池（P2-04）。
    // v2.8.83：Android 打开要交解析后的实际相对路径（技能包短路径兜底命中后
    // 原始请求路径在 Java 侧不存在）——在阻塞池内由 full 对存储根反推。
    let home = state.home.clone();
    let (full, storage_rel, located_root, located_rel) = tauri::async_runtime::spawn_blocking({
        let roots = roots.clone();
        let path = path.clone();
        let workspace = workspace.clone();
        let home = home.clone();
        move || -> Result<(std::path::PathBuf, Option<String>, std::path::PathBuf, String), String> {
            let order: Vec<std::path::PathBuf> = match workspace.as_deref() {
                Some(w) if !w.is_empty() => {
                    let pos = roots
                        .iter()
                        .position(|c| c.to_string_lossy() == w)
                        .ok_or("文档所在工作区已变化，请重新打开文档后再打开")?;
                    vec![roots[pos].clone()]
                }
                _ => roots.clone(),
            };
            let located = resolve_media_in_roots(&order, &path, allow_skill_fallback)?;
            #[cfg(target_os = "android")]
            let storage_rel = storage_agent_relative(&home, &located.full)?;
            #[cfg(not(target_os = "android"))]
            let storage_rel: Option<String> = {
                let _ = &home;
                None
            };
            Ok((located.full, storage_rel, located.root, located.rel))
        }
    })
    .await
    .map_err(|e| format!("打开媒体任务失败: {e}"))??;
    // codex R10 #33/#34：实际解析后的完整相对路径与 canonical 源路径都过敏感策略
    //（resolve_media_file 已核 canonical 源；这里补技能包兜底展开后的 rel）。
    ensure_doc_not_sensitive(&located_rel)?;
    ensure_doc_path_not_sensitive(&full)?;
    // 聊天文档卡（pdf/docx/pptx 等走系统打开）同样遵守文档删除墓碑与代数核对，
    // 并从**同一已验证句柄**复制出快照再派发（codex R10 #32）——不再验证路径
    // 身份后把可变公共路径交给系统/或重新打开做 staging。
    let mut doc_snapshot_rel: Option<String> = None;
    if is_chat_doc_card_ext(&path) {
        let session = state.session().ok_or("agent 尚未启动，无法核对文档代数")?;
        let root_key = located_root.to_string_lossy().into_owned();
        let rel_for_check = located_rel.clone();
        let home_for_snapshot = state.home.clone();
        let full_for_snapshot = full.clone();
        let doc_id_owned = doc_id.clone();
        let expected_owned = expected_identity.clone();
        let snapshot_rel = run_blocking("准备文档快照", move || {
            stage_chat_doc_snapshot_validated(
                &home_for_snapshot,
                &full_for_snapshot,
                &session,
                &root_key,
                &rel_for_check,
                doc_id_owned.as_deref(),
                expected_owned.as_deref(),
            )
        })
        .await?;
        doc_snapshot_rel = Some(snapshot_rel);
    }
    #[cfg(not(target_os = "android"))]
    let _ = &storage_rel;

    #[cfg(target_os = "android")]
    {
        // FileProvider 的 URI 需要调用方包名上下文，转交 Java 侧执行。
        // 文档卡一律发派验证过的 .media_share 快照（项目根/存储根同路，杜绝把
        // 可变的存储路径交给 Java 再按路径重开）；普通媒体保持旧路由。
        if let Some(rel) = doc_snapshot_rel {
            if let Err(e) = rclaw_android::open_media_under_files(&rel) {
                let home = state.home.clone();
                let rel_cleanup = rel.clone();
                let _ = run_blocking("清理暂存", move || -> Result<(), String> {
                    let mut comps = std::path::Path::new(&rel_cleanup).components();
                    let _ = comps.next(); // .media_share
                    if let Some(rand) = comps.next() {
                        let _ = std::fs::remove_dir_all(home.join(".media_share").join(rand));
                    }
                    Ok(())
                })
                .await;
                return Err(format!("打开媒体失败: {e}"));
            }
            return Ok(());
        }
        if let Some(rel) = storage_rel {
            return rclaw_android::open_media(&rel).map_err(|e| format!("打开媒体失败: {e}"));
        }
        let rel = run_blocking("暂存副本", {
            let home = state.home.clone();
            let full = full.clone();
            move || stage_media_share_copy(&home, &full)
        })
        .await?;
        // Java 侧拒绝（无可用应用等）时清掉刚建的暂存副本（codex 方案评审：
        // 连续失败会残留成堆副本）。rel = .media_share/<rand>/<名>。
        if let Err(e) = rclaw_android::open_media_under_files(&rel) {
            let home = state.home.clone();
            let rel_cleanup = rel.clone();
            let _ = run_blocking("清理暂存", move || -> Result<(), String> {
                let mut comps = std::path::Path::new(&rel_cleanup).components();
                let _ = comps.next(); // .media_share
                if let Some(rand) = comps.next() {
                    let _ = std::fs::remove_dir_all(home.join(".media_share").join(rand));
                }
                Ok(())
            })
            .await;
            return Err(format!("打开媒体失败: {e}"));
        }
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        // 文档卡派发经核对句柄复制出的不可变快照；普通媒体沿用解析后的路径。
        let dispatch_path = match doc_snapshot_rel {
            Some(rel) => join_relative_components(&state.home, &rel)?,
            None => full,
        };
        // 同 open_url：文件名（来自模型/技能输出）可能含 & 等字符，不走 cmd。
        let shell_path = dispatch_path.to_string_lossy().to_string();
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", &shell_path])
            .spawn()
            .map_err(|e| format!("打开媒体失败: {e}"))?;
        Ok(())
    }
}

/// 同步附件点开的暂存副本打开（`commands/sync.rs` 专用）：副本恒在存储沙箱
/// （media/cache/…），按存储根解析后走系统打开——与卡片工作区文档的双根
/// 路径（[`open_media`]）无关。
pub(crate) fn open_media_path(home: &std::path::Path, path: &str) -> Result<(), String> {
    let full = resolve_media_file(home, path).map_err(|e| e.to_string())?;

    #[cfg(target_os = "android")]
    {
        let _ = &full;
        // FileProvider 的 URI 需要调用方包名上下文，转交 Java 侧执行。
        rclaw_android::open_media(path).map_err(|e| format!("打开媒体失败: {e}"))
    }
    #[cfg(not(target_os = "android"))]
    {
        // 同 open_url：文件名（来自模型/技能输出）可能含 & 等字符，不走 cmd。
        let shell_path = full.to_string_lossy().to_string();
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", &shell_path])
            .spawn()
            .map_err(|e| format!("打开媒体失败: {e}"))?;
        Ok(())
    }
}

/// 会话媒体保存到本地：图片/视频/音频走 save_to_gallery（安卓 MediaStore 相册 /
/// 桌面 Pictures/RClaw）；文档（pdf/md/xlsx…）安卓写入系统下载目录
/// （MediaStore.Downloads）、桌面拷贝到「下载/RClaw」。返回 "ok" / "permission_requested"。
#[tauri::command]
pub async fn save_media(
    state: State<'_, AppState>,
    path: String,
    chat_id: Option<String>,
    blob: Option<String>,
    storage_only: Option<bool>,
) -> Result<String, String> {
    // codex R10 #33：请求路径（含附件源路径）先过共享敏感策略。
    ensure_doc_not_sensitive(&path)?;
    ensure_doc_path_not_sensitive(std::path::Path::new(&path))?;
    let kind = media_kind_of(&path);
    // 同步附件：保存的必须是核对过的那份内容——先把它按对象核对并复制成暂存副本
    // （流式，大文件也行），再保存这份副本（不再「核对路径 → 再按路径复制」）。
    if let (Some(chat_id), Some(blob), Some(engine)) = (chat_id.clone(), blob.clone(), state.sync())
    {
        let dest_rel = format!(
            "media/cache/export/{}/{}",
            rclaw_sync::ids::random_hex::<6>(),
            path.rsplit('/').next().unwrap_or("export.bin")
        );
        let (source, target, blob_id, chat) = (
            path.clone(),
            dest_rel.clone(),
            blob.clone(),
            chat_id.clone(),
        );
        let staged = run_blocking("核对附件", move || {
            Ok(engine.stage_attachment_copy(
                CHANNEL_DESKTOP,
                &chat,
                &blob_id,
                &source,
                "media/cache/export",
                &target,
            ))
        })
        .await?;
        match staged {
            rclaw_sync::AttachmentStage::Staged(rel) => {
                let home = state.home.clone();
                let kind = kind.to_string();
                return run_blocking("保存到本地", move || {
                    // 从已核准的规范存储根按分量构建暂存路径（不保留 rel 里的 '/'，
                    // 避免 Windows 上混用分隔符把句柄真实路径比较误判，codex R2 P1-01）。
                    let root = storage_workspace_root(&home);
                    let abs = join_relative_components(&root, &rel)?;
                    let result = if kind != "file" {
                        save_to_gallery_abs(&home, &abs, &kind)
                    } else {
                        save_document(&home, &abs)
                    };
                    if let Some(parent) = abs.parent() {
                        let _ = std::fs::remove_dir_all(parent);
                    }
                    result
                })
                .await;
            }
            rclaw_sync::AttachmentStage::Rejected => {
                return Err("这份文件已经不是这条消息引用的那一份了（可能被就地改写过）".into())
            }
            rclaw_sync::AttachmentStage::Failed => {
                return Err("保存失败: 暂存位置不可用（权限、I/O 或目录含链接/特殊文件）".into())
            }
            rclaw_sync::AttachmentStage::Unverifiable => {}
        }
    }
    if kind != "file" {
        // 会话媒体（agent 生成的 media/out/…、文件面板里的图片/视频）不限于 uploads/，
        // 与 open/share 同一口径按候选根（项目工作目录优先、存储根兜底）解析后
        // 再进相册；uploads/ 限制只属于采集入口（`save_to_gallery` / `discard_capture`）。
        // P1-02（codex R1）+ P1-03（codex R3）：blob 卡与媒体回执卡
        // （storageOnly）恒锚存储根。
        let roots = if blob.is_some() || storage_only == Some(true) {
            vec![storage_workspace_root(&state.home)]
        } else {
            doc_workspace_roots(&state, chat_id.as_deref()).await?
        };
        let home = state.home.clone();
        let kind = kind.to_string();
        return run_blocking("保存到相册", move || {
            // v2.8.83：图片 / 视频 / 音频卡只走精确路径（媒体回执与短路径不承诺
            // 技能包兜底，codex 方案评审 §5/P2）。
            let abs = resolve_media_in_roots(&roots, &path, false)?.full;
            save_to_gallery_abs(&home, &abs, &kind)
        })
        .await;
    }
    // 主配置虚拟条目：导出 home 根的实体（配置备份到下载目录）。
    let roots = if blob.is_some() || storage_only == Some(true) {
        vec![storage_workspace_root(&state.home)]
    } else {
        doc_workspace_roots(&state, chat_id.as_deref()).await?
    };
    // v2.8.83：技能包短路径兜底只对聊天文档来源启用（blob 卡、媒体回执、无会话
    // 上下文 / 空白会话的文件面板与导出调用只做精确解析），且仅限聊天文档卡
    // 支持的扩展名（codex R1 P2-03）。
    let allow_skill_fallback =
        skill_fallback_source_allowed(chat_id.as_deref(), blob.as_deref(), storage_only, None)
            && is_chat_doc_card_ext(&path);
    // P2-04（codex R2）：路径解析与导出复制入阻塞池（项目目录可能是网络盘）。
    let home = state.home.clone();
    let is_virtual = is_config_virtual(&state.home.join("agent"), &path);
    return run_blocking("保存到本地", move || {
        let abs = if is_virtual {
            home.join(CONFIG_NAME)
        } else {
            resolve_media_in_roots(&roots, &path, allow_skill_fallback)?.full
        };
        save_document(&home, &abs)
    })
    .await;
}

/// 文档存到「下载/RClaw」（安卓走 MediaStore.Downloads）。
fn save_document(home: &std::path::Path, abs: &std::path::Path) -> Result<String, String> {
    #[cfg(target_os = "android")]
    {
        // P1-05（codex R2）：不再把工作区绝对路径交给 Kotlin 二次打开（isFile 与
        // inputStream / copyTo 之间有父目录重定向窗口）——先用经句柄核对的私有
        // 暂存副本（与 stage_media_share_copy 同源：open_regular_file 非阻塞打开 +
        // 句柄落点核对 + 同句柄流式复制），再交 saveToDownloads，完成后清理暂存。
        let staged_rel = stage_media_share_copy(home, abs)?;
        let staged_abs = home.join(&staged_rel);
        let outcome = rclaw_android::save_to_downloads(&staged_abs.to_string_lossy())
            .map_err(|e| format!("保存到下载目录失败: {e}"));
        if let Some(parent) = staged_abs.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
        let result = outcome?;
        if let Some(reason) = result.strip_prefix("error:") {
            return Err(reason.to_string());
        }
        Ok(result)
    }
    #[cfg(not(target_os = "android"))]
    {
        let base = downloads_dir(home);
        let dir = base.join("RClaw");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败: {e}"))?;
        let name = abs.file_name().ok_or("非法文件名")?;
        // 从核对过的同一句柄复制（codex R1 P1-02 / R2 P2-02）：open_regular_file
        // 非阻塞打开 + 句柄普通文件核对，再核句柄真实落点仍是 `abs`。
        let mut src =
            rclaw_tools::files::open_regular_file(abs).map_err(|e| format!("保存失败: {e}"))?;
        let real = handle_path(&src).ok_or_else(|| "无法核对源文件真实路径".to_string())?;
        if !same_path_key(&normalize_handle_path(real), abs) {
            return Err("源文件在复制前发生变化，请重试".to_string());
        }
        let dest = dir.join(name);
        // P0-01（codex R2）：目标已存在且就是源文件本身（项目根设为下载目录 RClaw /
        // 硬链接别名）时直接返回——绝不截断最终目标，否则会把源清成 0 字节后报成功。
        if dest.is_file()
            && dest
                .canonicalize()
                .ok()
                .is_some_and(|d| same_path_key(&d, abs))
        {
            return Ok("ok".into());
        }
        // 目标可能已有旧导出：在目标目录独占创建临时文件、从已核对的源句柄复制、
        // 成功后原子替换最终目标；失败仅清理本次创建的临时文件（不碰已有目标）。
        // P2-04（codex R3）：临时名只用固定短前缀 + 随机串 + `.tmp`，不拼原名
        // （长文件名在 NTFS 单名 255 字符上限下加后缀会超长）；最终 rename 仍用原名。
        let tmp_name = format!(".rclaw-save-{}.tmp", rclaw_sync::ids::random_hex::<6>());
        let tmp_path = dir.join(&tmp_name);
        // P2-03（codex R3）：独占创建单独处理——create_new 失败时文件不是本次创建的
        // （如 AlreadyExists），绝不能走复制失败分支把别人的文件删掉。
        let mut dest_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("保存失败: {e}"))?;
        if let Err(e) = std::io::copy(&mut src, &mut dest_file) {
            drop(dest_file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("保存失败: {e}"));
        }
        drop(dest_file);
        if let Err(e) = std::fs::rename(&tmp_path, &dest) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!("保存失败: {e}"));
        }
        Ok("ok".into())
    }
}

/// 把（核对过的）字节写进导出暂存目录的一个新子目录（文件名保持原样），返回绝对路径。
/// 返回（绝对路径，工作区相对路径）。
pub(crate) fn stage_bytes_for_export(
    home: &std::path::Path,
    original: &str,
    bytes: &[u8],
) -> Result<(std::path::PathBuf, String), String> {
    // 目录逐级建、每级都要求是普通目录（链接的祖先不写）；文件必须新建。
    let (dir, _) = ensure_workspace_dir(home, "media/cache/export")?;
    let dir = dir.join(rclaw_sync::ids::random_hex::<6>());
    std::fs::create_dir(&dir).map_err(|e| format!("创建目录失败: {e}"))?;
    let root = home
        .join("agent")
        .canonicalize()
        .map_err(|e| format!("工作区不可用: {e}"))?;
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("创建目录失败: {e}"))?;
    if !dir.starts_with(&root) {
        return Err("暂存目录越出工作区".into());
    }
    let name = original.rsplit('/').next().unwrap_or("export.bin");
    // 本机合法、但别的系统上拼不得的名字（`NUL.pdf` 之类）按可移植规则改写（保留
    // 扩展名），不拒绝已经核对过的文件；同时保证结果只是一个文件名段（没有盘符/分隔符/
    // 备用数据流）。
    let name = if name.is_empty() {
        "export.bin".to_string()
    } else if rclaw_store::is_portable_file_name(name) {
        name.to_string()
    } else {
        rclaw_store::portable_file_name(name)
    };
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains(':') {
        return Err("暂存文件名不合规，不能打开".into());
    }
    let staged = dir.join(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .map_err(|e| format!("写入暂存文件失败: {e}"))?;
    use std::io::Write as _;
    file.write_all(bytes)
        .map_err(|e| format!("写入暂存文件失败: {e}"))?;
    drop(file);
    let (cache_root, _) = ensure_workspace_dir(home, "media/cache/export")?;
    prune_cache_dir(&cache_root, 8);
    // 相对路径按 canonicalize 之后的根算（Windows 上 canonicalize 会带 `\\?\` 前缀，
    // 外面的 `strip_prefix` 比不过非 canonical 的 home/agent）。
    let rel = staged
        .strip_prefix(&root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .map_err(|_| "暂存路径异常".to_string())?;
    Ok((staged, rel))
}

/// 在工作区里逐级建目录（每级都必须是普通目录，不跟随链接），返回 `agent/<rel>`。
fn ensure_workspace_dir(
    home: &std::path::Path,
    rel: &str,
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    let root = home.join("agent");
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("工作区不可用: {e}"))?;
    let mut dir = root_canon.clone();
    for segment in rel.split('/') {
        dir.push(segment);
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("工作区里的 {rel} 不是普通目录")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&dir).map_err(|e| format!("创建目录失败: {e}"))?;
            }
            Err(e) => return Err(format!("创建目录失败: {e}")),
        }
    }
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("创建目录失败: {e}"))?;
    if !dir.starts_with(&root_canon) {
        return Err("暂存目录越出工作区".into());
    }
    Ok((dir, root_canon))
}

/// 清理缓存目录：删掉一小时前的，最多留 `keep` 个条目（新的在前）。
/// 暂存条目的最近活动时间：目录取「自己与直接子项的 mtime 最大值」——点播的流只刷新
/// 文件本身的 mtime，父目录的 mtime 不会跟着变。
fn cache_entry_activity(path: &std::path::Path, meta: &std::fs::Metadata) -> std::time::SystemTime {
    let mut newest = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
    if meta.is_dir() {
        if let Ok(children) = std::fs::read_dir(path) {
            for child in children.flatten() {
                if let Ok(child_meta) = child.metadata() {
                    if let Ok(modified) = child_meta.modified() {
                        newest = newest.max(modified);
                    }
                }
            }
        }
    }
    newest
}

/// 一条暂存条目现在是不是「最近还在用」（比扫描时刻新的也算）。
fn cache_entry_fresh(now: std::time::SystemTime, path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let activity = cache_entry_activity(path, &meta);
    activity >= now
        || now
            .duration_since(activity)
            .map(|age| age.as_secs() <= 300)
            .unwrap_or(false)
}

fn prune_cache_dir(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some((cache_entry_activity(&entry.path(), &meta), entry.path()))
        })
        .collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let now = std::time::SystemTime::now();
    for (index, (mtime, path)) in entries.into_iter().enumerate() {
        let age = now
            .duration_since(mtime)
            .map(|age| age.as_secs())
            .unwrap_or(0);
        // 刚写下 / 刚被读过的（播放中的流每读一段会刷新 mtime）不删：删掉正在播放、
        // 正在分享（chooser 还开着）的副本会让后续请求 404。
        if age <= 300 {
            continue;
        }
        let stale = age > 3600;
        if index >= keep || stale {
            // 扫描和删除之间可能刚有 Range 请求刷新过：删之前再核一次活跃时间
            // （目录也要核：点播的副本在随机子目录里，活跃的是它里面的文件）。
            if cache_entry_fresh(now, &path) {
                continue;
            }
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
}

#[cfg_attr(target_os = "android", allow(clippy::needless_return))]
/// 转发工作区媒体到其它应用（安卓系统分享面板：微信/QQ / 保存到文件等）。
#[tauri::command]
pub async fn share_media(
    state: State<'_, AppState>,
    path: String,
    chat_id: Option<String>,
    blob: Option<String>,
    storage_only: Option<bool>,
) -> Result<(), String> {
    // codex R10 #33：请求路径/附件源先过共享敏感策略（canonical 源解析后再核）。
    ensure_doc_not_sensitive(&path)?;
    ensure_doc_path_not_sensitive(std::path::Path::new(&path))?;
    #[cfg(target_os = "android")]
    {
        // 转发的 chooser 打开之后对方才来读文件：不能把可变的工作区路径交出去。
        // 先把核对过的那份内容复制到分享缓存（边复制边核对字节），转发的是这份副本。
        let mut share_path = path.clone();
        if let (Some(chat_id), Some(blob), Some(engine)) =
            (chat_id.clone(), blob.clone(), state.sync())
        {
            // 随机标识放在目录上，文件名保持原样（安卓 FileProvider 用它当展示名）。
            let name = path.rsplit('/').next().unwrap_or("share.bin");
            let dest = format!(
                "media/cache/share/{}/{}",
                &rclaw_sync::ids::random_hex::<6>(),
                name
            );
            let (source, target) = (path.clone(), dest.clone());
            let staged = run_blocking("准备转发", move || {
                Ok(engine.stage_attachment_copy(
                    CHANNEL_DESKTOP,
                    &chat_id,
                    &blob,
                    &source,
                    "media/cache/share",
                    &target,
                ))
            })
            .await?;
            match staged {
                // 复制出来的就是核对过的那一份：转发它。
                rclaw_sync::AttachmentStage::Staged(rel) => share_path = rel,
                // 对不上、或者暂存失败（磁盘满、路径不安全）：别转发——转发原路径可能
                // 是另一个版本。
                rclaw_sync::AttachmentStage::Rejected => {
                    return Err("这份文件已经不是这条消息引用的那一份了（可能被就地改写过）".into())
                }
                rclaw_sync::AttachmentStage::Failed => {
                    return Err(
                        "转发失败: 暂存位置不可用（权限、I/O 或目录含链接/特殊文件）".into(),
                    )
                }
                // 核不了（没有登记/读不出密钥）：按老行为转发原路径。
                rclaw_sync::AttachmentStage::Unverifiable => {}
            }
        }
        // P1-04（codex R1）：项目根命中时 Java 会按相对路径在应用私有 agent/ 下
        // 解析——静默转发存储树同名文件不可接受，明确拒绝（暂存副本后续再补）。
        // P2-02（codex R2）：blob 卡（含暂存副本与核对不了回退）恒锚存储根，项目
        // 目录失效不得挡住已核对成功的转发。解析+守卫一起入阻塞池
        // （P0-01 codex R3：roots 移入闭包后外借是 E0382 编译错）。
        let roots = if blob.is_some() || storage_only == Some(true) {
            vec![storage_workspace_root(&state.home)]
        } else {
            doc_workspace_roots(&state, chat_id.as_deref()).await?
        };
        // v2.8.83：技能包短路径兜底只对聊天文档来源启用（blob 卡含暂存副本、
        // 媒体回执、空白会话与非聊天文档卡扩展名只做精确解析；codex R1 P2-03）。
        let allow_skill_fallback =
            skill_fallback_source_allowed(chat_id.as_deref(), blob.as_deref(), storage_only, None)
                && is_chat_doc_card_ext(&path);
        let (share_full, storage_rel) = tauri::async_runtime::spawn_blocking({
            let roots = roots.clone();
            let share_for_check = share_path.clone();
            let home_for_check = state.home.clone();
            move || -> Result<(std::path::PathBuf, Option<String>), String> {
                let located =
                    resolve_media_in_roots(&roots, &share_for_check, allow_skill_fallback)?;
                #[cfg(target_os = "android")]
                let storage_rel = storage_agent_relative(&home_for_check, &located.full)?;
                #[cfg(not(target_os = "android"))]
                let storage_rel: Option<String> = {
                    let _ = &home_for_check;
                    None
                };
                Ok((located.full, storage_rel))
            }
        })
        .await
        .map_err(|e| format!("转发任务失败: {e}"))??;
        // P1-04（codex R1）→ R4 用户要求支持：存储命中走既有 share_file（v2.8.83
        // 传解析后的实际相对路径）；项目根命中复制暂存副本后转交
        // shareFileUnderFiles（防静默转发另一棵树的同名文件，同时让项目文件真正
        // 可转发）。
        if let Some(rel) = storage_rel {
            return rclaw_android::share_file(&rel).map_err(|e| format!("转发失败: {e}"));
        }
        let rel = run_blocking("暂存副本", {
            let home = state.home.clone();
            move || stage_media_share_copy(&home, &share_full)
        })
        .await?;
        // Java 侧拒绝时清掉刚建的暂存副本（同 open_media）。
        if let Err(e) = rclaw_android::share_file_under_files(&rel) {
            let home = state.home.clone();
            let rel_cleanup = rel.clone();
            let _ = run_blocking("清理暂存", move || -> Result<(), String> {
                let mut comps = std::path::Path::new(&rel_cleanup).components();
                let _ = comps.next(); // .media_share
                if let Some(rand) = comps.next() {
                    let _ = std::fs::remove_dir_all(home.join(".media_share").join(rand));
                }
                Ok(())
            })
            .await;
            return Err(format!("转发失败: {e}"));
        }
        return Ok(());
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (chat_id, blob, storage_only);
        verify_media_read(&state, None, None, &path, true).await?;
        Err("转发到其它应用仅安卓支持".into())
    }
}
/// 把纯文本分享到其它应用（安卓 ACTION_SEND text/plain：微信/QQ 收为聊天
/// 文字）。会话「选择导出到微信/QQ」的文本通道。
#[tauri::command]
pub async fn share_text(title: String, text: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        rclaw_android::share_text(&title, &text).map_err(|e| format!("分享失败: {e}"))
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (title, text);
        Err("分享文本仅安卓支持（桌面可导出为文档后手动发送）".into())
    }
}

// ---------------------------------------------------------------------------
// 消息选择导出：选中消息打包成 Markdown 文本（.md）或内嵌图片的 DOCX。
// 产物落 output/exports/，前端再经 save_media / share_media 决定去向。
// ---------------------------------------------------------------------------

/// 待导出消息（前端按会话时间顺序传入）。
#[derive(Debug, serde::Deserialize)]
pub struct ExportMessageDto {
    /// user | assistant | thinking | status。
    pub role: String,
    /// 消息原文（媒体路径引用保持原样，docx/html 据此内嵌图片）。
    pub content: String,
    /// 落库时间（unix 秒，0=未知）：HTML 导出按它算「已工作 X」段时长。
    /// 前端 Entry.ts 是毫秒，调用方需先除 1000。
    pub ts: i64,
    /// 该消息所在会话段是否整段被选（前端按段判定）：不完整段平铺渲染，
    /// 不显示「已工作 X」（选中子集的时间跨度会虚报，还可能误判最终回复）。
    /// 默认 false（fail-closed）：省略字段的旧调用方按不完整处理，绝不把
    /// 未知来源的选中子集当成完整段虚报工时。
    #[serde(default)]
    pub seg_complete: bool,
    /// state.sqlite 行 id（0=未落库/未知；前端 Entry.msgId，不是合成 Entry.id）：
    /// HTML 导出按它查工具全量详情。
    #[serde(default)]
    pub msg_id: i64,
}

/// 导出选中消息为文档。chat_id 用于 HTML 装载工具全量详情（required：详情
/// 查询按 (chat_id, msg_id) 定位）。fmt: "md" | "docx" | "html"。
/// 返回 output/exports/ 相对路径。
#[tauri::command]
pub async fn export_messages(
    state: State<'_, AppState>,
    chat_id: String,
    title: String,
    fmt: String,
    messages: Vec<ExportMessageDto>,
    expected_record_id: Option<i64>,
) -> Result<String, String> {
    if messages.is_empty() {
        return Err("未选择任何消息".into());
    }
    if !crate::export::is_supported_format(&fmt) {
        return Err(format!("不支持的导出格式: {fmt}"));
    }
    if !is_valid_chat_id(&chat_id) {
        return Err(format!("非法会话 id: {chat_id}"));
    }
    let home = state.home.clone();
    let session = state.session();
    // 多选导出属于会话归属导出：必须携带选择时捕获的 transcript 记录身份，禁止
    // 后端在缺失时改用当前数据库记录（会话删除重建后不能冒领归属）。
    let expected_record_id = expected_record_id
        .ok_or_else(|| "缺少会话记录身份，已选消息不再导出；请重新选择".to_string())?;
    let current_record_id = match session.as_ref() {
        Some(session) => session
            .session_row_id(CHANNEL_DESKTOP, &chat_id)
            .map_err(|e| format!("核对会话记录失败: {e}"))?,
        None => return Err("agent 尚未启动，无法核对会话记录".to_string()),
    };
    if current_record_id != Some(expected_record_id) {
        return Err("会话记录已变化，已选消息不再导出；请重新选择".to_string());
    }
    let export_record_id = Some(expected_record_id);
    let mut parsed: Vec<crate::export::ExportMessage> = messages
        .into_iter()
        .filter(|m| {
            matches!(
                m.role.as_str(),
                "user" | "assistant" | "thinking" | "status"
            )
        })
        .map(|m| crate::export::ExportMessage {
            role: m.role,
            content: m.content,
            ts: m.ts,
            seg_complete: m.seg_complete,
            msg_id: m.msg_id,
            tools: Vec::new(),
            tool_detail_error: None,
        })
        .collect();
    if parsed.is_empty() {
        return Err("未包含可导出的消息".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        // 落盘/登记前再次核对原始记录身份：导出期间会话被删除重建则取消（不把旧
        // 选择写进新记录，也不把新行当成旧选择的来源）。
        if let Some(session) = session.as_ref() {
            let now = session
                .session_row_id(CHANNEL_DESKTOP, &chat_id)
                .map_err(|e| format!("核对会话记录失败: {e}"))?;
            if now != Some(expected_record_id) {
                return Err("会话记录已变化，已选消息不再导出；请重新选择".to_string());
            }
        }
        // 工具全量详情仅 HTML 需要；session 不可用只降级说明，不整体失败。
        if fmt == "html" {
            match &session {
                Some(session) => {
                    let agent_root = home.join("agent");
                    attach_html_tool_details(
                        session,
                        &chat_id,
                        &agent_root,
                        &mut parsed,
                        crate::export::TOOL_TOTAL_MAX_BYTES,
                    );
                }
                None => {
                    for m in parsed.iter_mut() {
                        if m.role == "status" {
                            m.tool_detail_error = Some(if m.msg_id > 0 {
                                "agent 尚未启动，无法读取工具详情".into()
                            } else {
                                "该工具行尚未落库，无法读取完整详情".into()
                            });
                        }
                    }
                }
            }
        }
        let result = write_export_file(&home, &title, &fmt, parsed);
        // 导出落盘成功 → 登记进内置文档索引（docs/document-browser-design.md）。
        if let (Ok(rel), Some(session)) = (&result, &session) {
            register_export_document(&home, session, &chat_id, rel, "export", export_record_id);
        }
        result
    })
    .await
    .map_err(|e| format!("导出任务失败: {e}"))?
}

// ---------------------------------------------------------------------------
// 关于页版本信息：各模块版本在编译期捕获（子 crate 的 VERSION 常量与
// build.rs 注入的环境）。应用版本与 tauri.properties（安卓 versionName）
// 同一来源，改一处即可。
// ---------------------------------------------------------------------------

/// 关于页所需的模块版本。
#[derive(Debug, serde::Serialize)]
pub struct AppVersionsDto {
    /// 应用版本（与安卓 versionName 同源）。
    pub app: String,
    /// Agent 内核（turn 循环 / 工具批次 / 完成闸门）。
    pub agent_runtime: String,
    /// 核心类型（消息 / 会话 / 总线）。
    pub agent_core: String,
    /// LLM 接入（provider / 流式协议）。
    pub agent_llm: String,
    /// 工具集。
    pub agent_tools: String,
    /// 会话与记忆存储。
    pub agent_store: String,
    /// CLI 装配（config / bootstrap）。
    pub agent_cli: String,
    /// 通道接入（仅 APK 宿主链接）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_channels: Option<String>,
    /// Tauri 壳框架。
    pub tauri: String,
    /// rustc 编译器版本。
    pub rustc: String,
    /// 构建时的 git 短提交。
    pub git: String,
    /// 构建时间（UTC epoch 秒）。
    pub build_time: i64,
}

/// 返回关于页的模块版本信息（纯编译期常量，无 IO）。
#[tauri::command]
pub async fn app_versions() -> AppVersionsDto {
    AppVersionsDto {
        app: env!("RCLAW_APP_VERSION").to_string(),
        agent_runtime: rclaw_runtime::VERSION.to_string(),
        agent_core: rclaw_core::VERSION.to_string(),
        agent_llm: rclaw_llm::VERSION.to_string(),
        agent_tools: rclaw_tools::VERSION.to_string(),
        agent_store: rclaw_store::VERSION.to_string(),
        agent_cli: rclaw_cli::VERSION.to_string(),
        agent_channels: {
            // rclaw-channels 已无条件依赖（wxbot 联系人查询命令需要，rclaw-cli 本就
            // 传递依赖同一 crate），版本行恒有值。
            Some(rclaw_channels::VERSION.to_string())
        },
        tauri: tauri::VERSION.to_string(),
        rustc: env!("RCLAW_RUSTC").to_string(),
        git: env!("RCLAW_GIT").to_string(),
        build_time: env!("RCLAW_BUILD_TIME").parse::<i64>().unwrap_or(0),
    }
}

/// 流式地址：`verified` 表示这个地址上的字节来自「这一次按对象核对过」的副本
/// （点播的暂存副本）。海报的钉版本地址、以及核不了时退回的原路径都不是——界面
/// 不能把「拿到地址」当成「核对通过」。
#[derive(Serialize)]
pub struct MediaStream {
    pub url: String,
    pub verified: bool,
}

/// 视频/音频的本地流式 URL：仅回环地址 + 随机 token 的 HTTP 服务（支持
/// Range/206 分段），WebView `<video>` 据此边下边播并显示首帧——data URL
/// 整包注入对视频不可行。路径守卫与 media_base64 相同。
#[tauri::command]
pub async fn media_stream_url(
    state: State<'_, AppState>,
    path: String,
    chat_id: Option<String>,
    blob: Option<String>,
    fresh: Option<bool>,
) -> Result<MediaStream, String> {
    let playback = fresh.unwrap_or(true);
    // 引擎句柄只取一次（两处判断之间引擎启停会让结论不一致）。
    let engine = state.sync();
    // 点播时「核不了」（没有登记/密钥、登记在别的设备上）：按老行为不钉版本放行，
    // 与其他读取入口的「核不了按老行为」一致；画廊里不会因此永远放不出来。
    let mut playback_unverifiable = false;
    // 清单给了对象名、却没有能核对的环境（没有同步引擎/会话上下文）：同样按老行为
    // 放行（海报仍然拒绝未核对的帧）。
    if playback && blob.is_some() && (chat_id.is_none() || engine.is_none()) {
        playback_unverifiable = true;
    }
    // 点播：把核对过的内容复制成暂存副本，流从这份副本出——播放期间原路径被改写也
    // 影响不到已经在播的这一份（副本就是边复制边核对过的字节）。
    if playback {
        if let (Some(chat_id), Some(blob), Some(engine)) =
            (chat_id.clone(), blob.clone(), engine.clone())
        {
            let name = path.rsplit('/').next().unwrap_or("stream.bin");
            let dest = format!(
                "media/cache/stream/{}/{}",
                rclaw_sync::ids::random_hex::<6>(),
                name
            );
            let (source, target) = (path.clone(), dest.clone());
            let staged = run_blocking("准备播放", move || {
                Ok(engine.stage_attachment_copy(
                    CHANNEL_DESKTOP,
                    &chat_id,
                    &blob,
                    &source,
                    "media/cache/stream",
                    &target,
                ))
            })
            .await?;
            match staged {
                rclaw_sync::AttachmentStage::Staged(rel) => {
                    let agent_root = state.home.join("agent");
                    let url = crate::media_stream::stream_url_with_root(agent_root, &rel, None)
                        .ok_or_else(|| "这个文件不能应用内播放".to_string())?;
                    return Ok(MediaStream {
                        url,
                        verified: true,
                    });
                }
                rclaw_sync::AttachmentStage::Rejected => {
                    return Err("这份文件已经不是这条消息引用的那一份了（可能被就地改写过）".into())
                }
                rclaw_sync::AttachmentStage::Failed => {
                    return Err(
                        "应用内播放失败: 暂存位置不可用（权限、I/O 或目录含链接/特殊文件）".into(),
                    )
                }
                rclaw_sync::AttachmentStage::Unverifiable => playback_unverifiable = true,
            }
        }
    }
    // 海报帧（或核不了的）：按路径 + 版本针。海报**只查摘要缓存**（缓存里没有就
    // 不核、也不整读大视频）。
    let named = blob.is_some();
    let pin = check_media_read_cached(&state, chat_id, blob, &path).await?;
    if named && pin.is_none() && !playback_unverifiable {
        // 这条消息登记的附件还没核对完（缓存里没有结论）：先不出帧，界面保持通用的
        // 视频卡（点开时走核对过的暂存副本）。否则同长度替换的新版本会在这里露脸。
        return Err("这个视频还没有核对完，暂时不能应用内播放".into());
    }
    let agent_root = state.home.join("agent");
    match crate::media_stream::stream_url_with_root(agent_root, &path, pin.as_deref()) {
        // 海报/核不了的原路径：地址能用，但不是「这一次核对过的字节」。
        Some(url) => Ok(MediaStream {
            url,
            verified: false,
        }),
        None => Err("媒体文件不存在或路径越出工作区".into()),
    }
}

// ---------------------------------------------------------------------------
// 工作区文件面板：安卓上 agent 目录（应用私有存储）文件管理器无法访问，
// 侧栏「文件」栏目经这三条命令浏览 / 查看 / 编辑工作区内的文本文件。
// ---------------------------------------------------------------------------

/// 工作区目录条目。
#[derive(Debug, Serialize)]
pub struct WorkspaceEntryDto {
    pub name: String,
    pub is_dir: bool,
    /// 字节数；读不到元数据时为 `None`（不能拿 0 冒充「未知」，附件另存探活要靠
    /// 真实长度判断落点有没有被换掉）。
    pub size: Option<u64>,
    /// 最后修改（unix 毫秒）。
    pub modified_ms: u64,
    /// 主配置虚拟条目（rclaw.toml，实体在 home 根）：前端用于图标/操作门控。
    #[serde(default)]
    pub is_config: bool,
}

// ---------------------------------------------------------------------------
// 主配置虚拟条目：rclaw.toml 实体在工作区根（home/agent）的上一级，文件面板
// 看不到；这里以虚拟条目形式暴露在工作区列表顶部，read/write/copy 路由到
// home/rclaw.toml。agent 根存在同名真实文件时不启用（真实文件优先，避免歧义）。
// ---------------------------------------------------------------------------

const CONFIG_NAME: &str = "rclaw.toml";

/// 虚拟条目是否生效（agent 根无同名真实文件）。
fn config_virtual_active(agent_root: &std::path::Path) -> bool {
    !agent_root.join(CONFIG_NAME).exists()
}

/// 工作区相对路径是否指向主配置虚拟条目（仅根级精确名）。
fn is_config_virtual(agent_root: &std::path::Path, path: &str) -> bool {
    path == CONFIG_NAME && config_virtual_active(agent_root)
}

/// 虚拟条目 DTO（size/mtime 取自 home/rclaw.toml）。
fn config_entry_dto(home: &std::path::Path) -> WorkspaceEntryDto {
    let meta = std::fs::metadata(home.join(CONFIG_NAME)).ok();
    let (size, modified_ms) = meta
        .map(|m| {
            let modified = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            (Some(m.len()), modified)
        })
        .unwrap_or((None, 0));
    WorkspaceEntryDto {
        name: CONFIG_NAME.to_string(),
        is_dir: false,
        size,
        modified_ms,
        is_config: true,
    }
}

/// 运行时数据库文件名（`agent/state.sqlite` 及 SQLite 的 WAL / SHM / 回滚日志伴生文件）。
/// 进程持有打开的连接：文件面板删除 / 重命名 / 以此为名新建都会撕裂正在写入的库，
/// 一律拒绝。读写本来就被文本扩展名白名单挡住，这里补齐剩余入口。
const STATE_DB_NAMES: &[&str] = &[
    "state.sqlite",
    "state.sqlite-wal",
    "state.sqlite-shm",
    "state.sqlite-journal",
    // C2 清扫锁与迁移结果（§8.15，R16 P1-08）：与数据库同等保护。
    "state.sqlite.lock",
    "state.migration.json",
    // APK 首迁见证（R17 P1-09）：与库同等保护，面板/文件工具不得覆盖伪造。
    "state.apk_install.json",
    // 升级交接（R21 P0-01）：与迁移结果同等保护。
    "state.migration.handoff.json",
];

/// 条目名是否是运行时数据库保留名。Windows 另剥掉 Win32 会静默丢弃的尾随点/空格
/// （`state.sqlite-journal.` 落盘后就是 `state.sqlite-journal`，一个假 hot journal 足以
/// 让下次打开时读坏库）。除 ASCII 大小写外还按 Unicode 大小写折叠比一次：NTFS / APFS
/// 这类大小写不敏感文件系统把 `ſtate.sqlite`（长 s）这类折叠后同形的名字当同一条目。
fn is_state_db_name(name: &str) -> bool {
    #[cfg(windows)]
    let name = name.trim_end_matches(['.', ' ']);
    STATE_DB_NAMES.iter().any(|db| {
        name.eq_ignore_ascii_case(db)
            || name.to_lowercase() == *db
            || name.to_uppercase() == db.to_uppercase()
    })
}

/// 已解析（canonical）的工作区条目是否就是根下的运行时数据库文件。
/// 按真实路径判断而不是入参字面——`./state.sqlite`、尾随点等拼写差异不影响结论。
/// 叶子未 canonicalize 的调用方（删除 / 重命名）要用 [`is_state_db_target`]。
fn is_state_db_entry(base: &std::path::Path, canonical: &std::path::Path) -> bool {
    // 房间目录与祖先先判：`<base>/bots` 的父级就是 base，若先走根级保留名分支
    // 会提前返回 false（R19 P1-06）。
    if is_room_state_target(base, canonical) {
        return true;
    }
    canonical
        .parent()
        .is_some_and(|parent| same_path_key(parent, base))
        && canonical
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_state_db_name)
}

/// 运行时真实数据根（GroupStore / 运行时库 / 迁移结果所在）：已装配布局时取
/// `layout.base`（APK 可以为 filesDir/agent 的自定义子根），否则退回默认
/// `home/agent`（R20 P1-06）。面板根管**访问范围**，这个根管**保留对象**。
fn runtime_base(state: &AppState) -> std::path::PathBuf {
    let base = state
        .layout()
        .map(|layout| layout.base)
        // GUI 尚未采用共享 runtime 时，用装配期登记的进程级真实根（R21 P1-06）。
        .or_else(rclaw_cli::bootstrap::runtime_base_hint)
        .unwrap_or_else(|| state.home.join("agent"));
    std::fs::canonicalize(&base).unwrap_or(base)
}

/// 与 [`runtime_base`] 同口径的默认值（测试 / 无布局路径）。
#[cfg(test)]
fn default_runtime_base(home: &std::path::Path) -> std::path::PathBuf {
    let base = home.join("agent");
    std::fs::canonicalize(&base).unwrap_or(base)
}

/// 群房间状态（`<base>/bots/groups/<id>.json`）及其祖先目录/别名落点。
/// 受 GroupStore 的版本/实例 CAS 保护：删除/改名祖先会递归移除房间，
/// 改写 JSON 会绕过共享临界区（R19 P1-06）。
fn is_room_state_target(base: &std::path::Path, entry: &std::path::Path) -> bool {
    let rooms = base.join("bots").join("groups");
    let matches = |path: &std::path::Path| {
        // 路径组件按平台口径可比（Windows 大小写折叠 + verbatim 归一，R20 P1-06）：
        // 真实房间目录保留其它大小写拼写时不能与硬编码小写目录错配。
        // 房间目录本身、其整个子树（与文件工具一致），以及作为祖先的路径。
        path_key_starts_with(path, &rooms)
            || (!same_path_key(path, base) && path_key_starts_with(&rooms, path))
    };
    matches(entry) || entry.canonicalize().is_ok_and(|real| matches(&real))
}

/// 叶子【未跟随】解析出的条目是否落在运行时数据库文件上：先按条目自己的名字判，再按
/// `canonicalize` 后的真实落点判。后者挡住两类别名：Windows 8.3 短名——`STATE~1.SQL` 是
/// `state.sqlite` 的另一个合法拼写，`symlink_metadata` 能探到、字面却不是保留名；以及指向
/// 库文件的符号链接（删 / 改名链接本身无害，但与 rclaw-tools 同口径一律拒绝，省得为一个
/// 没人需要的操作留判断分支）。真实目录不可能是库文件，由调用方按 `symlink_metadata`
/// 先行放行。
fn is_state_db_target(base: &std::path::Path, entry: &std::path::Path) -> bool {
    is_state_db_entry(base, entry)
        || entry
            .canonicalize()
            .is_ok_and(|real| is_state_db_entry(base, &real))
}

/// 以「不跟随叶子链接」的方式打开待写入的文件（`create_new` = 必须新建，否则覆盖或新建）。
///
/// 先 `symlink_metadata` 再写仍留下检查与打开之间的窗口：一条此刻被摆进来的悬空链接
/// `x -> /别处/新文件` 会让 `fs::write` / Windows 的 `CREATE_NEW` 顺着链接把内容写到工作区外
/// （Windows 的 CreateFile 先穿越 reparse point 再应用 CREATE_NEW；POSIX 的 `O_EXCL` 不跟随，
/// 但覆盖写用的 `O_CREAT` 跟随——它会先把链接目标【创建】出来）。所以打开本身就不跟随，
/// 再用句柄核对，核对通过前不截断、不写：
/// - Windows：`FILE_FLAG_OPEN_REPARSE_POINT` 让 CreateFile 停在 reparse point 本身，`CREATE_NEW`
///   撞上已有链接报 AlreadyExists；覆盖写时看句柄的 `is_symlink()`。不是链接 / junction 的
///   reparse point（OneDrive 云占位、WOF 压缩、去重文件）也拒绝：绕过其过滤驱动裸写会损坏它，
///   而正常打开又会丢掉不跟随链接的保证。
/// - Unix：`O_NOFOLLOW` 让 open 在链接处直接失败（ELOOP），不会创建链接目标；`O_NONBLOCK`
///   让换成 FIFO 的路径不把阻塞线程挂死。再比较 `lstat(path)` 与 `fstat(fd)` 的 (dev, ino)
///   兜底：路径此刻已被换成别的文件时二者不一致。
fn open_for_write_nofollow(
    path: &std::path::Path,
    create_new: bool,
) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let handle_meta = file.metadata()?;
    let not_plain_file = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "目标是符号链接或非普通文件，不跟随链接写入",
        )
    };
    if handle_meta.file_type().is_symlink() || !handle_meta.is_file() {
        return Err(not_plain_file());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if handle_meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "目标是云占位 / 压缩等特殊文件（reparse point），文件面板不直接写入；请先在资源管理器里\
                 将其设为「始终保留在此设备上」或取消压缩",
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let path_meta = std::fs::symlink_metadata(path)?;
        if path_meta.file_type().is_symlink()
            || (path_meta.dev(), path_meta.ino()) != (handle_meta.dev(), handle_meta.ino())
        {
            return Err(not_plain_file());
        }
    }
    Ok(file)
}

const STATE_DB_PROTECTED: &str =
    "state.sqlite 是 RClaw 运行时数据库（会话 / 回滚点 / journal），不能在文件面板里删除、重命名、复制或覆盖；要导出会话请在聊天里用 /export";

/// 校验前端传来的工作区相对路径（`a/b/c.md`；空串是否代表根由各命令自行决定）。
///
/// 只过滤 `..` / `\` / 前导 `/` 不够：Windows 上 `base.join("C:evil")` 会整个替换成盘符
/// 相对路径，`name:stream` 打开的是备用数据流。逐段要求是普通分量（非空、非 `.` / `..`、
/// 无控制字符），Windows 再加 `:<>"|?*` 与尾随点 / 空格；最后用 `components()` 兜底，
/// 任何 Prefix / RootDir / ParentDir 都拒绝。面板列出的现有条目名来自 `read_dir`，
/// 类 Unix 允许 `:` 等字符出现在文件名里，所以那组字符只在 Windows 上拦。
fn validate_workspace_rel_path(path: &str) -> Result<(), String> {
    if path.contains('\\') || path.starts_with('/') {
        return Err("非法路径".into());
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("非法路径".into());
        }
        if segment.chars().any(char::is_control) {
            return Err("路径不能包含控制字符".into());
        }
        #[cfg(windows)]
        if segment
            .chars()
            .any(|c| matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*'))
            || segment.ends_with('.')
            || segment.ends_with(' ')
        {
            return Err("路径不能包含 : < > \" | ? * 或以点 / 空格结尾".into());
        }
        if is_dos_device_name(segment) {
            return Err("路径分量不能是 Windows 设备名（CON / NUL / COM1 / LPT1 …）".into());
        }
    }
    if !std::path::Path::new(path)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err("非法路径".into());
    }
    Ok(())
}

/// 校验「新建 / 重命名」给出的条目名：必须是单个普通路径分量。
///
/// 只过滤 `/`、`\`、`..` 不够：Windows 上 `parent.join("C:evil")` 会整个替换成盘符相对路径
/// `C:evil`（落到 C: 当前目录），`name:stream` 打开的是备用数据流。统一在所有平台拒绝
/// `:<>"|?*` 与控制字符、尾随点 / 空格（Win32 会静默剥掉，落盘名与显示名不一致），并要求
/// `Path::new(name)` 恰好解析为一个 `Normal` 分量且原样等于 name（挡住 `.`、`..`、
/// 盘符、根、`\\?\` 前缀等一切非普通分量）。
fn validate_entry_name(name: &str) -> Result<(), String> {
    // 按字符数限长（len() 是字节数，中文名会被压到 40 字）。
    if name.is_empty() || name.chars().count() > 120 {
        return Err("名称不能为空且不超过 120 字符".into());
    }
    // `..` 本身由下面的「恰好一个 Normal 分量」检查拒绝；`a..b.md` 这种含连续点的普通名
    // 与工作区路径校验口径一致地放行（否则面板能打开却不能新建 / 改成这个名字）。
    if name.contains('/') || name.contains('\\') {
        return Err("名称不能包含路径分隔符".into());
    }
    if name
        .chars()
        .any(|c| matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*') || c.is_control())
    {
        return Err("名称不能包含 : < > \" | ? * 或控制字符".into());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("名称不能以点或空格结尾".into());
    }
    if is_dos_device_name(name) {
        return Err("名称不能是 Windows 设备名（CON / NUL / COM1 / LPT1 …）".into());
    }
    let mut components = std::path::Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(only)), None) if only == name => Ok(()),
        _ => Err("名称必须是单个文件名，不能是路径".into()),
    }
}

/// 解析工作区相对目录（空 = agent 根）：拒绝越区，必须真实存在且是目录。
fn resolve_workspace_dir(root: &std::path::Path, rel: &str) -> Result<std::path::PathBuf, String> {
    if !rel.is_empty() {
        validate_workspace_rel_path(rel).map_err(|_| "非法目录路径".to_string())?;
    }
    let base = root
        .canonicalize()
        .map_err(|e| format!("工作区不可用: {e}"))?;
    let target = if rel.is_empty() {
        base.clone()
    } else {
        base.join(rel)
    };
    let canonical = target.canonicalize().map_err(|e| match e.kind() {
        // 只有「确实不存在」才说目录没了：权限/IO 错误照实说访问不了，调用方
        // （附件另存落点的探活）据此决定是删记录还是先留着。
        std::io::ErrorKind::NotFound => format!("目录不存在: {e}"),
        std::io::ErrorKind::NotADirectory => format!("不是目录: {e}"),
        _ => format!("目录无法访问: {e}"),
    })?;
    if !canonical.starts_with(&base) {
        return Err("目录越出工作区".into());
    }
    if !canonical.is_dir() {
        return Err("不是目录".into());
    }
    Ok(canonical)
}

/// 列出工作区目录（目录在前、按名排序；空 path = agent 根）。
#[tauri::command]
pub async fn workspace_list(
    state: State<'_, AppState>,
    path: String,
) -> Result<Vec<WorkspaceEntryDto>, String> {
    let home = state.home.clone();
    let runtime_base = runtime_base(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let dir = resolve_workspace_dir(&home.join("agent"), &path)?;
        // 房间目录内部不在面板里浏览（房间 JSON 只能经 GroupStore 访问，
        // R21 P1-06）。
        let rooms = runtime_base.join("bots").join("groups");
        if path_key_starts_with(&dir, &rooms) {
            return Err("群聊房间数据目录不能在文件面板里浏览".into());
        }
        // 根目录的运行时保留对象（库/锁/迁移结果/APK 见证）不出现在面板里：
        // 面板不展示也就无从打开、编辑或保存它们（R17 P1-08）。
        let root = home
            .join("agent")
            .canonicalize()
            .unwrap_or_else(|_| home.join("agent"));
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&dir).map_err(|e| format!("读取目录失败: {e}"))? {
            let entry = entry.map_err(|e| format!("读取目录项失败: {e}"))?;
            let name = entry.file_name().to_string_lossy().to_string();
            // 面板根与运行时根下的保留对象都不展示（R20 P1-06：APK 自定义子根）。
            if (dir == root || same_path_key(&dir, &runtime_base)) && is_state_db_name(&name) {
                continue;
            }
            let meta = entry.metadata().ok();
            let modified_ms = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            out.push(WorkspaceEntryDto {
                name,
                is_dir: entry.file_type().map(|t| t.is_dir()).unwrap_or(false),
                size: meta.as_ref().map(|m| m.len()),
                modified_ms,
                is_config: false,
            });
        }
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        // 根目录置顶注入主配置虚拟条目（实体在 home 根且已存在——wizard
        // 完成前没有 rclaw.toml，不注入空壳；空 path = agent 根）。
        if path.is_empty() && config_virtual_active(&dir) && home.join(CONFIG_NAME).is_file() {
            out.insert(0, config_entry_dto(&home));
        }
        Ok(out)
    })
    .await
    .map_err(|e| format!("列目录任务失败: {e}"))?
}

/// 文本编辑上限：1MB（大日志 / 导出文件只读浏览，编辑走外部导出）。
const WORKSPACE_TEXT_MAX_BYTES: u64 = 1024 * 1024;

/// 可编辑文本的扩展名白名单（无扩展名文件经 NUL 探测放行，如 LICENSE）。
fn is_workspace_editable_text(name: &str) -> bool {
    const TEXT_EXTS: &[&str] = &[
        "md",
        "txt",
        "json",
        "jsonl",
        "toml",
        "yaml",
        "yml",
        "py",
        "rs",
        "ts",
        "tsx",
        "js",
        "jsx",
        "css",
        "html",
        "xml",
        "csv",
        "log",
        "sh",
        "bat",
        "ps1",
        "ini",
        "cfg",
        "conf",
        "env",
        "gitignore",
        "prompt",
        "skill",
        "lock",
    ];
    let lower = name.to_lowercase();
    match lower.rsplit_once('.') {
        Some((_, ext)) => TEXT_EXTS.contains(&ext),
        None => true,
    }
}

/// 读取工作区文本文件（仅白名单扩展名且 ≤1MB；返回原文）。
#[tauri::command]
pub async fn workspace_read(state: State<'_, AppState>, path: String) -> Result<String, String> {
    let home = state.home.clone();
    let runtime_base = runtime_base(&state);
    tauri::async_runtime::spawn_blocking(move || {
        validate_workspace_rel_path(&path).map_err(|_| "非法文件路径".to_string())?;
        let root = home.join("agent");
        // 主配置虚拟条目：读 home 根的实体。
        if is_config_virtual(&root, &path) {
            let target = home.join(CONFIG_NAME);
            let bytes = std::fs::read(&target).map_err(|e| format!("读取主配置失败: {e}"))?;
            return String::from_utf8(bytes).map_err(|_| "主配置不是 UTF-8 文本".into());
        }
        let base = root
            .canonicalize()
            .map_err(|e| format!("工作区不可用: {e}"))?;
        let canonical = base
            .join(&path)
            .canonicalize()
            .map_err(|e| format!("文件不存在: {e}"))?;
        if !canonical.starts_with(&base) {
            return Err("文件越出工作区".into());
        }
        // 运行时保留对象（库/锁/迁移结果/APK 见证）禁止经面板读取：句柄级内容
        // 读取同样要过这条判断（R17 P1-08）。
        if is_state_db_target(&runtime_base, &canonical) {
            return Err("运行时状态文件不能通过文件面板读取".into());
        }
        if is_room_state_target(&runtime_base, &canonical) {
            return Err("群聊房间数据不能通过文件面板读取".into());
        }
        let name = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !is_workspace_editable_text(name) {
            return Err("仅支持编辑文本类文件（媒体/压缩包请在会话里打开或导出）".into());
        }
        let meta = canonical
            .metadata()
            .map_err(|e| format!("读取文件信息失败: {e}"))?;
        if !meta.is_file() {
            return Err("不是文件".into());
        }
        if meta.len() > WORKSPACE_TEXT_MAX_BYTES {
            return Err("文件超过 1MB，超出应用内编辑上限".into());
        }
        let bytes = std::fs::read(&canonical).map_err(|e| format!("读取文件失败: {e}"))?;
        // 无扩展名文件可能仍是二进制：前 8KB 含 NUL 视为二进制拒绝。
        if !name.contains('.') && bytes.iter().take(8192).any(|b| *b == 0) {
            return Err("二进制文件，不支持应用内编辑".into());
        }
        String::from_utf8(bytes).map_err(|_| "文件不是 UTF-8 文本".into())
    })
    .await
    .map_err(|e| format!("读取任务失败: {e}"))?
}

/// 保存工作区文本文件（覆盖或新建；同名约束同 read）。
#[tauri::command]
pub async fn workspace_write(
    state: State<'_, AppState>,
    path: String,
    content: String,
) -> Result<(), String> {
    let home = state.home.clone();
    let runtime_base = runtime_base(&state);
    tauri::async_runtime::spawn_blocking(move || {
        validate_workspace_rel_path(&path).map_err(|_| "非法文件路径".to_string())?;
        let root = home.join("agent");
        // 主配置虚拟条目：完整校验（TOML 解析 + Config 校验 + provider 引用
        // 一致性）通过才落盘，与配置栏目「从文件导入」同一通道（错误文案
        // 自带「未写入文件」语义，直接透传）。
        if is_config_virtual(&root, &path) {
            if content.trim().is_empty() {
                return Err("内容为空：主配置不能保存为空文件".into());
            }
            return config_import_raw_for(&home, &content);
        }
        let base = root
            .canonicalize()
            .map_err(|e| format!("工作区不可用: {e}"))?;
        let target = base.join(&path);
        // 目标必须仍落在工作区内（父目录可能尚不存在，用词法前缀 + 物理校验双保险）。
        if let Some(parent) = target.parent() {
            let canonical_parent = parent
                .canonicalize()
                .map_err(|e| format!("目标目录不存在: {e}"))?;
            if !canonical_parent.starts_with(&base) {
                return Err("目标目录越出工作区".into());
            }
        }
        // 保留对象在**截断之前**拒绝（R17 P1-08）：面板保存一次就能毁掉下次
        // 启动依赖的 marker / 锁。
        if is_state_db_target(&runtime_base, &target) {
            return Err("运行时状态文件不能通过文件面板保存".into());
        }
        if is_room_state_target(&runtime_base, &target) {
            return Err("群聊房间数据不能通过文件面板保存".into());
        }
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !is_workspace_editable_text(name) {
            return Err("仅支持保存文本类文件".into());
        }
        if content.len() as u64 > WORKSPACE_TEXT_MAX_BYTES {
            return Err("内容超过 1MB 上限".into());
        }
        // 叶子不跟随符号链接：`notes.md -> state.sqlite`（或指向工作区外的文件）能过扩展名
        // 白名单，fs::write 却会顺着链接写到目标上。已存在的目标必须是普通文件。
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err("目标是符号链接，应用内编辑不跟随链接写入".into());
            }
            Ok(meta) if !meta.is_file() => return Err("目标不是文件".into()),
            _ => {}
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
        }
        // 上面的探测与这里的打开之间仍有窗口（悬空链接被摆进来）：打开后按句柄核对，
        // 核对通过才截断、写入。
        let mut file =
            open_for_write_nofollow(&target, false).map_err(|e| format!("保存失败: {e}"))?;
        // 截断前按**持有句柄**再核一次实际目标（R18/R19 P1-08）：检查与打开之间
        // 被换成别名路径（8.3 短名 / 大小写变体 / 指向保留对象的链接）也拦得住。
        match handle_path(&file) {
            Some(real) => {
                // 句柄落点带 verbatim/UNC 前缀时按 path_key 同口径规范化后再比。
                let real = normalize_handle_path(real);
                // 打开前的父目录检查挡不住「打开后名字对应关系已变」：截断前按
                // **句柄落点**复核工作区边界与保留对象（R20 P1-08）。
                if !path_key_starts_with(&real, &base) {
                    return Err("目标越出工作区".into());
                }
                if is_state_db_target(&runtime_base, &real) {
                    return Err("运行时状态文件不能通过文件面板保存".into());
                }
                if is_room_state_target(&runtime_base, &real) {
                    return Err("群聊房间数据不能通过文件面板保存".into());
                }
            }
            None => {
                // 支持句柄查询的平台（Windows / Linux / Android）上，拿不到句柄
                // 落点就不能证明要截断的是哪个对象——拒绝写入（R19 P1-08）。
                if cfg!(any(windows, target_os = "linux", target_os = "android")) {
                    return Err("无法核对写入目标的真实落点，已拒绝保存".into());
                }
            }
        }
        file.set_len(0)
            .and_then(|()| std::io::Write::write_all(&mut file, content.as_bytes()))
            .map_err(|e| format!("保存失败: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("保存任务失败: {e}"))?
}

/// 解析工作区内已存在的文件/目录（copy/delete/rename 共用）：返回 (base, entry)。
///
/// 只 canonicalize 父目录，叶子用 `symlink_metadata` 探存在性、**不跟随**：删除 / 重命名
/// 的对象是条目本身——`link -> notes/` 删的该是链接而不是 notes/ 里的内容，改名改的也是
/// 链接。需要读内容的调用方（复制）自己再对叶子 canonicalize 一次校验真实落点。
fn resolve_workspace_entry(
    root: &std::path::Path,
    path: &str,
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    if path.is_empty() {
        return Err("路径不能为空".into());
    }
    validate_workspace_rel_path(path).map_err(|_| "非法路径".to_string())?;
    let base = root
        .canonicalize()
        .map_err(|e| format!("工作区不可用: {e}"))?;
    let joined = base.join(path);
    let (parent, name) = match (joined.parent(), joined.file_name()) {
        (Some(parent), Some(name)) => (parent.to_path_buf(), name.to_os_string()),
        _ => return Err("非法路径".into()),
    };
    let canonical_parent = parent.canonicalize().map_err(|e| format!("不存在: {e}"))?;
    if !canonical_parent.starts_with(&base) {
        return Err("路径越出工作区".into());
    }
    let entry = canonical_parent.join(name);
    std::fs::symlink_metadata(&entry).map_err(|e| format!("不存在: {e}"))?;
    Ok((base, entry))
}

/// 删除符号链接本身（不碰目标）。Windows 的目录链接 / junction 要用 `remove_dir`，
/// 文件链接用 `remove_file`：按条目自己的类型选删法，两种都试、报与类型相符的那个错误
/// （文件链接因共享冲突删不掉时，不能用 `remove_dir` 的「目录名无效」盖掉真因）。
fn remove_symlink(entry: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        type RemoveFn = fn(&std::path::Path) -> std::io::Result<()>;
        let is_dir_link =
            std::fs::symlink_metadata(entry).is_ok_and(|meta| meta.file_type().is_symlink_dir());
        let (first, second): (RemoveFn, RemoveFn) = if is_dir_link {
            (|p| std::fs::remove_dir(p), |p| std::fs::remove_file(p))
        } else {
            (|p| std::fs::remove_file(p), |p| std::fs::remove_dir(p))
        };
        match first(entry) {
            Ok(()) => Ok(()),
            Err(e) => second(entry).map_err(|_| e),
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(entry)
    }
}

/// 复制类命令要读条目内容，跟随叶子链接解析到真实文件：落点仍须在工作区内，且不能是
/// 运行时数据库（`copyme -> state.sqlite` 这类链接名字无害、内容却是正在写的库）。
fn resolve_workspace_file_content(
    base: &std::path::Path,
    runtime_base: &std::path::Path,
    entry: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let target = entry.canonicalize().map_err(|e| format!("不存在: {e}"))?;
    if !target.starts_with(base) {
        return Err("链接指向工作区外，拒绝复制".into());
    }
    // 保留对象按**实际运行根**判（R20 P1-06）：源 / 解析后的真实落点都要查。
    if is_room_state_target(runtime_base, entry) || is_room_state_target(runtime_base, &target) {
        return Err("群聊房间数据不能通过文件面板复制".into());
    }
    if is_state_db_entry(runtime_base, entry) || is_state_db_entry(runtime_base, &target) {
        return Err(STATE_DB_PROTECTED.into());
    }
    let meta = target
        .metadata()
        .map_err(|e| format!("读取文件信息失败: {e}"))?;
    if !meta.is_file() {
        return Err("仅支持复制文件（目录请进入后逐个复制）".into());
    }
    Ok(target)
}

/// 复制工作区文件为同目录副本（自动命名「原名-副本.扩展」，冲突递增）。
#[tauri::command]
pub async fn workspace_copy_file(
    state: State<'_, AppState>,
    path: String,
) -> Result<String, String> {
    let home = state.home.clone();
    let runtime_base = runtime_base(&state);
    tauri::async_runtime::spawn_blocking(move || {
        copy_workspace_file_with_runtime(&home, &runtime_base, &path)
    })
    .await
    .map_err(|e| format!("复制任务失败: {e}"))?
}

/// 在 `dir` 下找一个尚不存在的副本名并把 `write` 的内容写进去（最多 999 个候选）。
///
/// 「尚不存在」用 `symlink_metadata` 判（`exists()` 会跟随链接：一条事先摆好的悬空链接
/// `x-副本.md -> /别处/新文件` 会被当成空位，`fs::copy` / `fs::write` 顺着链接把内容写到
/// 工作区外）；创建用 [`open_for_write_nofollow`]（POSIX `O_EXCL` 不跟随；Windows 加
/// `FILE_FLAG_OPEN_REPARSE_POINT` 才不跟随）兜住检查与创建之间的窗口。
fn write_fresh_copy(
    dir: &std::path::Path,
    candidate_name: impl Fn(u32) -> String,
    write: impl Fn(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<std::path::PathBuf, String> {
    write_fresh_file(dir, "复制失败", candidate_name, write)
}

/// [`write_fresh_copy`] 的通用形式：`failure` 是错误文案前缀（复制 / 上传 / 保存各自措辞）。
/// 上传、照片编辑保存这类落到 `uploads/` 下、名字可预测（时间戳）的新文件也走这里：
/// 事先摆好的同名悬空链接不会被 `fs::write` 顺着写到工作区外。
fn write_fresh_file(
    dir: &std::path::Path,
    failure: &str,
    candidate_name: impl Fn(u32) -> String,
    write: impl Fn(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<std::path::PathBuf, String> {
    for n in 1..=999u32 {
        let dest = dir.join(candidate_name(n));
        if std::fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        let mut file = match open_for_write_nofollow(&dest, true) {
            Ok(file) => file,
            // 刚被别人占了名字：换下一个候选。
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{failure}: {e}")),
        };
        if let Err(e) = write(&mut file) {
            drop(file);
            let _ = std::fs::remove_file(&dest);
            return Err(format!("{failure}: {e}"));
        }
        return Ok(dest);
    }
    Err(format!("{failure}: 同名文件过多，请手动整理"))
}

/// [`workspace_copy_file`] 的核心（与 Tauri 状态解耦便于测试）：返回相对工作区根的副本路径。
#[cfg(test)]
fn copy_workspace_file(home: &std::path::Path, path: &str) -> Result<String, String> {
    copy_workspace_file_with_runtime(home, &default_runtime_base(home), path)
}

fn copy_workspace_file_with_runtime(
    home: &std::path::Path,
    runtime_base: &std::path::Path,
    path: &str,
) -> Result<String, String> {
    let root = home.join("agent");
    // 主配置虚拟条目：复制为 agent 根下的真实副本（改动主配置前的手动备份路径）。
    if is_config_virtual(&root, path) {
        let bytes =
            std::fs::read(home.join(CONFIG_NAME)).map_err(|e| format!("读取主配置失败: {e}"))?;
        let base = root
            .canonicalize()
            .map_err(|e| format!("工作区不可用: {e}"))?;
        let dest = write_fresh_copy(
            &base,
            |n| {
                if n == 1 {
                    "rclaw-副本.toml".to_string()
                } else {
                    format!("rclaw-副本{n}.toml")
                }
            },
            |file| std::io::Write::write_all(file, &bytes),
        )?;
        return Ok(dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default());
    }
    let (base, entry) = resolve_workspace_entry(&root, path)?;
    // 副本放在条目所在目录、以条目名命名；内容取跟随链接后的真实文件（已校验落点与保留名）。
    let source = resolve_workspace_file_content(&base, runtime_base, &entry)?;
    let src_name = entry
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("文件名不可解析")?;
    let (stem, ext) = match src_name.rsplit_once('.') {
        Some((s, e)) => (s, Some(e)),
        None => (src_name, None),
    };
    let parent = entry.parent().ok_or("父目录不可解析")?;
    // 落点目录本身也不能是房间数据（groups 下的非 .json 文件同样属于房间子树）。
    if is_room_state_target(runtime_base, parent) {
        return Err("群聊房间数据目录不能作为复制落点".into());
    }
    // 副本名一定含「-副本」，不可能撞上根目录保留名（state.sqlite*），无需再核。
    let candidate_name = |n: u32| match (n, ext) {
        (1, Some(e)) => format!("{stem}-副本.{e}"),
        (1, None) => format!("{stem}-副本"),
        (i, Some(e)) => format!("{stem}-副本{i}.{e}"),
        (i, None) => format!("{stem}-副本{i}"),
    };
    let dest = write_fresh_copy(parent, candidate_name, |file| {
        let mut from = std::fs::File::open(&source)?;
        std::io::copy(&mut from, file).map(|_| ())
    })?;
    // 相对工作区根的返回路径（供前端刷新定位；base 已 canonicalize，剥前缀得到相对分量）。
    Ok(dest
        .strip_prefix(&base)
        .map_err(|_| "结果路径异常".to_string())?
        .to_string_lossy()
        .replace('\\', "/"))
}

/// 删除工作区文件或目录（目录递归删除；拒绝删除 agent 根自身）。
#[tauri::command]
pub async fn workspace_delete(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let home = state.home.clone();
    let runtime_base = runtime_base(&state);
    tauri::async_runtime::spawn_blocking(move || {
        if is_config_virtual(&home.join("agent"), &path) {
            return Err("主配置 rclaw.toml 是虚拟条目，不能删除（可清空内容或复制副本）".into());
        }
        delete_workspace_entry_with_runtime(&home, &runtime_base, &path)
    })
    .await
    .map_err(|e| format!("删除任务失败: {e}"))?
}

/// [`workspace_delete`] 的核心（与 Tauri 状态解耦便于测试）。
#[cfg(test)]
fn delete_workspace_entry(home: &std::path::Path, path: &str) -> Result<(), String> {
    delete_workspace_entry_with_runtime(home, &default_runtime_base(home), path)
}

fn delete_workspace_entry_with_runtime(
    home: &std::path::Path,
    runtime_base: &std::path::Path,
    path: &str,
) -> Result<(), String> {
    let (base, entry) = resolve_workspace_entry(&home.join("agent"), path)?;
    // 路径校验已保证非空且全是普通分量，解析不到根本身；留作兜底。
    if entry == base {
        return Err("不能删除工作区根目录".into());
    }
    // 叶子不跟随链接：删的是链接本身，不是它指向的目录 / 文件。
    let meta = std::fs::symlink_metadata(&entry).map_err(|e| format!("读取信息失败: {e}"))?;
    // 运行根本身及其祖先：删目录会递归带走库、锁、房间与迁移结果
    //（R21 P1-06：正式根可能是面板下的自定义子目录）。叶子不是符号链接时还要
    // 按**真实落点**判（R22 P1-06：Windows 8.3 短名 `AGENT~1` 是合法分量）。
    let real_entry = if meta.file_type().is_symlink() {
        None
    } else {
        entry.canonicalize().ok()
    };
    let protects_runtime = |path: &std::path::Path| {
        same_path_key(path, runtime_base) || path_key_starts_with(runtime_base, path)
    };
    if protects_runtime(&entry) || real_entry.as_deref().is_some_and(protects_runtime) {
        return Err("运行时数据目录不能在文件面板里删除".into());
    }
    // 运行时数据库守卫只拦库文件本身与叫保留名的链接：一个叫 `state.sqlite-journal/` 的
    // 【真实目录】不可能是库文件，却会让 SQLite 下次打开失败——安卓上文件面板是应用私有
    // 目录唯一的文件管理器，不放行它用户就只剩清空应用数据一条路。
    // 字面之外还按真实落点判（Windows 8.3 短名 `STATE~1.SQL`、指向库文件的链接）。
    if is_room_state_target(runtime_base, &entry) {
        return Err("群聊房间数据不能在文件面板里删除（会绕过房间版本/实例 CAS）".into());
    }
    if !meta.is_dir() && is_state_db_target(runtime_base, &entry) {
        return Err(STATE_DB_PROTECTED.into());
    }
    if meta.file_type().is_symlink() {
        remove_symlink(&entry).map_err(|e| format!("删除链接失败: {e}"))?;
    } else if meta.is_dir() {
        std::fs::remove_dir_all(&entry).map_err(|e| format!("删除目录失败: {e}"))?;
    } else {
        std::fs::remove_file(&entry).map_err(|e| format!("删除文件失败: {e}"))?;
    }
    Ok(())
}

/// 重命名文件/目录（仅名字，不换目录）：新名不含分隔符/..，目标不得已存在。
#[tauri::command]
pub async fn workspace_rename(
    state: State<'_, AppState>,
    path: String,
    new_name: String,
) -> Result<(), String> {
    let home = state.home.clone();
    let runtime_base = runtime_base(&state);
    tauri::async_runtime::spawn_blocking(move || {
        rename_workspace_entry_with_runtime(&home, &runtime_base, &path, &new_name)
    })
    .await
    .map_err(|e| format!("重命名任务失败: {e}"))?
}

/// [`workspace_rename`] 的核心（与 Tauri 状态解耦便于测试）。
#[cfg(test)]
fn rename_workspace_entry(
    home: &std::path::Path,
    path: &str,
    new_name: &str,
) -> Result<(), String> {
    rename_workspace_entry_with_runtime(home, &default_runtime_base(home), path, new_name)
}

fn rename_workspace_entry_with_runtime(
    home: &std::path::Path,
    runtime_base: &std::path::Path,
    path: &str,
    new_name: &str,
) -> Result<(), String> {
    let name = new_name.trim();
    validate_entry_name(name)?;
    let root = home.join("agent");
    if is_config_virtual(&root, path) {
        return Err("主配置 rclaw.toml 不能重命名".into());
    }
    // 叶子不跟随链接：改名改的是条目本身（链接就改链接，不动它指向的文件）。
    let (base, entry) = resolve_workspace_entry(&root, path)?;
    // 路径校验已保证解析不到根本身（改名根 = 把整个工作区连库搬走）；留作兜底。
    if entry == base {
        return Err("不能重命名工作区根目录".into());
    }
    let parent = entry.parent().ok_or("父目录不可解析")?;
    // 面板根（虚拟配置条目位置）与运行时根（库/锁/房间）分开判：正式根可能是
    // 自定义子根（R20 P1-06）。
    let at_root = same_path_key(parent, &base);
    let parent_is_runtime_root = same_path_key(parent, runtime_base);
    // 运行时数据库：既不能被改名（含 8.3 短名 / 指向它的链接，见 is_state_db_target），
    // 也不能让别的文件改成它的名字（伴生文件可能此刻不存在，一个假 WAL 足以让 SQLite
    // 读坏库）。叫保留名的【真实目录】与 delete 同口径放行：它不是库文件，改走名字
    // 同样能让 SQLite 重新打开库。
    let meta = std::fs::symlink_metadata(&entry).map_err(|e| format!("读取信息失败: {e}"))?;
    // 运行根本身及其祖先不能改名（等同搬走整个运行时目录，R21 P1-06）；叶子
    // 不是符号链接时按真实落点判（R22 P1-06：8.3 短名别名）。
    let real_entry = if meta.file_type().is_symlink() {
        None
    } else {
        entry.canonicalize().ok()
    };
    let protects_runtime = |path: &std::path::Path| {
        same_path_key(path, runtime_base) || path_key_starts_with(runtime_base, path)
    };
    if protects_runtime(&entry) || real_entry.as_deref().is_some_and(protects_runtime) {
        return Err("运行时数据目录不能在文件面板里改名".into());
    }
    if is_room_state_target(runtime_base, &entry) {
        return Err("群聊房间数据不能在文件面板里改名（会绕过房间版本/实例 CAS）".into());
    }
    if (!meta.is_dir() && is_state_db_target(runtime_base, &entry))
        || (parent_is_runtime_root && is_state_db_name(name))
    {
        return Err(STATE_DB_PROTECTED.into());
    }
    let target = parent.join(name);
    // 名字已校验为单个普通分量，join 不可能换目录；再核一遍以免校验与 join 语义脱节。
    if target.parent() != Some(parent) {
        return Err("名称必须是单个文件名，不能是路径".into());
    }
    // 占用判定不跟随链接：悬空链接也算占着这个名字（与 write_fresh_copy 同口径；
    // `exists()` 会把它当成空位，rename 随后静默换掉链接条目）。
    if is_room_state_target(runtime_base, &target) {
        return Err("不能把条目改成群聊房间数据路径".into());
    }
    if std::fs::symlink_metadata(&target).is_ok() {
        return Err("同名文件/目录已存在".into());
    }
    // 根目录的 rclaw.toml 保留给主配置虚拟条目（目录里探不到虚拟名）。
    if at_root && config_virtual_active(&root) && name.eq_ignore_ascii_case(CONFIG_NAME) {
        return Err("rclaw.toml 是主配置保留名（在根目录直接编辑即改主配置）".into());
    }
    std::fs::rename(&entry, &target).map_err(|e| format!("重命名失败: {e}"))
}

/// 在工作区目录下新建文件夹（dir 为当前目录，空 = 根）。
#[tauri::command]
pub async fn workspace_new_folder(
    state: State<'_, AppState>,
    dir: String,
    name: String,
) -> Result<(), String> {
    let home = state.home.clone();
    let runtime_base = runtime_base(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let clean = name.trim();
        validate_entry_name(clean)?;
        let root = home
            .join("agent")
            .canonicalize()
            .map_err(|e| format!("工作区不可用: {e}"))?;
        let base = resolve_workspace_dir(&home.join("agent"), &dir)?;
        // 「位于根」按解析后的目录判断（空 dir = 根；指向根的目录链接解析后也是根）。
        let at_root = base == root;
        let target = base.join(clean);
        if target.parent() != Some(base.as_path()) {
            return Err("名称必须是单个文件名，不能是路径".into());
        }
        // 占用判定不跟随链接（悬空链接也占名字，与 rename / write_fresh_copy 同口径）。
        if std::fs::symlink_metadata(&target).is_ok() {
            return Err("同名文件/目录已存在".into());
        }
        // 根目录的 rclaw.toml 保留给主配置虚拟条目（目录里探不到虚拟名）。
        if at_root && config_virtual_active(&root) && clean.eq_ignore_ascii_case(CONFIG_NAME) {
            return Err("rclaw.toml 是主配置保留名（在根目录直接编辑即改主配置）".into());
        }
        // 运行时数据库伴生文件名同样保留（此刻可能不存在，一个同名目录会让 SQLite
        // 开不了 WAL）；按**运行根**判（R20 P1-06）。
        if is_state_db_entry(&runtime_base, &target) {
            return Err(STATE_DB_PROTECTED.into());
        }
        if is_room_state_target(&runtime_base, &target) {
            return Err("不能在群聊房间数据目录下新建文件夹".into());
        }
        std::fs::create_dir(&target).map_err(|e| format!("创建文件夹失败: {e}"))
    })
    .await
    .map_err(|e| format!("新建文件夹任务失败: {e}"))?
}

/// 系统剪贴板粘贴的暂存目录（home 下、工作区 `agent/` 之外，文件面板看不到）。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const PASTE_STAGING_DIR: &str = ".clipboard-staging";

/// 把 Java 侧落在暂存目录里的剪贴板文件搬进目标目录（[`workspace_paste_from_clipboard`]
/// 的收尾；与 Tauri / JNI 解耦便于在桌面上测试）。`result` 是桥接返回的 `ok:<文件名>`。
///
/// 名字先过关再搬：根目录下的主配置保留名、运行时数据库保留名一律删掉暂存文件并拒绝
/// （`uniqueClipFile` 只对已存在的名字加后缀，此刻不存在的伴生文件名会原名落地）。搬运用
/// [`write_fresh_copy`]：目标目录已有同名条目时按 Java 侧同一口径「名(n).扩展」递增，
/// 且永不跟随目标位置上的链接。返回搬运后的 `ok:<最终文件名>`。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn admit_pasted_file(
    home: &std::path::Path,
    runtime_base: &std::path::Path,
    base: &std::path::Path,
    at_root: bool,
    staging: &std::path::Path,
    result: &str,
) -> Result<String, String> {
    let Some(landed) = result.strip_prefix("ok:") else {
        return Err(format!("剪贴板桥接返回异常: {result}"));
    };
    // 桥接只返回文件名；防御性地要求它确实是单个普通分量，否则不碰文件系统。
    let is_single_component = {
        let mut components = std::path::Path::new(landed).components();
        matches!(
            (components.next(), components.next()),
            (Some(std::path::Component::Normal(first)), None) if first == landed
        )
    };
    if landed.is_empty() || !is_single_component {
        return Err(format!("剪贴板桥接返回了非法文件名: {landed}"));
    }
    let staged = staging.join(landed);
    // 粘贴目标目录本身不能是房间数据（非 .json 文件也会进入房间子树）。
    if is_room_state_target(runtime_base, base) {
        let _ = std::fs::remove_file(&staged);
        return Err("不能把文件粘贴到群聊房间数据目录".into());
    }
    // 粘贴目标不能落在房间目录（新 JSON 会被 GroupStore 当成房间枚举）。
    if is_room_state_target(runtime_base, &base.join(landed)) {
        let _ = std::fs::remove_file(&staged);
        return Err("不能把文件粘贴到群聊房间数据目录".into());
    }
    if at_root
        && landed.eq_ignore_ascii_case(CONFIG_NAME)
        && config_virtual_active(&home.join("agent"))
    {
        let _ = std::fs::remove_file(&staged);
        return Err("rclaw.toml 是主配置保留名（在根目录直接编辑即改主配置）".into());
    }
    // 保留名按**运行根**判（R20 P1-06）：自定义子根下粘贴 state.sqlite 同样拒绝。
    if is_state_db_entry(runtime_base, &base.join(landed)) {
        let _ = std::fs::remove_file(&staged);
        return Err(STATE_DB_PROTECTED.into());
    }
    let (stem, ext) = match landed.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, Some(ext)),
        _ => (landed, None),
    };
    let candidate_name = |n: u32| match (n, ext) {
        (1, _) => landed.to_string(),
        (i, Some(e)) => format!("{stem}({}).{e}", i - 1),
        (i, None) => format!("{stem}({})", i - 1),
    };
    let moved = write_fresh_copy(base, candidate_name, |file| {
        let mut from = std::fs::File::open(&staged)?;
        std::io::copy(&mut from, file).map(|_| ())
    });
    let _ = std::fs::remove_file(&staged);
    let dest = moved.map_err(|e| e.replace("复制失败", "粘贴失败"))?;
    Ok(format!(
        "ok:{}",
        dest.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ))
}

/// 读系统剪贴板落盘到工作区目录（安卓）：文本 →「剪贴板-时间.txt」，
/// content:// URI（文件管理器的「复制」）→ 原名文件。微信/QQ 不写系统
/// 文件剪贴板，从它们导入请用「分享到 RClaw」通道。
#[tauri::command]
pub async fn workspace_paste_from_clipboard(
    state: State<'_, AppState>,
    dir: String,
) -> Result<String, String> {
    #[cfg(target_os = "android")]
    {
        let home = state.home.clone();
        let runtime_base = runtime_base(&state);
        tauri::async_runtime::spawn_blocking(move || {
            let base = resolve_workspace_dir(&home.join("agent"), &dir)?;
            // Java 先落到工作区【外】的暂存目录，Rust 校验名字后再搬进目标目录：保留名
            // （state.sqlite-journal 这类假 hot journal）从不在工作区根出现，哪怕一瞬间。
            let staging = home.join(PASTE_STAGING_DIR);
            std::fs::create_dir_all(&staging).map_err(|e| format!("创建暂存目录失败: {e}"))?;
            let result = rclaw_android::read_clipboard_to_file(&staging.to_string_lossy())
                .map_err(|e| format!("读取剪贴板失败: {e}"))?;
            if result == "empty" {
                return Err("剪贴板没有文本或文件（微信/QQ 内容请用「分享到 RClaw」导入）".into());
            }
            if let Some(reason) = result.strip_prefix("error:") {
                return Err(reason.to_string());
            }
            let at_root = home
                .join("agent")
                .canonicalize()
                .map(|root| root == base)
                .unwrap_or(dir.is_empty());
            admit_pasted_file(&home, &runtime_base, &base, at_root, &staging, &result)
        })
        .await
        .map_err(|e| format!("粘贴任务失败: {e}"))?
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (state, dir);
        Err("粘贴系统剪贴板仅安卓支持（桌面请用「分享到 RClaw」或直接上传）".into())
    }
}

/// 把工作区文件以 FileProvider URI 写入系统剪贴板（安卓）：文件管理器长按
/// 「粘贴」可取出；微信/QQ 不接收系统文件剪贴板，请用「转发到其它应用」。
#[tauri::command]
pub async fn workspace_copy_to_clipboard(
    state: State<'_, AppState>,
    path: String,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        let home = state.home.clone();
        let runtime_base = runtime_base(&state);
        tauri::async_runtime::spawn_blocking(move || {
            // 主配置虚拟条目：以 home 根实体的绝对路径进 FileProvider。
            let abs = if is_config_virtual(&home.join("agent"), &path) {
                home.join(CONFIG_NAME)
            } else {
                // 跟随链接取真实文件；落点越区 / 运行时数据库 / 目录都拒绝。
                let (base, entry) = resolve_workspace_entry(&home.join("agent"), &path)?;
                resolve_workspace_file_content(&base, &runtime_base, &entry)?
            };
            rclaw_android::copy_file_to_clipboard(&abs.to_string_lossy())
                .map_err(|e| format!("复制到系统剪贴板失败: {e}"))
        })
        .await
        .map_err(|e| format!("复制任务失败: {e}"))?
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (state, path);
        Err("复制到系统剪贴板仅安卓支持".into())
    }
}

// ---------------------------------------------------------------------------
// 系统分享接收：Java 侧（ShareReceiver）把分享内容落盘并写 files/pending_share.json，
// 这里消费（读后即删）：GUI 启动/就绪时取一次，开新会话预填附件引用。
// ---------------------------------------------------------------------------

/// 待消费的系统分享。
#[derive(Debug, Serialize)]
pub struct PendingShareDto {
    /// 相对 agent 存储根的已落盘文件（uploads/...）。
    pub files: Vec<String>,
    /// 分享附带的文本（微信「发送给朋友」的留言等）。
    pub text: Option<String>,
}

#[tauri::command]
pub async fn consume_pending_share(
    state: State<'_, AppState>,
) -> Result<Option<PendingShareDto>, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // 旧版单文件优先；新版本每批一个文件，取最早一个并原子认领。
        let legacy = home.join("pending_share.json");
        let path = if legacy.exists() {
            Some(legacy)
        } else {
            std::fs::read_dir(home.join("share_inbox"))
                .ok()
                .and_then(|entries| {
                    entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.file_name()
                                .map(|n| {
                                    let name = n.to_string_lossy();
                                    name.contains(".json") && !name.ends_with(".json.tmp")
                                })
                                .unwrap_or(false)
                        })
                        .min_by_key(|p| p.file_name().map(|n| n.to_owned()))
                })
        };
        let Some(path) = path else {
            return Ok(None);
        };
        let claimed = {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            path.with_file_name(format!(
                "{}.claimed-{nonce}",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "share".to_string())
            ))
        };
        if std::fs::rename(&path, &claimed).is_err() {
            return Ok(None);
        }
        let raw = match std::fs::read_to_string(&claimed) {
            Ok(raw) => raw,
            Err(_) => {
                let _ = std::fs::remove_file(&claimed);
                return Ok(None);
            }
        };
        // 读到即删（与原单文件语义一致）：分享只消费一次，坏文件也不永久卡消费。
        let _ = std::fs::remove_file(&claimed);
        let value: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("pending_share.json 解析失败: {e}"))?;
        let files: Vec<String> = value
            .get("files")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let text = value
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty());
        if files.is_empty() && text.is_none() {
            return Ok(None);
        }
        // C2：系统分享的文件名与独立文本都按配对码规则检查（新旧收件箱共用此入口）。
        // 命中只给固定提示，不把候选内容回显给 UI/模型。
        let filename_hit = files.iter().any(|file| {
            std::path::Path::new(file)
                .file_name()
                .and_then(|name| name.to_str())
                .map(rclaw_store::redact::contains_pairing_code_in_filename)
                .unwrap_or(false)
        });
        let text_hit = text
            .as_deref()
            .map(rclaw_store::redact::contains_pairing_code_in_chat_text)
            .unwrap_or(false);
        if filename_hit || text_hit {
            return Err("分享内容包含多端同步配对码，已按敏感内容拦截".to_string());
        }
        Ok(Some(PendingShareDto { files, text }))
    })
    .await
    .map_err(|e| format!("消费分享任务失败: {e}"))?
}

// ---------------------------------------------------------------------------
// 会话采集（拍照/拍视频/录音）与 whisper 语音转写。
// 采集结果由 Java 侧（CaptureBridge）写 files/capture_result.json（单消费），
// GUI 在采集期间轮询 consume_capture_result 取结果。
// ---------------------------------------------------------------------------

/// 待消费的采集结果。
#[derive(Debug, Serialize)]
pub struct CaptureResultDto {
    /// photo | video。
    pub kind: String,
    /// 相对 agent/ 的落盘文件（取消时为 None）。
    pub file: Option<String>,
}

#[tauri::command]
pub async fn capture_start(state: State<'_, AppState>, kind: String) -> Result<String, String> {
    if kind != "photo" && kind != "video" {
        return Err("不支持的采集类型".into());
    }
    let home = state.home.clone();
    run_blocking("准备拍照", move || {
        // 上一次扫配对码没走完（界面被系统回收）的话，先把它收拾掉：拍下的照片等同于
        // 配对码，不能留着。
        sync::discard_scan(&home);
        // 清掉上一次残留结果，防止旧结果被本轮误消费。
        let _ = std::fs::remove_file(home.join("capture_result.json"));
        Ok(())
    })
    .await?;
    #[cfg(target_os = "android")]
    {
        // "ok" / "permission_requested"（授权后自动续跑）/ "error:<原因>"。
        // 会话拍照/录视频没有扫码那样的请求标识，传空串。
        let status = rclaw_android::capture(&kind, "").map_err(|e| format!("无法启动相机: {e}"))?;
        if let Some(reason) = status.strip_prefix("error:") {
            return Err(format!("相机不可用: {reason}"));
        }
        Ok(status)
    }
    #[cfg(not(target_os = "android"))]
    {
        Err("拍照/录像仅 Android 应用支持".into())
    }
}

#[tauri::command]
pub async fn consume_capture_result(
    state: State<'_, AppState>,
) -> Result<Option<CaptureResultDto>, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let path = home.join("capture_result.json");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Ok(None);
        };
        // 扫配对码的结果不交给会话：有扫码在进行就留给它（`commands::sync`）；没有的话是
        // 一次没人要的扫码，连照片一起收拾掉。
        if sync::is_scan_result(&raw) {
            if !sync::scan_pending(&home) {
                sync::discard_scan(&home);
            }
            return Ok(None);
        }
        // 读到即删：结果只消费一次。
        let _ = std::fs::remove_file(&path);
        let value: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("capture_result.json 解析失败: {e}"))?;
        let kind = value
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if value
            .get("cancelled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return Ok(Some(CaptureResultDto { kind, file: None }));
        }
        let file = value
            .get("file")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        Ok(Some(CaptureResultDto { kind, file }))
    })
    .await
    .map_err(|e| format!("消费采集结果任务失败: {e}"))?
}

#[tauri::command]
pub async fn record_start() -> Result<String, String> {
    #[cfg(target_os = "android")]
    {
        let status = rclaw_android::record_start().map_err(|e| format!("录音启动失败: {e}"))?;
        Ok(status)
    }
    #[cfg(not(target_os = "android"))]
    {
        Err("录音仅 Android 应用支持".into())
    }
}

#[tauri::command]
pub async fn record_stop() -> Result<Option<String>, String> {
    #[cfg(target_os = "android")]
    {
        let rel = rclaw_android::record_stop().map_err(|e| format!("录音停止失败: {e}"))?;
        if rel.is_empty() {
            return Ok(None);
        }
        Ok(Some(rel))
    }
    #[cfg(not(target_os = "android"))]
    {
        Err("录音仅 Android 应用支持".into())
    }
}

/// 原生侧是否正在录音（GUI 授权轮询用：授权后原生自动开录，GUI 据此亮出录音条）。
#[tauri::command]
pub async fn record_active() -> Result<bool, String> {
    #[cfg(target_os = "android")]
    {
        rclaw_android::record_active().map_err(|e| format!("查询录音状态失败: {e}"))
    }
    #[cfg(not(target_os = "android"))]
    {
        Ok(false)
    }
}

#[tauri::command]
pub async fn record_cancel() -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        rclaw_android::record_cancel().map_err(|e| format!("录音取消失败: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        Err("录音仅 Android 应用支持".into())
    }
}

/// 工作区相对路径校验 + 绝对路径解析（只读用途：保存到相册 / 转写等，目标须已存在
/// 且落在 agent 根内）。会删文件的入口用 [`resolve_upload_path`]。
///
/// 与文件面板同一套路径校验（[`validate_workspace_rel_path`]）；运行时数据库不经任何
/// 宿主命令读取 / 复制——哪怕只是「保存到相册」，没有 -wal 的快照也是一份不一致的库。
fn resolve_agent_path(home: &std::path::Path, rel: &str) -> Result<std::path::PathBuf, String> {
    validate_workspace_rel_path(rel).map_err(|_| "非法文件路径".to_string())?;
    let root = home
        .join("agent")
        .canonicalize()
        .map_err(|e| format!("工作区不可用: {e}"))?;
    let canonical = root
        .join(rel)
        .canonicalize()
        .map_err(|e| format!("文件不存在: {e}"))?;
    if !canonical.starts_with(&root) {
        return Err("路径越出工作区".into());
    }
    if is_state_db_entry(&root, &canonical) {
        return Err(STATE_DB_PROTECTED.into());
    }
    Ok(canonical)
}

/// 把采集/编辑产物保存到系统相册（安卓 MediaStore）。返回 "ok" /
/// "permission_requested"（引导用户授权后重试）。
#[tauri::command]
pub async fn save_to_gallery(
    state: State<'_, AppState>,
    rel: String,
    kind: String,
) -> Result<String, String> {
    if !matches!(kind.as_str(), "photo" | "video" | "audio") {
        return Err("不支持的媒体类型".into());
    }
    let home = state.home.clone();
    // 路径解析（canonicalize）、MediaStore 写入 / 桌面文件拷贝都是同步 IO，放阻塞线程池。
    run_blocking("保存到相册", move || {
        // 采集 / 编辑产物都落在 uploads/（上传、拍摄、photo-edited-*），与「放弃采集」同一
        // 口径只认 uploads/ 下的文件：工作区别处的文件（更不用说根下的 state.sqlite）不经
        // 此入口复制到相册。
        let abs = resolve_upload_path(&home, &rel)?;
        save_to_gallery_abs(&home, &abs, &kind)
    })
    .await
}

/// 把一个已解析、已校验落在工作区内的媒体文件写入相册（安卓 MediaStore / 桌面
/// Pictures/RClaw）。调用方负责路径校验（采集入口限 uploads/，会话媒体限工作区）。
fn save_to_gallery_abs(
    home: &std::path::Path,
    abs: &std::path::Path,
    kind: &str,
) -> Result<String, String> {
    let abs = abs.to_string_lossy().to_string();
    #[cfg(target_os = "android")]
    {
        let _ = home;
        let result = rclaw_android::save_to_gallery(&abs, kind)
            .map_err(|e| format!("保存到相册失败: {e}"))?;
        if let Some(reason) = result.strip_prefix("error:") {
            return Err(reason.to_string());
        }
        Ok(result)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = kind;
        // 桌面兜底：拷贝到用户图片目录的 RClaw 子目录。
        let base = std::env::var("USERPROFILE")
            .map(|p| std::path::PathBuf::from(p).join("Pictures"))
            .unwrap_or_else(|_| home.to_path_buf());
        let dir = base.join("RClaw");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败: {e}"))?;
        std::fs::copy(
            &abs,
            dir.join(std::path::Path::new(&abs).file_name().unwrap_or_default()),
        )
        .map_err(|e| format!("保存失败: {e}"))?;
        Ok("ok".into())
    }
}

/// 采集产物路径：在 [`resolve_agent_path`] 之上再要求落在 `uploads/` 内。放弃采集是
/// 一个删除入口、保存到相册是一个复制出去的入口，都只允许碰这里的临时文件——工作区
/// 别处的文件（包括根下的 state.sqlite）不经这两个入口删除 / 复制；按解析后的真实路径
/// 判断，`./uploads/..` 等拼写不影响。
fn resolve_upload_path(home: &std::path::Path, rel: &str) -> Result<std::path::PathBuf, String> {
    let canonical = resolve_agent_path(home, rel)?;
    let uploads = home
        .join("agent")
        .join("uploads")
        .canonicalize()
        .map_err(|e| format!("uploads 目录不可用: {e}"))?;
    if canonical == uploads || !canonical.starts_with(&uploads) {
        return Err("只能操作 uploads/ 下的采集产物".into());
    }
    Ok(canonical)
}

/// 放弃采集产物：删除 uploads/ 里的临时文件（用户点了取消）。
#[tauri::command]
pub async fn discard_capture(state: State<'_, AppState>, rel: String) -> Result<(), String> {
    let home = state.home.clone();
    // 三次 canonicalize + 删除都是同步文件系统调用，与其它文件命令一样下放阻塞线程。
    run_blocking("放弃采集产物", move || {
        let abs = resolve_upload_path(&home, &rel)?;
        match std::fs::remove_file(&abs) {
            Ok(()) => Ok(()),
            // 解析后到删除之间被别处清掉：目标状态已达成，不算失败。
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删除采集产物失败: {e}")),
        }
    })
    .await
}

/// 编辑后的照片落盘（前端画布导出的 JPEG base64）。返回相对 agent/ 的路径。
#[tauri::command]
pub async fn save_edited_photo(
    state: State<'_, AppState>,
    data_base64: String,
) -> Result<String, String> {
    use base64::Engine;
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data_base64.as_bytes())
            .map_err(|e| format!("照片数据解码失败: {e}"))?;
        if bytes.is_empty() {
            return Err("照片数据为空".into());
        }
        let dir = home.join("agent").join("uploads");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败: {e}"))?;
        // 文件名按毫秒时间戳可预测：事先摆好的同名悬空链接不能让 `fs::write` 顺着写到
        // 工作区外——用不跟随链接的 CREATE_NEW 创建，撞上已有条目换序号重试。
        let stamp = chrono_like_ts();
        let path = write_fresh_file(
            &dir,
            "写盘失败",
            |n| {
                if n == 1 {
                    format!("photo-edited-{stamp}.jpg")
                } else {
                    format!("photo-edited-{stamp}-{n}.jpg")
                }
            },
            |file| std::io::Write::write_all(file, &bytes),
        )?;
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(format!("uploads/{file_name}"))
    })
    .await
    .map_err(|e| format!("保存编辑照片任务失败: {e}"))?
}

/// 毫秒时间戳（本地小工具，避免为命名文件引入时间库依赖）。
fn chrono_like_ts() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// 单调序号：毫秒时间戳在同一毫秒内并发会撞名，用它兜底区分。
#[cfg(target_os = "android")]
fn temp_file_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// whisper 语音转写：模型 ggml-base-q5_1（约 57MB，中文可用），首次使用时下载。
// 链路：m4a/aac →（Java MediaCodec）→ 16k WAV →（librclaw_whisper.so）→ 文本。
// ---------------------------------------------------------------------------

const WHISPER_MODEL_FILE: &str = "ggml-base-q5_1.bin";
/// 国内镜像优先，官方源兜底（模型在 ggerganov/whisper.cpp HF 仓库）。
const WHISPER_MODEL_URLS: [&str; 2] = [
    "https://hf-mirror.com/ggerganov/whisper.cpp/resolve/main/ggml-base-q5_1.bin",
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base-q5_1.bin",
];

#[derive(Debug, Serialize)]
pub struct WhisperModelStatus {
    pub installed: bool,
    pub size: u64,
    pub downloading: bool,
    pub received: u64,
    pub total: u64,
}

#[tauri::command]
pub async fn whisper_model_status(
    state: State<'_, AppState>,
) -> Result<WhisperModelStatus, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let model = home.join("models").join(WHISPER_MODEL_FILE);
        let (installed, size) = match std::fs::metadata(&model) {
            Ok(meta) if meta.len() > 1024 * 1024 => (true, meta.len()),
            _ => (false, 0),
        };
        let mut downloading = false;
        let mut received = 0u64;
        let mut total = 0u64;
        if let Ok(raw) = std::fs::read_to_string(home.join("models/download_status.json")) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
                downloading = matches!(
                    value.get("state").and_then(|v| v.as_str()),
                    Some("downloading") | Some("copying")
                );
                received = value.get("received").and_then(|v| v.as_u64()).unwrap_or(0);
                total = value.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
            }
        }
        Ok(WhisperModelStatus {
            installed,
            size,
            downloading,
            received,
            total,
        })
    })
    .await
    .map_err(|e| format!("读取模型状态任务失败: {e}"))?
}

#[tauri::command]
pub async fn whisper_model_download(state: State<'_, AppState>) -> Result<(), String> {
    // 已装好或已有下载在跑就不再触发（downloadModel 幂等，UI 侧也轮询状态）。
    let model = state.home.join("models").join(WHISPER_MODEL_FILE);
    if model.is_file() {
        return Ok(());
    }
    let status_path = state.home.join("models/download_status.json");
    if let Ok(raw) = std::fs::read_to_string(&status_path) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
            // copying = 从 APK assets 复制 57MB 模型中（也是"进行中"）：不拦的话
            // 双击下载会起两个线程写同一 .part，rename 后得到损坏模型。
            // 状态超龄（复制/下载中途进程被杀会永久残留）视为失效放行重下，
            // 否则之后每次下载都被守卫静默吞掉、模型永远装不上。
            let in_progress = matches!(
                value.get("state").and_then(|v| v.as_str()),
                Some("downloading") | Some("copying")
            );
            let stale = std::fs::metadata(&status_path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(600));
            if in_progress && !stale {
                return Ok(());
            }
        }
    }
    let urls: Vec<&str> = WHISPER_MODEL_URLS.to_vec();
    #[cfg(target_os = "android")]
    {
        rclaw_android::whisper_model_download(&urls, WHISPER_MODEL_FILE)
            .map_err(|e| format!("启动模型下载失败: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = urls;
        Err("模型下载仅 Android 应用支持".into())
    }
}

/// 转写工作区音频文件（uploads/...），返回识别文本。阻塞推理在阻塞线程池跑。
#[tauri::command]
pub async fn whisper_transcribe(
    state: State<'_, AppState>,
    rel: String,
    language: Option<String>,
) -> Result<String, String> {
    let home = state.home.clone();
    let audio = resolve_agent_path(&home, &rel)?;
    let model = home.join("models").join(WHISPER_MODEL_FILE);
    if !model.is_file() {
        return Err("whisper 模型未下载（先在录音面板下载模型）".into());
    }
    let lang = language
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "auto".into());
    #[cfg(target_os = "android")]
    {
        tauri::async_runtime::spawn_blocking(move || {
            let wav = home.join(format!(
                "whisper-tmp-{}-{}.wav",
                chrono_like_ts(),
                temp_file_seq()
            ));
            let result = (|| -> Result<String, String> {
                let decode =
                    rclaw_android::decode_to_wav(&audio.to_string_lossy(), &wav.to_string_lossy())
                        .map_err(|e| format!("音频解码调用失败: {e}"))?;
                if decode != "ok" {
                    return Err(decode.trim_start_matches("error:").to_string());
                }
                if !rclaw_android::load_whisper_lib()
                    .map_err(|e| format!("加载 whisper 库失败: {e}"))?
                {
                    return Err("whisper 推理库未打包（librclaw_whisper.so 缺失）".into());
                }
                let raw = rclaw_android::whisper_transcribe(
                    &model.to_string_lossy(),
                    &wav.to_string_lossy(),
                    &lang,
                )
                .map_err(|e| format!("转写调用失败: {e}"))?;
                if let Some(reason) = raw.strip_prefix("error:") {
                    return Err(reason.to_string());
                }
                Ok(raw)
            })();
            // 所有路径（含失败）都清掉临时 WAV，不再残留在 filesDir 根。
            let _ = std::fs::remove_file(&wav);
            result
        })
        .await
        .map_err(|e| format!("转写任务失败: {e}"))?
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (audio, model, lang);
        Err("whisper 转写仅 Android 应用支持".into())
    }
}

// ---------------------------------------------------------------------------
// SOUL 人格库（配置页「人格（SOUL）」卡片）
// ---------------------------------------------------------------------------

/// 一个人格条目（内置或用户导入）。
#[derive(serde::Serialize)]
pub struct SoulPersonaDto {
    /// 稳定标识：内置人格用 `BUILTIN_SOULS[].id`，导入文件用文件名（去掉扩展名）。
    pub id: String,
    /// 展示名：内置用中文标签，导入用文件名。
    pub label: String,
    pub file_name: String,
    pub builtin: bool,
    /// 是否为当前生效人格（按内容比对）。
    pub active: bool,
    pub bytes: u64,
}

#[derive(serde::Serialize)]
pub struct SoulStateDto {
    pub personas: Vec<SoulPersonaDto>,
    /// 生效人格 `config/SOUL.md` 是否被用户编辑过（不等于库内任何文件）。
    pub active_edited: bool,
    pub active_path: String,
    pub souls_dir: String,
    /// `[agent] soul_enabled`：false 时人格文件仍会写入，但重启后不注入提示词。
    pub soul_enabled: bool,
    /// 生效人格有内容、但库内有多份同内容且缺少选择标记——无法唯一确定是哪份。
    pub active_ambiguous: bool,
    /// 生效人格缺失/为空/仍是占位（还没播种或被清空）。与「歧义」分开报，
    /// UI 不能用「同内容多份」的文案去解释空状态。
    pub active_empty: bool,
}

#[derive(serde::Serialize)]
pub struct SoulApplyDto {
    /// applied / needs_confirm / already_active / not_found
    pub status: String,
    pub persona: Option<String>,
    /// 覆盖前的备份路径（仅当旧人格被编辑过并覆盖时）。
    pub backup: Option<String>,
}

#[derive(serde::Deserialize)]
pub struct SoulImportItemIn {
    pub file_name: String,
    /// 文件内容（base64；后端解码后做 UTF-8/NUL/大小校验）。
    pub content_b64: String,
}

#[derive(serde::Serialize)]
pub struct SoulImportResultDto {
    pub file_name: String,
    pub saved_as: Option<String>,
    pub error: Option<String>,
}

/// 解析人格库所在的 Layout：优先用已启动 agent 的解析结果（Android 的 base_dir
/// 由宿主改写为绝对路径），未启动时退回 `home/agent`（与文件面板口径一致）。
fn soul_layout(state: &State<'_, AppState>) -> rclaw_store::Layout {
    if let Some(layout) = state.layout() {
        return layout;
    }
    // agent 未启动：按 rclaw.toml 的 base_dir 解析（相对路径按 home 解析，
    // 与桌面启动时的工作目录口径一致），否则人格会写进错误的 agent 目录。
    // 只读入口：人格库查看/导入不触发启动迁移写盘（r24-P2）。
    let base_dir = rclaw_cli::config::Config::load_from_dir_readonly(&state.home)
        .ok()
        .map(|cfg| {
            let configured = std::path::PathBuf::from(&cfg.agent.base_dir);
            if configured.is_absolute() {
                configured
            } else {
                state.home.join(configured)
            }
        })
        .unwrap_or_else(|| state.home.join("agent"));
    rclaw_store::Layout::new(base_dir)
}

/// 读取 `[agent] soul_enabled`，配置不可读时也保持关闭。
fn soul_enabled_from_config(home: &std::path::Path) -> bool {
    // 只读入口：查看人格库不触发启动迁移写盘。
    rclaw_cli::config::Config::load_from_dir_readonly(home)
        .map(|cfg| cfg.agent.soul_enabled)
        .unwrap_or(false)
}

fn persona_dto(entry: &rclaw_store::PersonaEntry) -> SoulPersonaDto {
    let builtin = rclaw_store::BUILTIN_SOULS
        .iter()
        .find(|p| p.file_name == entry.file_name);
    SoulPersonaDto {
        id: builtin
            .map(|p| p.id.to_string())
            .unwrap_or_else(|| entry.file_name.clone()),
        label: builtin
            .map(|p| p.label.to_string())
            .unwrap_or_else(|| entry.file_name.clone()),
        file_name: entry.file_name.clone(),
        builtin: builtin.is_some(),
        active: entry.active,
        bytes: entry.bytes,
    }
}

#[tauri::command]
pub async fn soul_personas(state: State<'_, AppState>) -> Result<SoulStateDto, String> {
    let layout = soul_layout(&state);
    let enabled = soul_enabled_from_config(&state.home);
    tauri::async_runtime::spawn_blocking(move || {
        // 一次持锁取完整状态（列表 + 已编辑 + 空 + 歧义），避免多次快照之间
        // 插入 apply/import 导致「当前人格徽标」与其他提示互相矛盾。
        let soul_state = rclaw_store::personas_state(&layout).map_err(|e| e.to_string())?;
        Ok(SoulStateDto {
            personas: soul_state.entries.iter().map(persona_dto).collect(),
            active_edited: soul_state.active_edited,
            active_ambiguous: soul_state.active_ambiguous,
            active_empty: soul_state.active_empty,
            active_path: layout.soul_file.display().to_string(),
            souls_dir: rclaw_store::souls_dir(&layout).display().to_string(),
            soul_enabled: enabled,
        })
    })
    .await
    .map_err(|e| format!("读取人格库失败: {e}"))?
}

#[tauri::command]
pub async fn soul_clear(state: State<'_, AppState>) -> Result<(), String> {
    let layout = soul_layout(&state);
    tauri::async_runtime::spawn_blocking(move || {
        rclaw_store::soul::sync_remove(&layout, rclaw_store::soul::SYNC_ACTIVE_PATH)
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 应用人格。`personaId` 接受内置 id 或库内文件名（两者都映射到库内文件名）。
///
/// 信任边界：`force=true` 只是「用户在 UI 上点过确认」的传声筒——能调用本
/// command 的前端脚本都能传 true。本应用 WebView 只加载本地打包页面、不接受
/// 远程内容，所以确认放前端可接受；真正的数据保护在 store 层：覆盖前**必然**
/// 先写 `<timestamp>` 备份（`soul.rs::backup_active_soul`）。
#[tauri::command]
pub async fn soul_apply(
    state: State<'_, AppState>,
    persona_id: String,
    force: bool,
) -> Result<SoulApplyDto, String> {
    let layout = soul_layout(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let file_name = rclaw_store::BUILTIN_SOULS
            .iter()
            .find(|p| p.id == persona_id || p.file_name == persona_id)
            .map(|p| p.file_name.to_string())
            .unwrap_or(persona_id);
        let outcome =
            rclaw_store::apply_persona(&layout, &file_name, force).map_err(|e| e.to_string())?;
        Ok(match outcome {
            rclaw_store::ApplyOutcome::Applied { persona, backup } => SoulApplyDto {
                status: "applied".into(),
                persona: Some(persona),
                backup: backup.map(|p| p.display().to_string()),
            },
            rclaw_store::ApplyOutcome::NeedsConfirm => SoulApplyDto {
                status: "needs_confirm".into(),
                persona: None,
                backup: None,
            },
            rclaw_store::ApplyOutcome::AlreadyActive => SoulApplyDto {
                status: "already_active".into(),
                persona: None,
                backup: None,
            },
            rclaw_store::ApplyOutcome::NotFound => SoulApplyDto {
                status: "not_found".into(),
                persona: None,
                backup: None,
            },
        })
    })
    .await
    .map_err(|e| format!("应用人格失败: {e}"))?
}

/// 批量导入人格文件（手机/本机文件选择器多选后一次提交）。
#[tauri::command]
pub async fn soul_import(
    state: State<'_, AppState>,
    items: Vec<SoulImportItemIn>,
) -> Result<Vec<SoulImportResultDto>, String> {
    use base64::Engine as _;
    if items.is_empty() {
        return Ok(Vec::new());
    }
    // 解码前先挡住超批请求：不能先为一万个文件分配 Vec/解码再拒绝（Android 会 OOM）。
    if items.len() > rclaw_store::MAX_IMPORT_FILES {
        return Err(format!(
            "一次最多导入 {} 个文件（收到 {} 个）",
            rclaw_store::MAX_IMPORT_FILES,
            items.len()
        ));
    }
    // base64 长度上界（含填充余量）：超长样本直接判失败，不分配解码缓冲。
    let max_b64_len = rclaw_store::MAX_IMPORT_BYTES / 3 * 4 + 8;
    let layout = soul_layout(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let mut decoded = Vec::with_capacity(items.len());
        let mut results: Vec<SoulImportResultDto> = Vec::new();
        for item in items {
            if item.content_b64.len() > max_b64_len {
                results.push(SoulImportResultDto {
                    file_name: item.file_name,
                    saved_as: None,
                    error: Some(format!(
                        "文件过大（上限 {} 字节）",
                        rclaw_store::MAX_IMPORT_BYTES
                    )),
                });
                continue;
            }
            match base64::engine::general_purpose::STANDARD.decode(item.content_b64.as_bytes()) {
                Ok(bytes) => decoded.push(rclaw_store::ImportItem {
                    file_name: item.file_name,
                    content: bytes,
                }),
                // 单项解码失败只影响该项：其余文件照常导入。
                Err(e) => results.push(SoulImportResultDto {
                    file_name: item.file_name,
                    saved_as: None,
                    error: Some(format!("内容解码失败: {e}")),
                }),
            }
        }
        let imported =
            rclaw_store::import_from_files(&layout, &decoded).map_err(|e| e.to_string())?;
        results.extend(imported.into_iter().map(|r| SoulImportResultDto {
            file_name: r.file_name,
            saved_as: r.saved_as,
            error: r.error,
        }));
        // 成功项排前面，UI 汇总更好读。
        results.sort_by_key(|r| r.saved_as.is_none());
        Ok(results)
    })
    .await
    .map_err(|e| format!("导入人格失败: {e}"))?
}

#[cfg(test)]
mod plan_projection_tests {
    use super::*;

    fn event(kind: &str, fields: serde_json::Value) -> (u64, serde_json::Value) {
        let mut value = serde_json::json!({ "event": kind });
        if let (Some(obj), Some(extra)) = (value.as_object_mut(), fields.as_object()) {
            for (key, field) in extra {
                obj.insert(key.clone(), field.clone());
            }
        }
        (1, value)
    }

    fn blank_plan() -> PlanDto {
        PlanDto {
            plan_id: "p".into(),
            name: "p".into(),
            completed: false,
            aborted: false,
            paused: false,
            succeeded: None,
            updated_at: 0,
            steps: Vec::new(),
        }
    }

    #[test]
    fn aborted_plans_project_as_finished_and_stop_spinning() {
        // 执行器守卫补写的 plan_aborted：整体收尾 + 运行中的步骤回 pending；下一代
        // plan_started 复位中止态。
        let mut plan = blank_plan();
        project_plan_events(
            &mut plan,
            &[
                event(
                    "plan_started",
                    serde_json::json!({"steps": [{"id": "a", "task": "跑"}, {"id": "b", "task": "等"}]}),
                ),
                event("step_started", serde_json::json!({"step": "a"})),
                event("plan_paused", serde_json::json!({})),
                event("plan_aborted", serde_json::json!({"reason": "取消"})),
            ],
        );
        assert!(plan.completed && plan.aborted);
        assert!(!plan.paused, "已结束的计划不再显示暂停");
        assert_eq!(plan.steps[0].status, "pending");
        assert_eq!(plan.steps[1].status, "pending");
        project_plan_events(
            &mut plan,
            &[event(
                "plan_started",
                serde_json::json!({"steps": ["a", "b"], "resumed": true}),
            )],
        );
        assert!(!plan.completed && !plan.aborted);

        // 没有终态事件、执行者也不在本进程：按已中止收口；执行者在则原样保留。
        let mut orphan = blank_plan();
        project_plan_events(
            &mut orphan,
            &[
                event("plan_started", serde_json::json!({"steps": ["a"]})),
                event("step_started", serde_json::json!({"step": "a"})),
            ],
        );
        let mut live = orphan.clone();
        reconcile_with_executor(&mut live, true);
        assert!(!live.completed);
        assert_eq!(live.steps[0].status, "running");
        reconcile_with_executor(&mut orphan, false);
        assert!(orphan.completed && orphan.aborted);
        assert_eq!(orphan.steps[0].status, "pending");
        // 已正常收尾的计划不受影响（不被改成 aborted）。
        let mut done = blank_plan();
        project_plan_events(
            &mut done,
            &[
                event("plan_started", serde_json::json!({"steps": ["a"]})),
                event("plan_completed", serde_json::json!({"succeeded": 0})),
            ],
        );
        reconcile_with_executor(&mut done, false);
        assert!(done.completed && !done.aborted);
        // plan_completed 落下时仍 running 的步骤（执行器只在内存里判 skipped、没补步骤
        // 事件的路径）不得继续转圈。
        let mut unsettled = blank_plan();
        project_plan_events(
            &mut unsettled,
            &[
                event("plan_started", serde_json::json!({"steps": ["a", "b"]})),
                event("step_started", serde_json::json!({"step": "a"})),
                event(
                    "step_finished",
                    serde_json::json!({"step": "a", "outcome": "succeeded"}),
                ),
                event("step_started", serde_json::json!({"step": "b"})),
                event("plan_completed", serde_json::json!({"succeeded": 1})),
            ],
        );
        assert!(unsettled.completed && !unsettled.aborted);
        assert_eq!(unsettled.steps[0].status, "succeeded");
        assert_eq!(unsettled.steps[1].status, "pending");
    }

    #[test]
    fn projection_covers_step_lifecycle_and_legacy_step_shapes() {
        let mut plan = blank_plan();
        let events = vec![
            event(
                "plan_started",
                serde_json::json!({
                    "name": "巡检",
                    "steps": [
                        {"id": "a", "task": "收集"},
                        {"id": "b", "task": "汇总"}
                    ]
                }),
            ),
            event(
                "step_finished",
                serde_json::json!({"step": "a", "outcome": "succeeded", "summary": "完成"}),
            ),
            event(
                "step_skipped",
                serde_json::json!({"step": "b", "reason": "依赖未成功"}),
            ),
            event("plan_completed", serde_json::json!({"succeeded": 1})),
        ];
        project_plan_events(&mut plan, &events);
        assert_eq!(plan.name, "巡检");
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].status, "succeeded");
        assert_eq!(plan.steps[0].summary, "完成");
        assert_eq!(plan.steps[1].status, "skipped");
        assert!(plan.completed);
        assert_eq!(plan.succeeded, Some(1));

        // 旧版 journal 的 steps 为 id 数组。
        let mut legacy = blank_plan();
        project_plan_events(
            &mut legacy,
            &[event(
                "plan_started",
                serde_json::json!({"steps": ["x", "y"]}),
            )],
        );
        assert_eq!(legacy.steps.len(), 2);
        assert_eq!(legacy.steps[0].id, "x");
        assert_eq!(legacy.steps[0].status, "pending");
    }

    #[test]
    fn projection_marks_started_steps_running_until_terminal() {
        let mut plan = blank_plan();
        project_plan_events(
            &mut plan,
            &[
                (
                    1,
                    serde_json::json!({
                        "ts": 1000,
                        "event": "plan_started",
                        "steps": [{"id": "a", "task": "t"}, {"id": "b", "task": "u"}]
                    }),
                ),
                (
                    2,
                    serde_json::json!({"ts": 1100, "event": "step_started", "step": "a"}),
                ),
                (
                    3,
                    serde_json::json!({"ts": 1200, "event": "step_started", "step": "b"}),
                ),
            ],
        );
        assert_eq!(plan.steps[0].status, "running");
        assert_eq!(plan.steps[1].status, "running");
        // 终态覆盖运行中；重跑（started 在 finished 后）重新置 running。
        project_plan_events(
            &mut plan,
            &[(
                4,
                serde_json::json!({"ts": 1300, "event": "step_finished", "step": "a", "outcome": "succeeded"}),
            )],
        );
        assert_eq!(plan.steps[0].status, "succeeded");
        project_plan_events(
            &mut plan,
            &[(
                5,
                serde_json::json!({"ts": 1400, "event": "step_started", "step": "a"}),
            )],
        );
        assert_eq!(plan.steps[0].status, "running");
    }

    #[test]
    fn paused_plans_survive_the_recent_history_limit() {
        // 回归：可见性截断曾对全部计划一刀切 6 条——7 个更晚的计划（哪怕已收尾）
        // 会把一个暂停中的计划挤出返回窗口，「继续」按钮从此无处可点，执行器在
        // 暂停标志上永远挂起。未收尾计划必须全量保留。
        let mut plans: Vec<PlanDto> = (0..8)
            .map(|index| {
                let mut plan = blank_plan();
                plan.plan_id = format!("done-{index}");
                plan.updated_at = 1000 + index;
                plan.completed = true;
                plan
            })
            .collect();
        let mut paused = blank_plan();
        paused.plan_id = "paused-old".into();
        paused.paused = true;
        paused.updated_at = 1; // 最早，按旧截断必被挤掉
        plans.push(paused);

        let visible = retain_visible_plans(plans);
        assert!(
            visible.iter().any(|p| p.plan_id == "paused-old"),
            "暂停中的计划不得被挤出: {:?}",
            visible.iter().map(|p| &p.plan_id).collect::<Vec<_>>()
        );
        // 已收尾历史仍截断到 6 条。
        assert_eq!(
            visible.iter().filter(|p| p.completed).count(),
            6,
            "已完成历史截断保留"
        );
        // 结果整体按 updated_at 倒序。
        let times: Vec<i64> = visible.iter().map(|p| p.updated_at).collect();
        let mut sorted = times.clone();
        sorted.sort_unstable_by_key(|t| std::cmp::Reverse(*t));
        assert_eq!(times, sorted);
    }

    #[test]
    fn projection_reads_rfc3339_and_millisecond_timestamps() {
        let mut plan = blank_plan();
        project_plan_events(
            &mut plan,
            &[
                (
                    1,
                    serde_json::json!({
                        "ts": "2026-10-13T13:44:37.113778700+00:00",
                        "event": "plan_started",
                        "steps": [{"id": "a", "task": "t"}]
                    }),
                ),
                (
                    2,
                    serde_json::json!({"ts": 1791899277000i64, "event": "plan_paused"}),
                ),
            ],
        );
        // RFC3339（执行器形态）与毫秒 int（手拼形态）都应推进 updated_at；
        // 后到的毫秒值更大，排序取最新。
        assert_eq!(plan.updated_at, 1_791_899_277_000);

        // 无法解析的 ts 不清零已有值。
        project_plan_events(
            &mut plan,
            &[(
                3,
                serde_json::json!({"ts": "not-a-time", "event": "plan_resumed"}),
            )],
        );
        assert_eq!(plan.updated_at, 1_791_899_277_000);
        assert!(!plan.paused);
    }

    #[test]
    fn projection_flips_paused_and_resumed_in_event_order() {
        // 回归：plan_resumed 曾被 plan_started 的合并分支吞掉（clippy unreachable_patterns
        // 揪出）——暂停后恢复必须翻得回 false。
        let mut plan = blank_plan();
        let events = vec![
            event(
                "plan_started",
                serde_json::json!({"name": "n", "steps": [{"id": "a", "task": "t"}]}),
            ),
            event("plan_paused", serde_json::json!({})),
            event("plan_resumed", serde_json::json!({})),
        ];
        project_plan_events(&mut plan, &events);
        assert!(!plan.paused, "恢复事件必须清除暂停态");

        // 波次边界恢复（UI / 执行器写 plan_unpaused）：同样翻回非暂停。
        let mut held = blank_plan();
        project_plan_events(
            &mut held,
            &[
                event(
                    "plan_started",
                    serde_json::json!({"steps": [{"id": "a", "task": "t"}]}),
                ),
                event("plan_paused", serde_json::json!({})),
                event("plan_unpaused", serde_json::json!({})),
            ],
        );
        assert!(!held.paused, "plan_unpaused 必须清除暂停态");
        assert_eq!(held.steps[0].status, "pending");

        // 最后一条是暂停 → paused；收尾事件强制清除暂停（收尾后暂停无意义）。
        let mut paused = blank_plan();
        project_plan_events(&mut paused, &[event("plan_paused", serde_json::json!({}))]);
        assert!(paused.paused);
        project_plan_events(
            &mut paused,
            &[event("plan_completed", serde_json::json!({"succeeded": 0}))],
        );
        assert!(!paused.paused && paused.completed);
    }

    #[test]
    fn projection_tracks_verification_lifecycle() {
        // 目标执行成功但等待 verdict → verifying（不是 ✓）；verdict 判定终局。
        let mut plan = blank_plan();
        project_plan_events(
            &mut plan,
            &[
                event(
                    "plan_started",
                    serde_json::json!({"steps": [{"id": "t", "task": "干活"}, {"id": "v", "task": "验证"}]}),
                ),
                event(
                    "step_finished",
                    serde_json::json!({"step": "t", "outcome": "succeeded", "awaiting_verdict": true, "summary": "产出"}),
                ),
            ],
        );
        assert_eq!(
            plan.steps[0].status, "verifying",
            "awaiting_verdict 不是终态成功"
        );

        // 未耗尽：目标带失败原因回 pending（执行器重跑）。
        project_plan_events(
            &mut plan,
            &[event(
                "verdict_failed",
                serde_json::json!({"verifier": "v", "target": "t", "round": 1, "reasons": ["缺测试", "断言错"]}),
            )],
        );
        assert_eq!(plan.steps[0].status, "pending");
        assert!(
            plan.steps[0].summary.contains("缺测试"),
            "{}",
            plan.steps[0].summary
        );

        // 重跑 → verifying → 轮次耗尽：目标 failed（验证者自己的 step_finished 不覆盖目标）。
        project_plan_events(
            &mut plan,
            &[
                event("step_started", serde_json::json!({"step": "t"})),
                event(
                    "step_finished",
                    serde_json::json!({"step": "t", "outcome": "succeeded", "awaiting_verdict": true}),
                ),
                event(
                    "verdict_failed",
                    serde_json::json!({"verifier": "v", "target": "t", "round": 2, "exhausted": true, "reasons": ["仍缺测试"]}),
                ),
            ],
        );
        assert_eq!(plan.steps[0].status, "failed", "轮次耗尽必须落 failed");

        // pass → 目标 succeeded（verdict_passed 是目标的终局事实源）。
        project_plan_events(
            &mut plan,
            &[
                event("step_started", serde_json::json!({"step": "t"})),
                event(
                    "step_finished",
                    serde_json::json!({"step": "t", "outcome": "succeeded", "awaiting_verdict": true}),
                ),
                event(
                    "verdict_passed",
                    serde_json::json!({"verifier": "v", "target": "t", "round": 3}),
                ),
            ],
        );
        assert_eq!(plan.steps[0].status, "succeeded");

        // 验证者不可用（step_unverified）：目标终局 failed，不是 skipped。
        let mut unverified = blank_plan();
        project_plan_events(
            &mut unverified,
            &[
                event(
                    "plan_started",
                    serde_json::json!({"steps": [{"id": "t", "task": "t"}]}),
                ),
                event(
                    "step_finished",
                    serde_json::json!({"step": "t", "outcome": "succeeded", "awaiting_verdict": true}),
                ),
                event(
                    "step_unverified",
                    serde_json::json!({"step": "t", "verifier": "v", "reason": "验证者不可用"}),
                ),
            ],
        );
        assert_eq!(unverified.steps[0].status, "failed");
    }

    #[test]
    fn projection_resumes_generation_resets_completion_and_inherits_success() {
        // 第一代：a 成功、b 失败、整体收尾。
        let mut plan = blank_plan();
        project_plan_events(
            &mut plan,
            &[
                event(
                    "plan_started",
                    serde_json::json!({"name": "巡检", "steps": [{"id": "a", "task": "收集"}, {"id": "b", "task": "汇总"}]}),
                ),
                event(
                    "step_finished",
                    serde_json::json!({"step": "a", "outcome": "succeeded", "summary": "数据就绪"}),
                ),
                event(
                    "step_finished",
                    serde_json::json!({"step": "b", "outcome": "failed", "summary": "源挂了"}),
                ),
                event("plan_completed", serde_json::json!({"succeeded": 1})),
            ],
        );
        assert!(plan.completed);

        // resume（同一 journal 流上的第二个 plan_started + plan_resumed）：
        // 整体收尾态复位（否则恢复中的计划永远「已完成」，todo 与暂停按钮全消失）；
        // a 按 resume 语义继承 succeeded（执行器不重跑也不重报），b 回 pending。
        project_plan_events(
            &mut plan,
            &[
                event(
                    "plan_started",
                    serde_json::json!({"name": "巡检", "steps": [{"id": "a", "task": "收集"}, {"id": "b", "task": "汇总改"}]}),
                ),
                event("plan_resumed", serde_json::json!({})),
            ],
        );
        assert!(!plan.completed, "resume 必须复位 completed");
        assert_eq!(plan.succeeded, None);
        assert!(!plan.paused);
        assert_eq!(plan.steps[0].status, "succeeded", "上代成功步骤继承");
        assert_eq!(plan.steps[0].summary, "数据就绪");
        assert_eq!(plan.steps[0].task, "收集");
        assert_eq!(plan.steps[1].status, "pending", "失败步骤重跑");
        assert_eq!(plan.steps[1].task, "汇总改");

        // verifying 的目标同样跨代保留（resume 只补跑验证者）。
        let mut verifying = blank_plan();
        project_plan_events(
            &mut verifying,
            &[
                event(
                    "plan_started",
                    serde_json::json!({"steps": [{"id": "t", "task": "t"}, {"id": "v", "task": "v"}]}),
                ),
                event(
                    "step_finished",
                    serde_json::json!({"step": "t", "outcome": "succeeded", "awaiting_verdict": true}),
                ),
                event(
                    "plan_started",
                    serde_json::json!({"steps": [{"id": "t", "task": "t"}, {"id": "v", "task": "v"}]}),
                ),
            ],
        );
        assert_eq!(
            verifying.steps[0].status, "verifying",
            "等验证者的目标跨代保留"
        );
        assert_eq!(verifying.steps[1].status, "pending");
    }

    #[test]
    fn plan_seeded_states_are_authoritative() {
        // 回归：验证对耗尽时 resume 保持 failed（seed_verdict_replay 不重跑也不重报
        // 事件），投影的继承启发式曾把它重置回 pending——恢复后的计划永远显示待跑。
        // plan_seeded 的 states 是权威状态表，照单全收。
        let mut plan = blank_plan();
        project_plan_events(
            &mut plan,
            &[
                event(
                    "plan_started",
                    serde_json::json!({"name": "n", "steps": [{"id": "impl", "task": "干"}, {"id": "prove", "task": "验"}]}),
                ),
                event(
                    "step_finished",
                    serde_json::json!({"step": "impl", "outcome": "succeeded", "awaiting_verdict": true}),
                ),
                event(
                    "step_finished",
                    serde_json::json!({"step": "prove", "outcome": "failed", "verdict": "fail", "target": "impl"}),
                ),
                event(
                    "verdict_failed",
                    serde_json::json!({"verifier": "prove", "target": "impl", "round": 2, "exhausted": true}),
                ),
                event("plan_completed", serde_json::json!({"succeeded": 0})),
                // resume：新一代开始（启发式只继承 succeeded/verifying，impl/prove 都会
                // 归零），随后 plan_seeded 给出权威状态。
                event(
                    "plan_started",
                    serde_json::json!({"name": "n", "steps": [{"id": "impl", "task": "干"}, {"id": "prove", "task": "验"}]}),
                ),
                event("plan_resumed", serde_json::json!({})),
                event(
                    "plan_seeded",
                    serde_json::json!({
                        "inherited": 0,
                        "states": {"impl": "failed", "prove": "failed"}
                    }),
                ),
            ],
        );
        assert!(!plan.completed, "resume 复位收尾态");
        assert_eq!(
            plan.steps[0].status, "failed",
            "验证对耗尽保持 failed（权威状态表覆盖启发式）"
        );
        assert_eq!(plan.steps[1].status, "failed");
    }
}

/// `history_entries`（快照 / 增量共用的行→条目映射）的口径测试。
#[cfg(test)]
mod history_entries_tests {
    use super::*;
    use rclaw_core::{ContentBlock, Message, Role};

    fn text_msg(id: i64, role: Role, text: &str) -> Message {
        Message {
            id,
            role,
            content: vec![ContentBlock::text(text)],
            tool_call_id: None,
            // ts 取 id 同值：断言 DTO 原样带出落库时间，不依赖真实时钟。
            ts: id,
        }
    }

    fn tool_use_msg(id: i64) -> Message {
        Message {
            id,
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "shell".into(),
                input: serde_json::json!({"command": "ls"}),
            }],
            tool_call_id: None,
            ts: id,
        }
    }

    /// 工具迭代行：reasoning + tool_use（build_assistant_message 的落库形态）。
    fn reasoning_tool_use_msg(id: i64, reasoning: &str) -> Message {
        Message {
            id,
            role: Role::Assistant,
            content: vec![
                ContentBlock::Reasoning {
                    reasoning_content: reasoning.into(),
                },
                ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "shell".into(),
                    input: serde_json::json!({"command": "ls"}),
                },
            ],
            tool_call_id: None,
            ts: id,
        }
    }

    fn tool_result_carrier(id: i64) -> Message {
        Message {
            id,
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "ok".into(),
                is_error: false,
            }],
            tool_call_id: None,
            ts: 0,
        }
    }

    fn no_metas() -> ToolCallMetas {
        ToolCallMetas::new()
    }

    #[test]
    fn first_screen_budget_counts_rows_not_derived_entries() {
        // 行 1 user；行 2 派生 thinking + status；行 3 assistant。按行保留最近 2 行 →
        // 行 2 的两条派生条目同进退，不会出现「思考块留下、正文裁掉」的半行。
        let msgs = vec![
            text_msg(1, Role::User, "q"),
            reasoning_tool_use_msg(2, "想一想"),
            text_msg(3, Role::Assistant, "done"),
        ];
        let mut entries = history_entries(&msgs, &no_metas(), &ModelMetas::new());
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.id, e.role.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (1, "user"),
                (2, "thinking"),
                (2, "status"),
                (3, "assistant")
            ]
        );
        retain_last_rows(&mut entries, 2);
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.id, e.role.as_str()))
                .collect::<Vec<_>>(),
            vec![(2, "thinking"), (2, "status"), (3, "assistant")]
        );
        // 预算不小于行数时原样保留；预算为 0 清空。
        retain_last_rows(&mut entries, 2);
        assert_eq!(entries.len(), 3);
        retain_last_rows(&mut entries, 0);
        assert!(entries.is_empty());
    }

    #[test]
    fn maps_status_with_tool_calls_and_skips_carriers_and_compaction() {
        let msgs = vec![
            text_msg(1, Role::User, "  hello  "),
            text_msg(2, Role::User, "[CONTEXT COMPACTION] 摘要"),
            tool_use_msg(3),
            tool_result_carrier(4),
            text_msg(5, Role::Assistant, "done"),
        ];
        let entries = history_entries(&msgs, &no_metas(), &ModelMetas::new());
        assert_eq!(
            entries,
            vec![
                HistoryMsgDto {
                    id: 1,
                    role: "user".into(),
                    content: "hello".into(),
                    ts: 1,
                    tool_calls: None,
                    model_info: None,
                    owner_user_id: None,
                },
                HistoryMsgDto {
                    id: 3,
                    role: "status".into(),
                    content: "🔧 调用工具: shell".into(),
                    ts: 3,
                    tool_calls: Some(vec![ToolCallDto {
                        id: "call_1".into(),
                        name: "shell".into(),
                        input: serde_json::json!({"command": "ls"}),
                        input_truncated: false,
                        skill: None,
                        duration_ms: None,
                        is_error: None,
                        aborted: false,
                    }]),
                    model_info: None,
                    owner_user_id: Some(1),
                },
                HistoryMsgDto {
                    id: 5,
                    role: "assistant".into(),
                    content: "done".into(),
                    ts: 5,
                    tool_calls: None,
                    model_info: None,
                    owner_user_id: Some(1),
                },
            ]
        );
    }

    #[test]
    fn attachment_only_user_row_still_owns_following_entries() {
        // 纯附件用户消息也要产出可定位的 user 行（展示文案与前端 sendTo 一致：
        // `[附件] name`），后续 thinking / assistant 条目带 owner_user_id；前端直接
        // 按内容对位盖章，不再靠按段猜锚点（2026-12-16 dsh r7 P1 / r11 P2）。
        let attachment_user = Message {
            id: 7,
            role: Role::User,
            content: vec![ContentBlock::AttachmentRef {
                path: ".attachments/send/0/a.png".into(),
                name: "a.png".into(),
                mime: "image/png".into(),
                size: 3,
                sha256: "a".repeat(64),
                send_id: "send".into(),
                vendor: String::new(),
            }],
            tool_call_id: None,
            ts: 7,
        };
        let text_and_attachment_user = Message {
            id: 9,
            role: Role::User,
            content: vec![
                ContentBlock::text("看图"),
                ContentBlock::AttachmentRef {
                    path: ".attachments/send/0/b.png".into(),
                    name: "b.png".into(),
                    mime: "image/png".into(),
                    size: 3,
                    sha256: "b".repeat(64),
                    send_id: "send".into(),
                    vendor: String::new(),
                },
            ],
            tool_call_id: None,
            ts: 9,
        };
        let msgs = vec![
            text_msg(1, Role::User, "上一轮"),
            text_msg(2, Role::Assistant, "上一答"),
            attachment_user,
            text_msg(8, Role::Assistant, "看图回答"),
            text_and_attachment_user,
            text_msg(10, Role::Assistant, "再答"),
        ];
        let entries = history_entries(&msgs, &no_metas(), &ModelMetas::new());
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.id, e.role.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (1, "user"),
                (2, "assistant"),
                (7, "user"),
                (8, "assistant"),
                (9, "user"),
                (10, "assistant"),
            ],
        );
        assert_eq!(entries[1].owner_user_id, Some(1));
        assert_eq!(entries[2].content, "[附件] a.png");
        assert_eq!(entries[3].owner_user_id, Some(7));
        assert_eq!(entries[4].content, "看图\n[附件] b.png");
        assert_eq!(entries[5].owner_user_id, Some(9));
    }

    #[test]
    fn side_table_metas_enrich_tool_calls_by_id() {
        let mut metas = no_metas();
        metas.insert(
            3,
            vec![rclaw_store::ToolCallMetaRecord {
                tool_use_id: "call_1".into(),
                skill: Some("pdf".into()),
                started_ms: Some(1),
                duration_ms: Some(42),
                is_error: true,
                aborted: false,
            }],
        );
        let entries = history_entries(&[tool_use_msg(3)], &metas, &ModelMetas::new());
        let calls = entries[0]
            .tool_calls
            .as_ref()
            .expect("status 条目带 tool_calls");
        assert_eq!(calls[0].skill.as_deref(), Some("pdf"));
        assert_eq!(calls[0].duration_ms, Some(42));
        assert_eq!(calls[0].is_error, Some(true));
    }

    #[test]
    fn reasoning_block_maps_to_thinking_before_status_and_text() {
        let msgs = vec![
            text_msg(1, Role::User, "问题"),
            reasoning_tool_use_msg(2, "先想想"),
            text_msg(3, Role::Assistant, "答案"),
        ];
        // thinking 在同行 status 之前；行 2 无 Text 块，不产出 assistant 条目。
        // 快照与增量同一映射（status 两条路径都产出，前端按文案对位盖章）。
        let entries = history_entries(&msgs, &no_metas(), &ModelMetas::new());
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.id, e.role.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (1, "user"),
                (2, "thinking"),
                (2, "status"),
                (3, "assistant")
            ],
        );
        assert_eq!(entries[1].content, "先想想");
    }

    #[test]
    fn empty_and_whitespace_reasoning_are_skipped() {
        let mut msg = reasoning_tool_use_msg(2, "  ");
        msg.content.insert(
            0,
            ContentBlock::Reasoning {
                reasoning_content: "".into(),
            },
        );
        let entries = history_entries(std::slice::from_ref(&msg), &no_metas(), &ModelMetas::new());
        assert_eq!(
            entries.iter().map(|e| e.role.as_str()).collect::<Vec<_>>(),
            vec!["status"],
            "空/空白 reasoning 不应产出 thinking 条目（工具轮 status 仍在）"
        );
    }

    #[test]
    fn multiple_reasoning_blocks_aggregate_into_one_entry() {
        let msg = Message {
            id: 2,
            role: Role::Assistant,
            content: vec![
                ContentBlock::Reasoning {
                    reasoning_content: "第一段".into(),
                },
                ContentBlock::Reasoning {
                    reasoning_content: " 第二段 ".into(),
                },
            ],
            tool_call_id: None,
            ts: 2,
        };
        let entries = history_entries(&[msg], &no_metas(), &ModelMetas::new());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].role, "thinking");
        assert_eq!(entries[0].content, "第一段\n\n第二段");
    }

    #[test]
    fn full_tool_iteration_row_maps_thinking_text_status_in_order() {
        // build_assistant_message 的完整形态：reasoning + tool_use + text 同一行。
        // 条目序与直播一致：思考 → 随附说明（intermediate 先出站）→ 工具行。
        let msg = Message {
            id: 2,
            role: Role::Assistant,
            content: vec![
                ContentBlock::Reasoning {
                    reasoning_content: "想想".into(),
                },
                ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "read".into(),
                    input: serde_json::json!({"path": "a.md"}),
                },
                ContentBlock::text("小结"),
            ],
            tool_call_id: None,
            ts: 2,
        };
        let entries = history_entries(&[msg], &no_metas(), &ModelMetas::new());
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.id, e.role.as_str()))
                .collect::<Vec<_>>(),
            vec![(2, "thinking"), (2, "assistant"), (2, "status")],
        );
        assert_eq!(entries[0].content, "想想");
        assert_eq!(entries[1].content, "小结");
        assert_eq!(entries[2].content, "🔧 调用工具: read");
    }

    #[test]
    fn checkpoints_pair_with_write_calls_by_path_suffix() {
        let detail = rclaw_store::ToolChainDetail {
            assistant: Message {
                id: 7,
                role: Role::Assistant,
                content: vec![
                    ContentBlock::ToolUse {
                        id: "call_0".into(),
                        name: "read".into(),
                        input: serde_json::json!({"path": "src/a.rs"}),
                    },
                    ContentBlock::ToolUse {
                        id: "call_1".into(),
                        name: "write".into(),
                        input: serde_json::json!({"path": "src/a.rs", "content": "new"}),
                    },
                ],
                tool_call_id: None,
                ts: 7,
            },
            results: vec![rclaw_store::ToolResultDetail {
                tool_use_id: "call_1".into(),
                content: "written".into(),
                is_error: false,
            }],
            metas: vec![],
            checkpoints: vec![rclaw_store::FileCheckpointRecord {
                id: 1,
                group_id: 9,
                path: "C:/work/agent/src/a.rs".into(),
                before: Some("old".into()),
                before_hash: None,
                after_hash: Some("h".into()),
                is_rewind: false,
                anchor_message_id: Some(8),
            }],
        };
        let dto = tool_chain_detail_dto(7, &detail);
        assert_eq!(dto.calls.len(), 2);
        // read 不配 checkpoint；write 按路径后缀配到，before 原样带出。
        assert!(dto.calls[0].checkpoint.is_none());
        assert!(dto.calls[0].result.is_none());
        let cp = dto.calls[1]
            .checkpoint
            .as_ref()
            .expect("write 配到 checkpoint");
        assert_eq!(cp.before.as_deref(), Some("old"));
        assert!(!cp.deleted);
        assert_eq!(
            dto.calls[1].result.as_ref().map(|r| r.content.as_str()),
            Some("written")
        );
    }

    fn checkpoint(id: i64, path: &str) -> rclaw_store::FileCheckpointRecord {
        rclaw_store::FileCheckpointRecord {
            id,
            group_id: 9,
            path: path.into(),
            before: Some(format!("old-{id}")),
            before_hash: None,
            after_hash: Some("h".into()),
            is_rewind: false,
            anchor_message_id: None,
        }
    }

    #[test]
    fn checkpoint_pairing_prefers_exact_then_longest_suffix() {
        // 同链：call_0 `write a.rs`（内容未变，没有 checkpoint）、call_1 `write src/a.rs`
        // （有 checkpoint）。逐调用贪心会让 call_0 按短后缀 `/a.rs` 抢走 `…/src/a.rs`；
        // 两档全局配对把它留给更长后缀的 call_1，call_0 不配。
        let cp_src = checkpoint(1, "C:/work/agent/src/a.rs");
        let shadow = serde_json::json!({"path": "a.rs"});
        let nested = serde_json::json!({"path": "src/a.rs"});
        let paired = pair_checkpoints(&[("write", &shadow), ("write", &nested)], &[&cp_src]);
        assert!(paired[0].is_none());
        assert_eq!(paired[1].map(|cp| cp.id), Some(1));

        // 两个都改动了：`a.rs` 的后缀同时命中 `…/a.rs` 与 `…/src/a.rs`，长后缀先定
        // `src/a.rs` ↔ `…/src/a.rs`，`a.rs` 拿剩下的 `…/a.rs`——与 checkpoint 落库顺序无关。
        let cp_root = checkpoint(2, "C:/work/agent/a.rs");
        let paired = pair_checkpoints(
            &[("write", &shadow), ("write", &nested)],
            &[&cp_src, &cp_root],
        );
        assert_eq!(paired[0].map(|cp| cp.id), Some(2));
        assert_eq!(paired[1].map(|cp| cp.id), Some(1));

        // 相等优先于后缀：绝对路径入参（反斜杠）直接配到自己的 checkpoint。
        let absolute = serde_json::json!({"path": "C:\\work\\agent\\a.rs"});
        let paired = pair_checkpoints(&[("edit", &absolute)], &[&cp_src, &cp_root]);
        assert_eq!(paired[0].map(|cp| cp.id), Some(2));

        // 与写入侧同口径的词法规范化：`.` / `..` / 重复分隔符折叠后，绝对入参仍走相等档、
        // 相对入参仍按折叠后的长后缀配——`src/./a.rs` 的 checkpoint 不会被 `a.rs` 抢走。
        let dotted_abs = serde_json::json!({"path": "C:\\work\\agent\\src\\.\\a.rs"});
        let paired = pair_checkpoints(&[("write", &shadow), ("write", &dotted_abs)], &[&cp_src]);
        assert!(paired[0].is_none());
        assert_eq!(paired[1].map(|cp| cp.id), Some(1));
        let dotted_rel = serde_json::json!({"path": "./src/../src//./a.rs"});
        let paired = pair_checkpoints(&[("write", &shadow), ("write", &dotted_rel)], &[&cp_src]);
        assert!(paired[0].is_none());
        assert_eq!(paired[1].map(|cp| cp.id), Some(1));

        // 写入侧 display_path 去掉 verbatim 前缀、PathBuf::pop 在根上不动：`\\?\C:\…` 按
        // 相等配对；`C:\..\…`、`\\?\UNC\server\share\..\…` 的 `..` 不越过盘符 / 共享名。
        let verbatim = serde_json::json!({"path": "\\\\?\\C:\\work\\agent\\a.rs"});
        let paired = pair_checkpoints(&[("write", &verbatim)], &[&cp_src, &cp_root]);
        assert_eq!(paired[0].map(|cp| cp.id), Some(2));
        let drive_parent = serde_json::json!({"path": "C:\\..\\work\\agent\\a.rs"});
        let paired = pair_checkpoints(&[("write", &drive_parent)], &[&cp_src, &cp_root]);
        assert_eq!(paired[0].map(|cp| cp.id), Some(2));
        let cp_unc = checkpoint(4, "//server/share/x.rs");
        let unc_parent = serde_json::json!({"path": "\\\\?\\UNC\\server\\share\\..\\x.rs"});
        let paired = pair_checkpoints(&[("write", &unc_parent)], &[&cp_unc]);
        assert_eq!(paired[0].map(|cp| cp.id), Some(4));

        // 同一文件多次写入：同档内按调用顺序各配一条；非写工具 / 无 path 不参与。
        let cp_again = checkpoint(3, "C:/work/agent/src/a.rs");
        let read = serde_json::json!({"path": "src/a.rs"});
        let paired = pair_checkpoints(
            &[("read", &read), ("write", &nested), ("edit", &nested)],
            &[&cp_src, &cp_again],
        );
        assert!(paired[0].is_none());
        assert_eq!(paired[1].map(|cp| cp.id), Some(1));
        assert_eq!(paired[2].map(|cp| cp.id), Some(3));
    }
}

#[cfg(test)]
mod chat_record_id_tests {
    use super::{chat_record_id_impl, CHANNEL_DESKTOP};
    use rclaw_core::{Message, Role};
    use rclaw_store::fs::Layout;
    use rclaw_store::session::SessionStore;

    #[tokio::test]
    async fn rejects_invalid_id_and_missing_agent() {
        let err = chat_record_id_impl(None, "bad/id".to_string())
            .await
            .unwrap_err();
        assert!(err.contains("非法会话 id"), "{err}");
        let err = chat_record_id_impl(None, "ok-id".to_string())
            .await
            .unwrap_err();
        assert!(err.contains("agent 尚未启动"), "{err}");
    }

    #[tokio::test]
    async fn run_blocking_propagates_closure_result() {
        let ok = super::run_blocking("测试", || Ok::<i32, String>(7))
            .await
            .unwrap();
        assert_eq!(ok, 7);
        let err = super::run_blocking("测试", || Err::<i32, String>("boom".to_string()))
            .await
            .unwrap_err();
        assert_eq!(err, "boom");
    }

    #[tokio::test]
    async fn run_blocking_reports_join_error_without_panicking_caller() {
        let err = super::run_blocking("测试查询", || -> Result<i32, String> {
            panic!("boom in blocking task")
        })
        .await
        .unwrap_err();
        assert!(err.contains("测试查询任务失败"), "{err}");
    }

    #[tokio::test]
    async fn unknown_chat_is_none_and_existing_chat_returns_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(Layout::new(dir.path().join("agent")));
        assert_eq!(
            chat_record_id_impl(Some(store.clone()), "ghost".to_string())
                .await
                .unwrap(),
            None
        );
        store
            .append(CHANNEL_DESKTOP, "c1", &Message::plain(Role::User, "hi"))
            .unwrap();
        let row = chat_record_id_impl(Some(store.clone()), "c1".to_string())
            .await
            .unwrap()
            .expect("会话应已落库");
        assert!(row > 0);
        // 再查一次稳定返回同一行主键。
        assert_eq!(
            chat_record_id_impl(Some(store), "c1".to_string())
                .await
                .unwrap(),
            Some(row)
        );
    }
}

// ---------------------------------------------------------------------------
// 内置阅读器 md 保存核心的守卫测试（codex 方案评审 P0-1/P0-2 回归）。
// ---------------------------------------------------------------------------
#[cfg(test)]
mod doc_save_tests {
    use super::doc_sha256_hex;
    use std::sync::Arc;

    /// 搭一个 home/agent 工作区，返回 (home, agent 根的绝对路径)。
    fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("临时目录");
        let home = dir.path().to_path_buf();
        std::fs::create_dir_all(home.join("agent")).expect("创建 agent 根");
        (dir, home)
    }

    /// 阻塞保存要求候选根为 canonical 形态（身份检查 `root_canon != root`）：
    /// 测试同样传 canonical 根（与生产调用方 JNI meta.base / validate 返回值
    /// 同口径）。
    fn canonical_agent_root(home: &std::path::Path) -> std::path::PathBuf {
        super::storage_workspace_root(home)
    }

    fn sha_of(path: &std::path::Path) -> String {
        doc_sha256_hex(&std::fs::read(path).expect("读取文件"))
    }

    #[test]
    fn is_markdown_doc_rejects_extensionless_md_name() {
        // codex P0-1：`md` 这个文件名没有扩展名，rsplit 会把自己当扩展名。
        assert!(super::is_markdown_doc("报告.md"));
        assert!(super::is_markdown_doc("notes.markdown"));
        assert!(!super::is_markdown_doc("md"));
        assert!(!super::is_markdown_doc("表格.xlsx"));
        assert!(!super::is_markdown_doc("noext"));
    }

    #[test]
    fn save_rejects_traversal_and_windows_hostile_paths() {
        let (_dir, home) = workspace();
        for path in [
            "../escape.md",
            "a\\b.md",
            "/abs.md",
            ".attachments/copy.md",
            "a/.hidden/report.md",
        ] {
            let error = super::save_workspace_doc_with_lock_blocking(
                &canonical_agent_root(&home),
                path,
                b"content",
                &"0".repeat(64),
            )
            .expect_err(path);
            assert!(!error.is_empty(), "{path}");
        }
    }

    #[test]
    fn save_rejects_missing_or_invalid_expected_hash() {
        let (_dir, home) = workspace();
        std::fs::write(home.join("agent").join("a.md"), "old").expect("写文件");
        for expected in ["", "short", &"g".repeat(64)] {
            let error = super::save_workspace_doc_with_lock_blocking(
                &canonical_agent_root(&home),
                "a.md",
                b"new",
                expected,
            )
            .expect_err(expected);
            assert!(error.contains("读时哈希"), "{expected}: {error}");
        }
    }

    #[test]
    fn save_rejects_when_file_rewritten_since_read() {
        let (_dir, home) = workspace();
        let path = home.join("agent").join("a.md");
        std::fs::write(&path, "old").expect("写文件");
        let stale = sha_of(&path);
        std::fs::write(&path, "rewritten by agent").expect("改写");
        let error = super::save_workspace_doc_with_lock_blocking(
            &canonical_agent_root(&home),
            "a.md",
            b"mine",
            &stale,
        )
        .expect_err("应拒绝");
        assert!(error.contains("改写"), "{error}");
        // 原文件内容保持不被覆盖。
        assert_eq!(
            std::fs::read_to_string(&path).expect("读回"),
            "rewritten by agent"
        );
    }

    #[test]
    fn save_success_roundtrip_updates_content_and_returns_new_hash() {
        let (_dir, home) = workspace();
        let path = home.join("agent").join("a.md");
        std::fs::write(&path, "old").expect("写文件");
        let expected = sha_of(&path);
        let new_sha = super::save_workspace_doc_with_lock_blocking(
            &canonical_agent_root(&home),
            "a.md",
            b"# new\ncontent\n",
            &expected,
        )
        .expect("保存成功");
        assert_eq!(new_sha, doc_sha256_hex(b"# new\ncontent\n"));
        assert_eq!(
            std::fs::read_to_string(&path).expect("读回"),
            "# new\ncontent\n"
        );
    }

    #[test]
    fn save_rejects_oversized_current_file_without_reading_it_all() {
        let (_dir, home) = workspace();
        let path = home.join("agent").join("big.md");
        // 稀疏文件：set_len 直接把 metadata 撑过上限，不实际占盘。
        let file = std::fs::File::create(&path).expect("创建");
        file.set_len(super::MEDIA_MAX_BYTES + 1).expect("set_len");
        drop(file);
        let error = super::save_workspace_doc_with_lock_blocking(
            &canonical_agent_root(&home),
            "big.md",
            b"x",
            &"0".repeat(64),
        )
        .expect_err("应拒绝");
        assert!(error.contains("大小上限"), "{error}");
    }

    #[test]
    fn save_rejects_non_markdown_real_target() {
        let (_dir, home) = workspace();
        // 真实目标是 txt：请求名再合法也要被真实扩展名检查拦下（P0-1）。
        std::fs::write(home.join("agent").join("real.txt"), "x").expect("写文件");
        let error = super::save_workspace_doc_with_lock_blocking(
            &canonical_agent_root(&home),
            "real.txt",
            b"x",
            &"0".repeat(64),
        )
        .expect_err("应拒绝");
        assert!(error.contains("Markdown"), "{error}");
    }

    /// P0-2：同一把规范路径锁下，两个写者持相同旧哈希、不同新内容并发保存，
    /// 至多一个成功（后到的读到新内容 → 哈希失配 → 拒绝），不会互相静默覆盖。
    /// 真双线程 + 屏障同步起跑（单线程 join! 会顺序拿锁，测不出竞争，codex
    /// R1 P2-6）。
    #[test]
    fn concurrent_saves_with_same_baseline_allow_exactly_one_winner() {
        use std::sync::Barrier;
        let (_dir, home) = workspace();
        let path = home.join("agent").join("race.md");
        std::fs::write(&path, "old").expect("写文件");
        let expected = sha_of(&path);
        let expected_a = expected.clone();
        let expected_b = expected.clone();
        let barrier = Arc::new(Barrier::new(2));
        let home_a = canonical_agent_root(&home);
        let barrier_a = Arc::clone(&barrier);
        let handle_a = std::thread::spawn(move || {
            barrier_a.wait();
            super::save_workspace_doc_with_lock_blocking(
                &home_a,
                "race.md",
                b"content-a",
                &expected_a,
            )
            .map(|sha| ("a", sha))
        });
        let home_b = canonical_agent_root(&home);
        let barrier_b = Arc::clone(&barrier);
        let handle_b = std::thread::spawn(move || {
            barrier_b.wait();
            super::save_workspace_doc_with_lock_blocking(
                &home_b,
                "race.md",
                b"content-b",
                &expected_b,
            )
            .map(|sha| ("b", sha))
        });
        let results = vec![
            handle_a.join().expect("线程a"),
            handle_b.join().expect("线程b"),
        ];
        let winners: Vec<_> = results.into_iter().filter_map(|r| r.ok()).collect();
        assert_eq!(winners.len(), 1, "恰一个胜出：{winners:?}");
        let content = std::fs::read_to_string(&path).expect("读回");
        assert!(
            content == "content-a" || content == "content-b",
            "落盘内容是某个胜者的完整内容：{content}"
        );
    }

    /// P0-1/P2-6（unix）：已存在的 md 目标 + 正确基线 → 符号链接别名必须被拒，
    /// 且真实文件内容不变（不是任意错误都算通过）。
    #[cfg(unix)]
    #[test]
    fn save_rejects_symlink_alias_with_correct_baseline_and_keeps_target() {
        let (_dir, home) = workspace();
        let real = home.join("agent").join("real.md");
        std::fs::write(&real, "real content").expect("写文件");
        let baseline = sha_of(&real);
        std::os::unix::fs::symlink("real.md", home.join("agent").join("alias.md"))
            .expect("建符号链接");
        let error = super::save_workspace_doc_with_lock_blocking(
            &canonical_agent_root(&home),
            "alias.md",
            b"attacker content",
            &baseline,
        )
        .expect_err("符号链接别名应被拒");
        assert!(error.contains("符号链接"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&real).expect("读回"),
            "real content",
            "真实目标内容不得变化"
        );
    }

    /// P0-1（unix）：叶子符号链接与「链接名合法但真身不是 md」都要被拒。
    #[cfg(unix)]
    #[test]
    fn save_rejects_symlink_leaf_and_alias_to_non_markdown() {
        let (_dir, home) = workspace();
        std::fs::write(home.join("agent").join("evil.txt"), "x").expect("写文件");
        std::os::unix::fs::symlink("evil.txt", home.join("agent").join("alias.md"))
            .expect("建符号链接");
        let error = super::save_workspace_doc_with_lock_blocking(
            &canonical_agent_root(&home),
            "alias.md",
            b"x",
            &"0".repeat(64),
        )
        .expect_err("符号链接叶子应被拒");
        assert!(
            error.contains("符号链接") || error.contains("Markdown"),
            "{error}"
        );
    }
}

#[cfg(test)]
mod skill_fallback_tests {
    use super::{
        doc_sha256_hex, locate_in_roots, resolve_media_in_roots,
        save_workspace_doc_with_lock_blocking, storage_workspace_root,
    };
    use std::path::Path;

    fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("临时目录");
        let home = dir.path().to_path_buf();
        std::fs::create_dir_all(home.join("agent")).expect("创建 agent 根");
        (dir, home)
    }

    /// 建一个可被识别为技能包的目录（包内 `skills/` 目录 = 技能包结构；与
    /// skill_sync 的 `SKILL.md || skills/` 口径一致，ai-berkshire 走的是后者）。
    fn write_skill_report(root: &Path, pkg: &str, rel: &str, content: &str) {
        let pkg_dir = root.join("skills").join(pkg);
        std::fs::create_dir_all(pkg_dir.join("skills")).expect("建技能包");
        let file = pkg_dir.join(rel);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("建目录");
        }
        std::fs::write(file, content).expect("写技能产物");
    }

    #[test]
    fn fallback_unique_hit_returns_expanded_rel_and_full() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        write_skill_report(&root, "demo-skill", "reports/x.md", "# hi");
        let located = locate_in_roots(
            std::slice::from_ref(&root),
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect("兜底应命中");
        assert_eq!(located.rel, "skills/demo-skill/reports/x.md");
        assert_eq!(located.root, root);
        assert_eq!(located.root_index, 0);
        assert!(located
            .full
            .starts_with(root.join("skills").join("demo-skill")));
        assert!(std::fs::read_to_string(&located.full)
            .expect("读")
            .contains("hi"));
    }

    #[test]
    fn exact_path_wins_over_skill_fallback() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        write_skill_report(&root, "demo-skill", "reports/x.md", "skill");
        std::fs::create_dir_all(root.join("reports")).expect("建目录");
        std::fs::write(root.join("reports").join("x.md"), "exact").expect("写精确文件");
        let located = locate_in_roots(
            std::slice::from_ref(&root),
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect("精确命中");
        assert_eq!(located.rel, "reports/x.md");
        assert_eq!(std::fs::read_to_string(&located.full).expect("读"), "exact");
    }

    #[test]
    fn fallback_disabled_keeps_missing_error() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        write_skill_report(&root, "demo-skill", "reports/x.md", "skill");
        let err = locate_in_roots(
            &[root],
            "reports/x.md",
            false,
            &super::resolve_workspace_doc_path,
        )
        .expect_err("未启用兜底应缺文件");
        assert!(err.to_string().contains("文档文件不存在"), "{err}");
    }

    #[test]
    fn ambiguous_skill_candidates_reject() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        write_skill_report(&root, "alpha", "reports/x.md", "a");
        write_skill_report(&root, "beta", "reports/x.md", "b");
        let err = locate_in_roots(
            &[root],
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect_err("多份命中应拒绝");
        let msg = err.to_string();
        assert!(msg.contains("多个技能包"), "{msg}");
        assert!(msg.contains("skills/alpha/reports/x.md"), "{msg}");
        assert!(msg.contains("skills/beta/reports/x.md"), "{msg}");
    }

    #[test]
    fn exact_in_storage_wins_over_skill_candidate_in_project() {
        let (_dir, home) = workspace();
        let storage = storage_workspace_root(&home);
        let project_dir = tempfile::tempdir().expect("项目目录");
        let project_root = project_dir.path().canonicalize().expect("canonical");
        write_skill_report(&project_root, "alpha", "reports/x.md", "proj-skill");
        std::fs::create_dir_all(storage.join("reports")).expect("建目录");
        std::fs::write(storage.join("reports").join("x.md"), "storage-exact").expect("写精确文件");
        let located = locate_in_roots(
            &[project_root.clone(), storage.clone()],
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect("存储根精确命中");
        assert_eq!(located.root, storage);
        assert_eq!(located.root_index, 1);
        assert_eq!(located.rel, "reports/x.md");
    }

    #[test]
    fn ambiguous_across_roots_reports_both_labels() {
        let (_dir, home) = workspace();
        let storage = storage_workspace_root(&home);
        let project_dir = tempfile::tempdir().expect("项目目录");
        let project_root = project_dir.path().canonicalize().expect("canonical");
        write_skill_report(&project_root, "alpha", "reports/x.md", "p");
        write_skill_report(&storage, "beta", "reports/x.md", "s");
        let err = locate_in_roots(
            &[project_root, storage],
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect_err("跨根两份应拒绝")
        .to_string();
        assert!(err.contains("项目: skills/alpha/reports/x.md"), "{err}");
        assert!(err.contains("存储: skills/beta/reports/x.md"), "{err}");
    }

    #[test]
    fn hidden_and_non_skill_dirs_are_not_candidates() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        // 点开头（.archive）与没有 SKILL.md / 包内 skills/ 的普通目录都不是候选。
        let hidden = root.join("skills").join(".archive").join("reports");
        std::fs::create_dir_all(&hidden).expect("建隐藏目录");
        std::fs::write(hidden.join("x.md"), "hidden").expect("写");
        let plain = root.join("skills").join("not-a-skill").join("reports");
        std::fs::create_dir_all(&plain).expect("建普通目录");
        std::fs::write(plain.join("x.md"), "plain").expect("写");
        let err = locate_in_roots(
            &[root],
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect_err("无候选应缺文件");
        assert!(err.to_string().contains("文档文件不存在"), "{err}");
    }

    #[test]
    fn full_skills_path_is_not_second_guessed() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        write_skill_report(&root, "demo-skill", "reports/x.md", "skill");
        // 已带 skills/ 前缀的路径不做二次 `skills/<技能>/skills/...` 补前缀。
        let err = locate_in_roots(
            &[root],
            "skills/nope/reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect_err("完整路径不兜底");
        assert!(err.to_string().contains("文档文件不存在"), "{err}");
    }

    #[test]
    fn save_uses_resolved_path_exactly_and_rejects_short_path() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        write_skill_report(&root, "demo-skill", "reports/x.md", "old");
        let abs = root.join("skills/demo-skill/reports/x.md");
        let baseline = doc_sha256_hex(b"old");
        // 旧短路径保存：只做精确解析 → 拒绝并带重新打开提示（不搜索兜底）。
        let err = save_workspace_doc_with_lock_blocking(&root, "reports/x.md", b"new", &baseline)
            .expect_err("短路径保存应被拒");
        assert!(err.contains("文档文件不存在"), "{err}");
        assert!(err.contains("重新打开文档"), "{err}");
        assert_eq!(std::fs::read_to_string(&abs).expect("读"), "old");
        // 解析后的完整相对路径：精确解析成功、写回技能包内原文件。
        let sha = save_workspace_doc_with_lock_blocking(
            &root,
            "skills/demo-skill/reports/x.md",
            b"new",
            &baseline,
        )
        .expect("完整路径保存成功");
        assert_eq!(sha, doc_sha256_hex(b"new"));
        assert_eq!(std::fs::read_to_string(&abs).expect("读"), "new");
    }

    #[test]
    fn media_resolve_falls_back_only_when_allowed() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        write_skill_report(&root, "demo-skill", "reports/x.pdf", "pdf");
        let located = resolve_media_in_roots(std::slice::from_ref(&root), "reports/x.pdf", true)
            .expect("启用兜底应命中");
        assert_eq!(located.rel, "skills/demo-skill/reports/x.pdf");
        let err = resolve_media_in_roots(&[root], "reports/x.pdf", false)
            .expect_err("未启用兜底应缺文件");
        assert!(err.contains("媒体文件不存在"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn fallback_rejects_redirect_in_package() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        let pkg = root.join("skills").join("demo-skill");
        std::fs::create_dir_all(pkg.join("skills")).expect("建技能包");
        std::fs::create_dir_all(pkg.join("real")).expect("建真实目录");
        std::fs::write(pkg.join("real").join("x.md"), "x").expect("写");
        std::os::unix::fs::symlink("real", pkg.join("reports")).expect("建链接");
        let err = locate_in_roots(
            &[root],
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect_err("包内链接重定向应被拒")
        .to_string();
        assert!(err.contains("链接重定向"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn save_rejects_package_subdir_redirect() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        let pkg = root.join("skills").join("alpha");
        std::fs::create_dir_all(pkg.join("skills")).expect("建技能包");
        let pkg_b = root.join("skills").join("beta");
        std::fs::create_dir_all(&pkg_b).expect("建第二个包");
        std::fs::write(pkg_b.join("x.md"), "b").expect("写");
        std::os::unix::fs::symlink("../beta", pkg.join("reports")).expect("建链接");
        let err = save_workspace_doc_with_lock_blocking(
            &root,
            "skills/alpha/reports/x.md",
            b"new",
            &doc_sha256_hex(b"b"),
        )
        .expect_err("包内别名保存应被拒");
        assert!(err.contains("链接重定向"), "{err}");
        assert_eq!(
            std::fs::read_to_string(pkg_b.join("x.md")).expect("读"),
            "b"
        );
    }

    #[test]
    fn media_payload_serializes_camel_case_resolved_path() {
        let payload = super::MediaPayload {
            mime: "text/markdown".into(),
            base64: String::new(),
            verified: false,
            writable: None,
            sha256: Some("x".into()),
            workspace: Some("/r".into()),
            identity: None,
            resolved_path: Some("skills/a/reports/x.md".into()),
        };
        let json = serde_json::to_string(&payload).expect("序列化");
        assert!(
            json.contains("\"resolvedPath\":\"skills/a/reports/x.md\""),
            "{json}"
        );
        assert!(!json.contains("resolved_path"), "{json}");
        let none = super::MediaPayload {
            mime: "text/markdown".into(),
            base64: String::new(),
            verified: false,
            writable: None,
            sha256: None,
            workspace: None,
            identity: None,
            resolved_path: None,
        };
        let json = serde_json::to_string(&none).expect("序列化");
        assert!(!json.contains("resolvedPath"), "{json}");
    }

    #[test]
    fn directory_leaf_is_not_a_candidate_hit() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        let pkg = root.join("skills").join("alpha");
        std::fs::create_dir_all(pkg.join("skills")).expect("建包");
        std::fs::create_dir_all(pkg.join("reports").join("x.md")).expect("建同名目录");
        let err = locate_in_roots(
            &[root],
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect_err("目录不算命中");
        assert!(err.to_string().contains("文档文件不存在"), "{err}");
    }

    #[test]
    fn source_gate_requires_trimmed_chat_and_no_blob_or_binding() {
        use super::skill_fallback_source_allowed as allow;
        assert!(allow(Some("c1"), None, None, None));
        assert!(allow(Some("c1"), None, Some(false), Some("")));
        assert!(!allow(Some("   "), None, None, None));
        assert!(!allow(None, None, None, None));
        assert!(!allow(Some("c1"), Some("blob"), None, None));
        assert!(!allow(Some("c1"), None, Some(true), None));
        assert!(!allow(Some("c1"), None, None, Some("/root")));
    }

    #[test]
    fn chat_doc_card_ext_allowlist() {
        use super::is_chat_doc_card_ext as ok;
        for p in [
            "a/report.md",
            "a/x.xlsx",
            "a/x.pdf",
            "a/x.csv",
            "a/x.zip",
            "a/x.docx",
            "a/x.pptx",
        ] {
            assert!(ok(p), "{p}");
        }
        for p in ["a/pic.png", "a/v.mp4", "a/noext", "a/x.exe"] {
            assert!(!ok(p), "{p}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_marker_is_not_a_skill_package() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        let skills = root.join("skills");
        let pkg = skills.join("fake");
        std::fs::create_dir_all(pkg.join("reports")).expect("建目录");
        std::fs::write(pkg.join("reports").join("x.md"), "x").expect("写");
        std::fs::write(skills.join("SKILL.md.target"), "x").expect("写标记目标");
        std::os::unix::fs::symlink(skills.join("SKILL.md.target"), pkg.join("SKILL.md"))
            .expect("建标记链接");
        let err = locate_in_roots(
            &[root],
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect_err("链接标记不算技能包");
        assert!(err.to_string().contains("文档文件不存在"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn read_exact_skill_path_rejects_redirect() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        let pkg = root.join("skills").join("alpha");
        std::fs::create_dir_all(pkg.join("skills")).expect("建包");
        let other = root.join("skills").join("beta");
        std::fs::create_dir_all(&other).expect("建第二个包");
        std::fs::write(other.join("x.md"), "b").expect("写");
        std::os::unix::fs::symlink("../beta", pkg.join("reports")).expect("建链接");
        let err = super::resolve_workspace_doc_path(&root, "skills/alpha/reports/x.md")
            .expect_err("读侧包内别名应被拒");
        assert!(err.to_string().contains("链接重定向"), "{err}");
    }

    #[test]
    fn leading_dot_or_empty_segments_do_not_bypass_skill_pkg_guard() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        write_skill_report(&root, "alpha", "reports/x.md", "a");
        for bad in [
            "./skills/alpha/reports/x.md",
            ".//./skills/alpha/reports/x.md",
        ] {
            let doc = super::resolve_workspace_doc_path(&root, bad)
                .expect_err("文档读：前导 ./ 技能路径必须拒绝");
            assert!(doc.to_string().contains("非法文档路径"), "{bad}: {doc}");
            let media = resolve_media_in_roots(std::slice::from_ref(&root), bad, false)
                .expect_err("媒体：前导 ./ 技能路径必须拒绝");
            assert!(media.contains("非法文档路径"), "{bad}: {media}");
        }
        // 非技能路径的前导 ./ 不受影响（既有行为）。
        std::fs::create_dir_all(root.join("reports")).expect("建目录");
        std::fs::write(root.join("reports").join("plain.md"), "p").expect("写");
        assert!(super::resolve_workspace_doc_path(&root, "./reports/plain.md").is_ok());
    }

    #[test]
    fn dotdot_inside_package_name_is_a_normal_name_not_traversal() {
        let (_dir, home) = workspace();
        let root = storage_workspace_root(&home);
        // a..b 是合法技能包名（内部连续点）；它没有 reports/x.md，不得中断扫描
        // 而挡住后面的 beta 包唯一命中（codex R3 P2-02）。
        write_skill_report(&root, "a..b", "other/y.md", "z");
        write_skill_report(&root, "beta", "reports/x.md", "hit");
        let located = locate_in_roots(
            std::slice::from_ref(&root),
            "reports/x.md",
            true,
            &super::resolve_workspace_doc_path,
        )
        .expect("a..b 包名不应挡住 beta 的唯一命中");
        assert_eq!(located.rel, "skills/beta/reports/x.md");
        // 独立的 .. 段仍按穿越拒绝。
        let err = super::resolve_workspace_doc_path(&root, "skills/beta/../beta/reports/x.md")
            .expect_err(".. 段必须拒绝");
        assert!(err.to_string().contains("非法文档路径"), "{err}");
    }
}
