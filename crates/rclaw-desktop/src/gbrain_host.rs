//! 桌面（Windows）进程内 gbrain：与 APK 同语义。
//!
//! 配置了 `[mcp.servers.gbrain]` 且 `enabled` / `auto_start` 时，用 `rclaw-gbrain`
//! 内嵌引擎直连（不 spawn 外部进程），并把该条目从 MCP 表摘除，避免通用 MCP
//! 装配再 spawn 同名 server；未配置 / 停用时清理本轮注入的 GBRAIN_*（还原父进程
//! 原值——同进程重装配不留残值，也不动用户自己设置的环境）。
//!
//! 与 APK 的两点差异（有意为之）：
//! - **远程 HTTP gbrain 不接管**：显式 `transport = "http"` 或仅 `url` 的条目交还
//!   通用 MCP（v2.8.49 之前桌面就是这条路径，属于既有配置兼容）。
//! - **失败只跳过，不阻断启动**：APK 打开失败会终止装配（向导显示错误）；桌面把
//!   gbrain 当可选增强——恢复环境、记录 error 日志后继续启动聊天与其它 MCP。
//!
//! `GBRAIN_*` 按进程环境注入是内嵌引擎的读取方式（与 APK 相同）。为避免密钥
//! 随子进程扩散，注入的同时把它们登记进 `rclaw_tools::env_guard`：stdio MCP /
//! shell / 技能脚本 / 工作流 / 浏览器 / 自更新等外部命令默认拿不到（server 或
//! 脚本显式声明的 env 在剔除之后应用，仍然生效）。
//!
//! 路径归一化：`GBRAIN_DIR` 缺省 `<home>/gbrain`，四个子路径（db / kb / artifacts
//! / log）缺省由它派生；相对路径按父目录解析，空值、含 `..` 或盘符/根相对路径
//! 回退缺省。与安卓不同，桌面允许绝对路径指向任意用户目录（没有私有沙箱约束）。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rclaw_gbrain::{GBrainConfig, GBrainTools};

/// 进程级 GBRAIN_* 原值（首次设置前记录；每次替换先还原，保证可重复装配）。
static ENV_ORIGINALS: OnceLock<Mutex<HashMap<String, Option<std::ffi::OsString>>>> =
    OnceLock::new();

/// 进程级 gbrain 句柄槽：`GBrainTools` 的 `Drop` 会关闭引擎，而注册出去的工具共享
/// 同一个 `Arc<Mutex<EmbeddedGBrain>>`——局部变量在装配结束时丢弃会让工具立刻失效。
/// 槽里的 `Arc` 保证进程存活期内一直有效；装配失败时 [`release`] 负责丢弃并按新
/// 配置重开。
static HANDLE: OnceLock<Mutex<Option<Arc<EmbeddedGbrain>>>> = OnceLock::new();

fn handle_slot() -> &'static Mutex<Option<Arc<EmbeddedGbrain>>> {
    HANDLE.get_or_init(|| Mutex::new(None))
}

/// 桌面装配结果：内嵌 gbrain 句柄 + 每次调用的超时。
pub struct EmbeddedGbrain {
    pub tools: GBrainTools,
    pub call_timeout: Option<Duration>,
}

/// 释放内嵌 gbrain：丢弃进程级句柄（引擎随最后一个 `Arc` 关闭），并清掉本轮
/// 注入的 GBRAIN_* 环境变量——装配失败后不在进程里留下凭据。
///
/// 调用方应先丢弃自己持有的 `Arc`（见 `agent.rs` 装配失败路径），否则槽里的
/// `Arc` 只是少了一个引用，引擎仍活而环境已被清空。
pub fn release() {
    // 锁中毒（持锁线程 panic）也要能清理：取回内部值继续。
    let mut slot = handle_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let taken = slot.take();
    drop(slot);
    // 引擎 Drop（GBrainTools::shutdown 会等 worker 收尾）在槽锁之外执行，
    // 避免慢关闭延长/自锁。
    drop(taken);
    clear_env_logged();
}

/// 清理本轮注入的 GBRAIN_*（恢复原值）；失败只记日志——清理路径不阻断调用方。
fn clear_env_logged() {
    if let Err(error) = replace_env(&HashMap::new()) {
        tracing::error!(%error, "清理 gbrain 环境变量失败（可能残留凭据）");
    }
}

/// 按配置准备进程内 gbrain；返回 None 表示未配置 / 未启用 / 远程 HTTP / 打开失败。
///
/// 内嵌形态的 `gbrain` 条目无论启停都会从 `cfg.mcp.servers` 摘除——否则通用 MCP
/// 装配会因该条目缺少 `command` / `url` 而校验失败（APK 同样始终摘除）。
pub fn prepare(
    cfg: &mut rclaw_cli::config::Config,
    home: &Path,
    workspace_dir: &Path,
) -> Result<Option<Arc<EmbeddedGbrain>>, String> {
    let Some(server) = cfg.mcp.servers.get("gbrain").cloned() else {
        release();
        return Ok(None);
    };
    // 远程 HTTP gbrain：交还通用 MCP 管理（既有配置兼容），不做内嵌。
    if is_http(&server) {
        release();
        return Ok(None);
    }
    // 内嵌形态：无论启停都先摘除条目，避免通用 MCP 校验失败。
    cfg.mcp.servers.remove("gbrain");

    let auto_start = server.auto_start.unwrap_or(cfg.mcp.auto_start);
    if !server.enabled || !auto_start {
        release();
        return Ok(None);
    }
    if server.command.is_some() || !server.args.is_empty() || server.cwd.is_some() {
        tracing::info!("桌面使用进程内 gbrain 模块；忽略 MCP command/args/cwd，不启动子进程");
    }

    let call_timeout = Some(Duration::from_secs(
        server
            .call_timeout_secs
            .unwrap_or(cfg.mcp.call_timeout_secs)
            .max(1),
    ));

    // 句柄锁同时串行化「打开引擎」：并发装配不会开出两个引擎；已打开则复用
    // （gbrain 配置改动需重启进程生效）。
    let slot = handle_slot();
    let mut guard = slot.lock().map_err(|_| "gbrain 句柄锁已中毒".to_string())?;
    if let Some(existing) = guard.as_ref() {
        return Ok(Some(existing.clone()));
    }

    let mut env = server.env;
    normalize_paths(home, &mut env);
    // 先整体校验再写入：NUL 非法值不能留下半套环境变量。
    if let Some(key) = env
        .iter()
        .find(|(key, value)| is_gbrain_env_name(key) && value.contains('\0'))
        .map(|(key, _)| key.clone())
    {
        return Err(format!("gbrain 环境变量 {key} 包含 NUL 字符"));
    }
    replace_env(&env)?;

    let opened = (|| -> Result<GBrainTools, String> {
        let gbrain_config =
            GBrainConfig::load().map_err(|error| format!("加载内嵌 gbrain 配置失败: {error}"))?;
        let database_path = gbrain_config
            .database_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("gbrain").join("brain.db"));
        GBrainTools::open(database_path, workspace_dir, gbrain_config)
            .map_err(|error| format!("打开内嵌 gbrain 失败: {error}"))
    })();

    match opened {
        Ok(tools) => {
            tools.register_sync_root(home);
            let handle = Arc::new(EmbeddedGbrain {
                tools,
                call_timeout,
            });
            *guard = Some(handle.clone());
            Ok(Some(handle))
        }
        Err(error) => {
            // 恢复原环境后跳过：桌面不因可选知识库配置错误阻断聊天与其它 MCP。
            clear_env_logged();
            tracing::error!(error = %error, "桌面内嵌 gbrain 准备失败，已跳过（其它功能不受影响）");
            Ok(None)
        }
    }
}

/// 显式 `transport` 优先；缺省按字段推断（仅 `url` → http，仅 `command` → stdio）。
fn is_http(server: &rclaw_tools::mcp::McpServerDef) -> bool {
    match server.transport {
        Some(rclaw_tools::mcp::TransportKind::Http) => true,
        Some(rclaw_tools::mcp::TransportKind::Stdio) => false,
        None => server.url.is_some() && server.command.is_none(),
    }
}

/// 归一化 `[mcp.servers.gbrain.env]` 里的路径键（就地改写）。
fn normalize_paths(home: &Path, env: &mut HashMap<String, String>) {
    let default_dir = home.join("gbrain");
    let gbrain_dir = env
        .get("GBRAIN_DIR")
        .map(|path| resolve_under(home, path, &default_dir))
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
            .map(|configured| resolve_under(&gbrain_dir, configured, &fallback))
            .unwrap_or(fallback);
        env.insert(key.into(), path.to_string_lossy().into_owned());
    }
}

/// 完全绝对路径原样放行（桌面无私有目录约束）；普通相对路径按 `base` 拼接；
/// 空值、含 `..`、盘符相对（`D:foo`）与根相对（`\foo`）一律回退缺省值。
fn resolve_under(base: &Path, configured: &str, fallback: &Path) -> PathBuf {
    let configured = configured.trim();
    if configured.is_empty() {
        return fallback.to_path_buf();
    }
    let path = Path::new(configured);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return fallback.to_path_buf();
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    // 盘符相对（`D:foo`）会替换整个基准路径、根相对（`\foo`）会从当前盘根解析，
    // 都不是「相对 base」的语义——回退缺省。
    if path.has_root()
        || path
            .components()
            .next()
            .is_some_and(|component| matches!(component, Component::Prefix(_)))
    {
        return fallback.to_path_buf();
    }
    base.join(path)
}

/// 进程级替换 GBRAIN_* 环境变量：先还原上一轮记录的原值，再写入本次配置。
/// 空表 = 清理（未配置 gbrain 时调用）。引擎的存活期都从进程环境读取，变量必须
/// 常驻进程，因此不提供撤销守卫。
fn replace_env(values: &HashMap<String, String>) -> Result<(), String> {
    // 与子进程「scrub → spawn」互斥：注入期间不会有子进程拿到半新半旧的环境。
    let _env_guard = rclaw_tools::env_guard::env_write_guard();
    let mut originals = ENV_ORIGINALS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| "gbrain 环境变量状态锁已中毒".to_string())?;

    for (key, original) in originals.drain() {
        match original {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    // 先算出本轮要注入的键并登记到子进程 denylist，再写进程环境——避免「已写入
    // 但尚未登记」的窗口里并发 spawn 的子进程继承明文。
    let applied: Vec<String> = values
        .keys()
        .filter(|key| is_gbrain_env_name(key))
        .cloned()
        .collect();
    rclaw_tools::env_guard::set_child_env_denylist(applied.clone());

    for (key, value) in values {
        if !is_gbrain_env_name(key) {
            tracing::warn!(name = %key, "内嵌 gbrain 已忽略非 GBRAIN_* 环境变量");
            continue;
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

#[cfg(test)]
mod tests {
    use super::{is_http, normalize_paths, resolve_under};
    use rclaw_tools::mcp::{McpServerDef, TransportKind};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    #[test]
    fn defaults_derive_from_home_gbrain_dir() {
        let home = Path::new("C:/Users/u/.rclaw");
        let mut env = HashMap::new();
        normalize_paths(home, &mut env);
        let dir = home.join("gbrain");
        assert_eq!(env["GBRAIN_DIR"], dir.to_string_lossy());
        assert_eq!(
            env["GBRAIN_DB_PATH"],
            dir.join("brain.db").to_string_lossy()
        );
        assert_eq!(
            env["GBRAIN_KB_STORAGE_DIR"],
            dir.join("kb").to_string_lossy()
        );
        assert_eq!(
            env["GBRAIN_ARTIFACT_STORAGE_DIR"],
            dir.join("artifacts").to_string_lossy()
        );
        assert_eq!(
            env["GBRAIN_LOG_FILE_PATH"],
            dir.join("logs/gbrain.log").to_string_lossy()
        );
    }

    #[test]
    fn relative_paths_resolve_under_base_and_parent_dir_falls_back() {
        let base = Path::new("C:/data/gbrain");
        let fallback = PathBuf::from("C:/data/gbrain/brain.db");
        assert_eq!(
            resolve_under(base, "custom.db", &fallback),
            base.join("custom.db")
        );
        assert_eq!(resolve_under(base, "  ", &fallback), fallback);
        assert_eq!(resolve_under(base, "../escape.db", &fallback), fallback);
        // 盘符相对 / 根相对：不是「相对 base」的语义，回退缺省。
        assert_eq!(resolve_under(base, "D:brain.db", &fallback), fallback);
        assert_eq!(resolve_under(base, "\\brain.db", &fallback), fallback);
        // 完全绝对路径放行（桌面允许用户自定义目录）。
        let absolute = "D:/gbrain/brain.db";
        assert_eq!(
            resolve_under(base, absolute, &fallback),
            PathBuf::from(absolute)
        );
    }

    #[test]
    fn configured_dir_changes_child_defaults() {
        let home = Path::new("C:/Users/u/.rclaw");
        let mut env = HashMap::new();
        env.insert("GBRAIN_DIR".into(), "D:/gbrain-data".into());
        normalize_paths(home, &mut env);
        let dir = PathBuf::from("D:/gbrain-data");
        assert_eq!(env["GBRAIN_DIR"], dir.to_string_lossy());
        assert_eq!(
            env["GBRAIN_DB_PATH"],
            dir.join("brain.db").to_string_lossy()
        );
    }

    #[test]
    fn replace_env_registers_denylist_and_release_clears() {
        use super::{release, replace_env};
        let mut env = HashMap::new();
        env.insert("GBRAIN_TEST_KEY".into(), "v".into());
        replace_env(&env).expect("replace env");
        assert_eq!(std::env::var("GBRAIN_TEST_KEY").ok().as_deref(), Some("v"));
        assert!(
            rclaw_tools::env_guard::child_env_denylist().contains(&"GBRAIN_TEST_KEY".to_string())
        );

        release();
        assert!(std::env::var("GBRAIN_TEST_KEY").is_err());
        assert!(rclaw_tools::env_guard::child_env_denylist().is_empty());
    }

    #[test]
    fn http_gbrain_entries_are_left_for_the_generic_mcp() {
        let by_url = McpServerDef {
            url: Some("https://example.com/mcp".into()),
            ..McpServerDef::default()
        };
        assert!(is_http(&by_url));
        let explicit = McpServerDef {
            transport: Some(TransportKind::Http),
            url: Some("https://example.com/mcp".into()),
            ..McpServerDef::default()
        };
        assert!(is_http(&explicit));
        let stdio = McpServerDef {
            command: Some("gbrain-mcp".into()),
            ..McpServerDef::default()
        };
        assert!(!is_http(&stdio));
        let embedded_shape = McpServerDef::default();
        assert!(!is_http(&embedded_shape));
        let explicit_stdio = McpServerDef {
            transport: Some(TransportKind::Stdio),
            url: Some("https://example.com/mcp".into()),
            ..McpServerDef::default()
        };
        assert!(!is_http(&explicit_stdio));
    }
}
