//! 核心组件装配：config → provider → 工具注册表 → AgentOptions → cron → slash。
//!
//! 从 `main.rs` 抽出（原 4-6.6 段），供两个二进制共用：
//! - `rclaw-cli`：console / weixin / napcat 通道 + dispatcher；
//! - `rclaw-desktop`：Tauri 桌面壳（desktop 虚拟通道 + Web 事件桥）。
//!
//! 通道接线与进程生命周期在两个二进制里各自保留——它们的通道集合、日志初始化
//! 时机与常驻方式不同；共享的是「与通道无关」的核心组件。

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result};

use rclaw_core::RuntimeChannelInfo;
use rclaw_llm::{Provider, SwappableProvider};
use rclaw_runtime::{
    AgentCancelTool, AgentOptions, AgentResumeTool, AgentStatusTool, AgentToolRuntime,
    AgentWaitTool, BotRegistry, ClaudeAgentTool, MessageAgentTool, PlanRunTool, SendMessageTool,
    SlashRegistry, TaskCreateTool, TaskGetTool, TaskListTool, TaskUpdateTool, TeamCreateTool,
    TeamDeleteTool,
};
use rclaw_store::fs::Layout;
use rclaw_store::memory::MemoryStore;
use rclaw_store::session::SessionStore;
use rclaw_tools::{
    CronController, DeepSeekBackend, DoubaoBackend, FailedQuotaTarget, MemoryTool,
    ProviderQuotaTool, ProviderSearchTool, QuotaTarget, ReaderBackend, SearchBackend,
    SessionSearchTool, SkillListTool, SkillManageTool, SkillUsageStore, TavilyClient,
    TavilyExtract, ToolRegistry, WebSearch, WebSearchControl, WxbotChatHistoryTool,
    WxbotChatListTool, WxbotMessageSearchTool, ZhipuBackend,
};

use crate::config::Config;

/// 同根不变量判定：宿主上报的 `RuntimeChannelInfo.media_dir`（Some 时）必须与
/// bootstrap 从 layout.base 派生的媒体目录字符串一致。None（未启用媒体）放行。
/// 抽成独立函数让单测可覆盖（debug_assert 在 release 编译掉）。
fn media_dir_consistent(channel_media_dir: Option<&str>, derived_media_dir: &str) -> bool {
    match channel_media_dir {
        None => true,
        Some(m) => m == derived_media_dir,
    }
}

/// 存储布局准备：建目录 + 安装技能仓库 Manifest。
///
/// 必须先于日志初始化（日志默认写入 `agent/logs`）。CLI 与桌面版共用。
pub fn prepare_storage(cfg: &Config) -> Result<Layout> {
    // Windows：迁移事务提交前再复核一次停旧条件（发现新拉起的旧 worker 即回滚）。
    #[cfg(windows)]
    {
        let guard: rclaw_store::db::MigrationPreCommitGuard =
            std::sync::Arc::new(no_foreign_rclaw_processes);
        rclaw_store::db::set_migration_pre_commit_guard(Some(guard));
    }
    let layout = Layout::new(&cfg.agent.base_dir);
    // 先登记真实根（桌面面板可能与装配并行读取）。
    let canonical_base =
        std::fs::canonicalize(&layout.base).unwrap_or_else(|_| layout.base.clone());
    let _ = RUNTIME_BASE.set(canonical_base);
    rclaw_store::fs::init_layout(&layout)
        .with_context(|| format!("初始化存储布局失败: {}", layout.base.display()))?;
    // C2（§4.2/§8.15）：进程级清扫锁。必须在任何重投/清扫之前取得并持有到进程退出；
    // 取不到 = 同数据目录还有活着的 worker（或本进程的另一个装配点已持有），
    // 直接挡住新 worker，保持待领票/运行行/预览/授权原状。
    hold_cleanup_lock(&layout)?;
    publish_migration_result(&layout)?;
    SkillUsageStore::new(layout.skills_dir.clone())
        .install_repository_manifest()
        .map_err(anyhow::Error::msg)?;
    // SOUL 人格库：物化内置人格 + 播种默认人格。失败不阻断启动（人格缺失只会
    // 让 system prompt 少一段，比启动失败轻）；但必须留日志便于排查。
    match rclaw_store::soul::prepare_souls(&layout) {
        Ok(report) => {
            if !report.written.is_empty() || report.seeded_default || !report.preserved.is_empty() {
                tracing::info!(
                    written = ?report.written,
                    preserved_user_edited = ?report.preserved,
                    seeded_default = report.seeded_default,
                    "SOUL 人格库已就绪"
                );
            }
        }
        Err(error) => tracing::warn!("SOUL 人格库准备失败（继续启动）: {error}"),
    }
    if let Err(error) = rclaw_store::BotStore::new(&layout.base).seed_berkshire_bots() {
        tracing::warn!("AI Berkshire 内置 bot 安装失败（继续启动）: {error}");
    }
    Ok(layout)
}

/// 进程级清扫锁（§8.15）：`state.sqlite.lock` 与数据库同目录，随进程存活；
/// 同一进程的第二次装配（APK 服务先装配、GUI 再装配）复用已持有的锁。
/// 缓存同时记住规范化数据目录（R17 P1-08）：同一进程里装配第二个数据目录时
/// 不能复用「给另一个目录的锁」（那等于两个目录都没锁）。
static CLEANUP_LOCK: OnceLock<(PathBuf, rclaw_store::ConfigFileLock)> = OnceLock::new();

/// 进程级真实数据根（`prepare_storage` 时登记规范化路径）。桌面面板在 GUI 尚未
/// 采用共享 runtime（`AppState.layout()` 为空）时，也要按实际 base 判保留对象
///（R21 P1-06：自定义子根不能被当成普通目录删/改）。
static RUNTIME_BASE: OnceLock<PathBuf> = OnceLock::new();

pub fn runtime_base_hint() -> Option<PathBuf> {
    RUNTIME_BASE.get().cloned()
}

fn hold_cleanup_lock(layout: &Layout) -> Result<()> {
    let base = std::fs::canonicalize(&layout.base).unwrap_or_else(|_| layout.base.clone());
    if let Some((held, _)) = CLEANUP_LOCK.get() {
        if held == &base {
            return Ok(());
        }
        anyhow::bail!(
            "同一进程尝试装配两个不同的数据目录（已持有 {}，本次 {}）；已阻止本次启动",
            held.display(),
            base.display()
        );
    }
    let lock = rclaw_store::ConfigFileLock::acquire_regular(&layout.base.join("state.sqlite"))
        .with_context(|| {
            format!(
                "另一个 RClaw 进程正在使用数据目录 {}（或旧版本尚未退出）。已阻止本次启动；\
                 请先关闭旧进程后重试（待领票/运行状态保持不变）",
                layout.base.display()
            )
        })?;
    // set 失败 = 另一线程并发拿到了锁：丢弃自己这份（释放句柄），以已持有的为准；
    // 但两个线程/装配点必须指向同一个数据目录，否则 fail closed。
    match CLEANUP_LOCK.set((base.clone(), lock)) {
        Ok(()) => Ok(()),
        Err(_) => {
            let Some((held, _)) = CLEANUP_LOCK.get() else {
                return Err(anyhow::anyhow!(
                    "清扫锁缓存状态异常；已阻止本次启动以保护待领票与运行状态"
                ));
            };
            if held == &base {
                Ok(())
            } else {
                anyhow::bail!(
                    "同一进程尝试装配两个不同的数据目录（已持有 {}，本次 {}）；已阻止本次启动",
                    held.display(),
                    base.display()
                )
            }
        }
    }
}

/// 迁移结果文件格式版本（格式 2 起必填 `schema_version`/`state`/`base_dir`）。
const MIGRATION_MARKER_FORMAT: i64 = 2;

/// 已知的历史发布 schema：v2.8.53 起的正式发布版依次携带 v5–v16（v2.8.73 是
/// v16）。旧二进制打开更高 schema 的库会明确拒绝（`supported_schema_version`），
/// 迁移本身在 `BEGIN IMMEDIATE` 内完成且迁移前已用 `VACUUM INTO` 落
/// `<db>.bak-v<old>` 快照，因此「已知历史 schema + 本进程持有清扫锁」就是从旧
/// 安装直接升级的交接证明（R17 P0-02），不需要用户设置任何环境变量。
/// 新增 schema 迁移时必须把上一个发布版的版本号追加进来，否则手动升级会在
/// 开库前的迁移见证门被拒（2026-12-16 codex r1 P0）。
const KNOWN_RELEASED_SCHEMAS: &[i64] = &[5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];

/// 已解析的迁移 marker（仅新格式或可核的旧形态）。
struct MarkerState {
    schema_version: i64,
    state: String,
}

/// 更新/首次迁移的原子结果（§8.15）。发布条件：清扫锁已由本进程持有、布局初始化
/// 成功。旧二进制不参与该锁，其退出由平台更新器（Windows 覆盖安装 / APK 包替换）
/// 保证——本文件不能也不应替安装器伪造该证明。
fn publish_migration_result(layout: &Layout) -> Result<()> {
    let marker = layout.base.join("state.migration.json");
    let state_db = layout.base.join("state.sqlite");
    let canonical = canonical_base(layout);
    let db_version = rclaw_store::db::read_schema_version(&state_db)
        .with_context(|| format!("读取 state.sqlite schema 版本失败: {}", state_db.display()))?;
    let permit = match std::fs::read(&marker) {
        Ok(raw) => {
            let value: serde_json::Value = serde_json::from_slice(&raw).map_err(|error| {
                anyhow::anyhow!(
                    "迁移结果文件损坏（{}）：{error}；已阻止启动以保护现有会话与待领票",
                    marker.display()
                )
            })?;
            match parse_migration_marker(&value, &canonical, &marker)? {
                Some(existing) => {
                    if existing.state == "migrated"
                        && existing.schema_version == rclaw_store::db::SCHEMA_VERSION
                    {
                        // 已完成的权威结果：不再改回 prepared（R17 P1-09）。
                        if db_version != Some(rclaw_store::db::SCHEMA_VERSION) {
                            anyhow::bail!(
                                "迁移结果声称 schema v{} 已完成，但 state.sqlite 实际是 {}；\
                                 已阻止启动（数据目录可能被替换或回滚）",
                                rclaw_store::db::SCHEMA_VERSION,
                                db_version.map_or_else(
                                    || "缺失".to_string(),
                                    |version| format!("v{version}")
                                )
                            );
                        }
                        return Ok(());
                    }
                    if existing.state == "prepared" {
                        // 上一次首次迁移中断：清扫锁与事务化迁移都还在，继续即可；
                        // 但必须核对「这次要迁的库还是当初许可的那一个」：
                        // - 目标版本必须是当前版本（旧目标的 prepared 不再沿用）；
                        // - `db_version_before` 必须存在且类型正确：整数要求库版本
                        //   相等，显式 null 表示当时还没有库，只允许库缺失或可证实
                        //   的空 v0；缺失/类型错误一律拒绝（R21 P1-09）；
                        // - APK 代际 / 库身份严格解析后才允许按已提交恢复。
                        let recorded = match value.get("db_version_before") {
                            None => {
                                anyhow::bail!(
                                    "prepared 迁移结果缺少 db_version_before（{}）；请重新取得迁移见证",
                                    marker.display()
                                );
                            }
                            Some(serde_json::Value::Null) => None,
                            Some(value) => Some(value.as_i64().ok_or_else(|| {
                                anyhow::anyhow!("prepared 迁移结果的 db_version_before 类型不合法")
                            })?),
                        };
                        let db_ok = match recorded {
                            Some(recorded) => db_version == Some(recorded),
                            // 显式 null = 当时还没有库：允许仍是缺失，也允许初始化
                            // 事务中断留下的**可证实空** v0（R20/R21 P1-09）。
                            None => match db_version {
                                None => true,
                                Some(0) => rclaw_store::db::schema_zero_is_empty(&state_db)
                                    .with_context(|| {
                                        format!(
                                            "读取 state.sqlite 空库状态失败: {}",
                                            state_db.display()
                                        )
                                    })?,
                                Some(version) => version == rclaw_store::db::SCHEMA_VERSION,
                            },
                        };
                        // APK 安装代际严格解析（R20 P1-09）：缺失/null 视为 None，
                        // 类型错误直接拒绝；与本次见证完整比较（不是「记录过才
                        // 检查」）。非 Android 两侧都是 None。
                        let recorded_apk = match value.get("apk_install_generation") {
                            None | Some(serde_json::Value::Null) => None,
                            Some(recorded) => Some(recorded.as_i64().ok_or_else(|| {
                                anyhow::anyhow!(
                                    "prepared 迁移结果的 apk_install_generation 类型不合法"
                                )
                            })?),
                        };
                        let apk_ok = android_apk_install_generation(layout) == recorded_apk;
                        // 初始库身份（卷/文件索引或 dev/ino）：同版本但被换掉的
                        // 库不能沿用旧许可（R19 P1-09）。缺失/null 只与「现在仍
                        // 没有库」匹配；查询失败按启动失败处理，不能当成缺库。
                        let recorded_identity = match value.get("db_identity") {
                            None | Some(serde_json::Value::Null) => None,
                            Some(recorded) => Some(
                                recorded
                                    .as_str()
                                    .ok_or_else(|| {
                                        anyhow::anyhow!(
                                            "prepared 迁移结果的 db_identity 类型不合法"
                                        )
                                    })?
                                    .to_string(),
                            ),
                        };
                        let current_identity = db_file_identity(&state_db).with_context(|| {
                            format!("读取 state.sqlite 库身份失败: {}", state_db.display())
                        })?;
                        let identity_ok =
                            match (recorded_identity.as_deref(), current_identity.as_deref()) {
                                (Some(recorded), Some(current)) => recorded == current,
                                (None, None) => true,
                                _ => false,
                            };
                        if existing.schema_version == rclaw_store::db::SCHEMA_VERSION
                            && db_version == Some(rclaw_store::db::SCHEMA_VERSION)
                        {
                            // 「目标版本=当前、库已是当前」既可能是迁移提交后
                            // finalize 前中断，也可能是库被换成了另一个当前 schema
                            // 的库。只有**原计划绑定的库身份仍与当前一致**才能证明
                            // 原计划确实提交过（迁移不换文件，R21 P1-09）；
                            // 证明不了就只按「当前 schema 普通启动」重新记录独立
                            // 结果（already-current），不沿用原许可写 migrated。
                            // 原计划的库身份与 APK 代际都要与当前一致：身份证明
                            // 同一文件对象，APK 代际证明期间没有重装（R23 P1-09）。
                            let committed_proof = matches!(
                                (recorded_identity.as_deref(), current_identity.as_deref()),
                                (Some(recorded), Some(current)) if recorded == current
                            ) && apk_ok;
                            if committed_proof {
                                finalize_migration_result(layout)?;
                                return Ok(());
                            }
                            require_first_migration_witness(layout, db_version, &canonical)?
                        } else if existing.schema_version != rclaw_store::db::SCHEMA_VERSION
                            || !db_ok
                            || !apk_ok
                            || !identity_ok
                        {
                            require_first_migration_witness(layout, db_version, &canonical)?
                        } else {
                            // R21/R22 P0-01：有效 prepared 续迁同样要求**本次**升级
                            // 交接。手工拉起（没有自更新脚本的 kill 抑制）时，仅有
                            // 时间点扫描不足以证明清场；缺失/过期一律在开库前拒绝，
                            // 保持 prepared 原状（人工许可环境变量仍可显式放行）。
                            // Windows 升级交接只约束「确实需要迁移的旧库」：
                            // APK 由系统包替换保证旧进程退出，全新安装（库还没建）
                            // 也不需要停旧门（R23 P1 回归）。
                            let needs_upgrade_handoff =
                                cfg!(windows) && (db_version.is_some() || state_db.exists());
                            if needs_upgrade_handoff {
                                let handoff = update_handoff_ok(&canonical);
                                let manual =
                                    std::env::var("RCLAW_ALLOW_FIRST_MIGRATION").ok().as_deref()
                                        == Some("1");
                                if !handoff && !manual {
                                    anyhow::bail!(
                                        "prepared 迁移续跑需要本次升级交接（{} 缺失/过期）；请用自更新流程重启，或确认旧进程已全部退出后设置 RCLAW_ALLOW_FIRST_MIGRATION=1 再启动；本次已在开库前停止，待领票与运行状态保持不变",
                                        migration_handoff_path(&canonical).display()
                                    );
                                }
                            }
                            // R20 P0-01：prepared 续跑同样不能绕过停旧检查——
                            // 旧版独立 CLI/服务不参与清扫锁，可能在 prepared 落盘
                            // 后重启并重新打开旧库。
                            ensure_no_foreign_worker(db_version)?;
                            // 沿用原许可来源便于审计。
                            value
                                .get("permit")
                                .and_then(|value| value.as_str())
                                .unwrap_or("resume")
                                .to_string()
                        }
                    } else {
                        // 低版本、绑定目录可核的旧结果：必须重新取得一次交接证明。
                        require_first_migration_witness(layout, db_version, &canonical)?
                    }
                }
                None => {
                    // 旧格式 marker 不为一次真实迁移背书（R17 P1-09）。
                    require_first_migration_witness(layout, db_version, &canonical)?
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if state_db.exists() {
                require_first_migration_witness(layout, db_version, &canonical)?
            } else {
                // 空目录 = 全新安装。
                "fresh".to_string()
            }
        }
        Err(error) => {
            return Err(anyhow::Error::from(error)
                .context(format!("读取迁移结果失败: {}", marker.display())))
        }
    };
    // `prepared` = 门禁已通过、等待 DB 打开；`migrated` 由打开成功后发布。
    let apk_generation = android_apk_install_generation(layout);
    let db_identity = db_file_identity(&state_db)
        .with_context(|| format!("读取 state.sqlite 库身份失败: {}", state_db.display()))?;
    write_migration_marker(
        &marker,
        &canonical,
        "prepared",
        Some(&permit),
        db_version,
        apk_generation,
        db_identity.as_deref(),
    )
    .with_context(|| format!("写入迁移结果失败: {}", marker.display()))
}

/// 解析 marker：格式 2 严格校验必填字段；旧形态只在可核对时接受，缺字段不默认成
/// `migrated`（R17 P1-09）。`Ok(None)` = 旧形态且未绑定目录，需要重新取得见证。
fn parse_migration_marker(
    value: &serde_json::Value,
    canonical: &str,
    marker: &std::path::Path,
) -> Result<Option<MarkerState>> {
    let format = value.get("format").and_then(|value| value.as_i64());
    let version = value.get("schema_version").and_then(|value| value.as_i64());
    let state = value.get("state").and_then(|value| value.as_str());
    let bound = value.get("base_dir").and_then(|value| value.as_str());
    if value.get("format").is_some() && format.is_none() {
        anyhow::bail!("迁移结果 format 类型不合法；已阻止启动");
    }
    match format {
        Some(format) if format == MIGRATION_MARKER_FORMAT => {
            let version = version.ok_or_else(|| {
                anyhow::anyhow!(
                    "迁移结果缺少 schema_version（{}）；已阻止启动",
                    marker.display()
                )
            })?;
            let state = state.ok_or_else(|| {
                anyhow::anyhow!("迁移结果缺少 state（{}）；已阻止启动", marker.display())
            })?;
            let bound = bound.ok_or_else(|| {
                anyhow::anyhow!("迁移结果缺少 base_dir（{}）；已阻止启动", marker.display())
            })?;
            if !matches!(state, "prepared" | "migrated") {
                anyhow::bail!("迁移结果状态未知（{state}）；已阻止启动");
            }
            if bound != canonical {
                anyhow::bail!(
                    "迁移结果绑定的数据目录是 {bound}，与当前 {canonical} 不一致；已阻止启动"
                );
            }
            if version > rclaw_store::db::SCHEMA_VERSION {
                anyhow::bail!(
                    "数据目录已迁移到 schema v{version}，高于本程序支持的 v{}；请升级 RClaw",
                    rclaw_store::db::SCHEMA_VERSION
                );
            }
            Ok(Some(MarkerState {
                schema_version: version,
                state: state.to_string(),
            }))
        }
        Some(format) => anyhow::bail!(
            "迁移结果格式 v{format} 未知（本程序支持 v{MIGRATION_MARKER_FORMAT}）；已阻止启动"
        ),
        None => {
            // 兼容期只认**可核的旧形态**：字段存在但类型不符一律拒绝；未绑定
            // 目录的旧 marker 返回 None，让人重新取证（R18 P1-09）。
            if value.get("schema_version").is_some() && version.is_none() {
                anyhow::bail!("迁移结果 schema_version 类型不合法；已阻止启动");
            }
            if value.get("state").is_some() && state.is_none() {
                anyhow::bail!("迁移结果 state 类型不合法；已阻止启动");
            }
            if value.get("base_dir").is_some() && bound.is_none() {
                anyhow::bail!("迁移结果 base_dir 类型不合法；已阻止启动");
            }
            let Some(version) = version else {
                return Ok(None);
            };
            if version > rclaw_store::db::SCHEMA_VERSION {
                anyhow::bail!(
                    "数据目录已迁移到 schema v{version}，高于本程序支持的 v{}；请升级 RClaw",
                    rclaw_store::db::SCHEMA_VERSION
                );
            }
            let state = match state {
                Some(state) if matches!(state, "prepared" | "migrated") => state.to_string(),
                Some(state) => anyhow::bail!("迁移结果状态未知（{state}）；已阻止启动"),
                None => "migrated".to_string(),
            };
            match bound {
                Some(bound) if bound != canonical => anyhow::bail!(
                    "迁移结果绑定的数据目录是 {bound}，与当前 {canonical} 不一致；已阻止启动"
                ),
                Some(_) => Ok(Some(MarkerState {
                    schema_version: version,
                    state,
                })),
                None => Ok(None),
            }
        }
    }
}

/// 写入 marker（格式 2）。失败由调用方当成启动失败处理。
fn write_migration_marker(
    marker: &std::path::Path,
    canonical: &str,
    state: &str,
    permit: Option<&str>,
    db_version: Option<i64>,
    apk_generation: Option<i64>,
    db_identity: Option<&str>,
) -> Result<()> {
    let body = serde_json::json!({
        "format": MIGRATION_MARKER_FORMAT,
        "schema_version": rclaw_store::db::SCHEMA_VERSION,
        "state": state,
        "base_dir": canonical,
        "permit": permit,
        "db_version_before": db_version,
        // 这次迁移绑定的 APK 安装代际（Android；其它平台/未取证为 null）。
        "apk_install_generation": apk_generation,
        // 迁移计划对应的初始库身份（同版本库被替换时防止沿用许可）。
        "db_identity": db_identity,
        "pid": std::process::id(),
        "ts": chrono::Utc::now().timestamp(),
    })
    .to_string();
    rclaw_store::fs::atomic_write(marker, body.as_bytes())
        .map_err(anyhow::Error::from)
        .with_context(|| format!("写入迁移结果失败: {}", marker.display()))
}

/// 数据目录的规范化路径（marker/见证的绑定值）。
fn canonical_base(layout: &Layout) -> String {
    std::fs::canonicalize(&layout.base)
        .unwrap_or_else(|_| layout.base.clone())
        .to_string_lossy()
        .into_owned()
}

/// DB 打开/迁移成功后发布真正的 `migrated` 结果（§8.15，R16 P1-09）：
/// `prepared` 只表示门禁通过，不能冒充「schema 已迁移完成」。调用方必须把失败
/// 当成启动失败——带着 prepared 继续跑会让下一次启动看起来像「首迁中断」，
/// 且重投清扫会在迁移结果未落盘时开始（R17 P1-09）。
fn finalize_migration_result(layout: &Layout) -> Result<()> {
    let marker = layout.base.join("state.migration.json");
    let canonical = canonical_base(layout);
    let mut permit: Option<String> = None;
    let mut db_version: Option<i64> = None;
    let mut apk_generation: Option<i64> = None;
    let mut db_identity: Option<String> = None;
    if let Ok(raw) = std::fs::read(&marker) {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&raw) {
            // 已完成且绑定的结果不再重写：每次启动都多一个可失败的写操作没有
            // 意义，反而把「已完成」变成新的失败点（R18 P1-09）。
            if value.get("format").and_then(|value| value.as_i64()) == Some(MIGRATION_MARKER_FORMAT)
                && value.get("state").and_then(|value| value.as_str()) == Some("migrated")
                && value.get("schema_version").and_then(|value| value.as_i64())
                    == Some(rclaw_store::db::SCHEMA_VERSION)
                && value.get("base_dir").and_then(|value| value.as_str())
                    == Some(canonical.as_str())
            {
                // 正常启动：清掉可能残留的升级交接（TTL 内的旧交接不再作证据）。
                consume_migration_handoff(layout);
                return Ok(());
            }
            permit = value
                .get("permit")
                .and_then(|value| value.as_str())
                .map(str::to_string);
            db_version = value
                .get("db_version_before")
                .and_then(|value| value.as_i64());
            apk_generation = value
                .get("apk_install_generation")
                .and_then(|value| value.as_i64());
            db_identity = value
                .get("db_identity")
                .and_then(|value| value.as_str())
                .map(str::to_string);
        }
    }
    write_migration_marker(
        &marker,
        &canonical,
        "migrated",
        permit.as_deref(),
        db_version,
        apk_generation,
        db_identity.as_deref(),
    )?;
    consume_migration_handoff(layout);
    Ok(())
}

/// 首次迁移（旧版数据目录、无权威 marker）的交接证明。返回许可来源写进 marker
/// 便于审计；都没有时 fail closed。
fn require_first_migration_witness(
    layout: &Layout,
    db_version: Option<i64>,
    canonical: &str,
) -> Result<String> {
    // 库已经是本版本的 schema：不需要真实迁移，重跑事务化迁移是幂等的（开发构建
    // 早期 marker 形态的兼容路径）。
    if db_version == Some(rclaw_store::db::SCHEMA_VERSION) {
        return Ok("already-current".to_string());
    }
    // v0 = 本程序创建了 SQLite 文件但初始化事务未提交（崩溃/断电）。没有用户
    // 数据，也没有任何历史版本会写出 v0；**只有可证实的空库**才按全新安装继续
    //（R21 P1-09：非空 v0 可能是错误初始化或伪造）。
    if db_version == Some(0) {
        let empty = rclaw_store::db::schema_zero_is_empty(&layout.base.join("state.sqlite"))
            .unwrap_or(false);
        if empty {
            return Ok("fresh-init".to_string());
        }
        anyhow::bail!(
            "state.sqlite 报告 schema v0 但并非空库（初始化未完成且已有内容）；\
             已阻止启动。请确认数据目录来源，或设置 RCLAW_ALLOW_FIRST_MIGRATION=1 后重试"
        );
    }
    // Windows：任何针对**已有库**的首迁许可（环境变量 / 见证文件 / 已知历史
    // schema）都必须先证明同安装族的旧 worker 已退出。裸环境许可只等桌面 PID，
    // 独立 CLI/服务可能仍持有连接（R18/R19 P0）。
    ensure_no_foreign_worker(db_version)?;
    // Android：系统同包替换会先杀掉旧进程（rollback 重装同样如此）。运行时核对
    // Kotlin 从 PackageManager 写下的安装代际文件（R17 P1-09），而不是仅凭编译
    // 目标放行。
    if cfg!(target_os = "android") && android_apk_witness_ok(layout) {
        return Ok("android-apk".to_string());
    }
    if std::env::var("RCLAW_ALLOW_FIRST_MIGRATION").ok().as_deref() == Some("1") {
        // 人工一次性许可：marker 本身就是消费记录（落盘后门禁不再看环境变量）。
        return Ok("env".to_string());
    }
    if migration_witness_file_ok(canonical) {
        return Ok("witness-file".to_string());
    }
    // 自更新交接（R21 P0-01）：升级流程在拉起自替换脚本前写入，绑定规范数据根与
    // 本次发布；TTL 内 + 本次停旧扫描通过才接受。旧 CLI/服务在迁移提交前的重启
    // 抑制由更新脚本的 kill 循环负责。
    if update_handoff_ok(canonical) {
        return Ok("update-handoff".to_string());
    }
    // 已知历史发布 schema：旧二进制在打开更高 schema 时拒绝继续，迁移在
    // BEGIN IMMEDIATE 内完成且迁移前已落 `<db>.bak-v<old>` 快照。旧二进制不参与
    // 新版清扫锁，所以还要**证明同安装族的旧进程都已退出**——旧更新器只等桌面
    // PID，独立 CLI/服务可能仍持有连接（R18 P0-02）。仅 Windows 桌面有这个交接；
    // Android 走包替换见证。
    if cfg!(windows)
        && matches!(db_version, Some(version) if KNOWN_RELEASED_SCHEMAS.contains(&version))
    {
        // 停旧检查已在函数入口对「已有库」统一做过。
        return Ok("legacy-released".to_string());
    }
    anyhow::bail!(
        "检测到已有的 RClaw 数据目录（{}，schema {}），但没有可核实的迁移见证。请先关闭所有 \
         RClaw/CLI 进程，由更新器写入 RCLAW_MIGRATION_WITNESS（JSON：{{\"base_dir\":\"…\",\
         \"target_version\":…}}，两项必填且需与当前目录和目标版本一致），或确认已全部退出后设置 \
         RCLAW_ALLOW_FIRST_MIGRATION=1 再启动。本次启动已在打开数据库之前停止，\
         待领票与运行状态保持不变。",
        layout.base.display(),
        db_version.map_or_else(|| "未知".to_string(), |version| format!("v{version}"))
    )
}

/// 自更新交接文件名（与桌面自更新脚本一致）。
const MIGRATION_HANDOFF_NAME: &str = "state.migration.handoff.json";
/// 交接有效期：升级结束后长时间保留的旧交接不再算证据。
const MIGRATION_HANDOFF_TTL_MS: i64 = 15 * 60 * 1000;

fn migration_handoff_path(canonical: &str) -> std::path::PathBuf {
    std::path::Path::new(canonical).join(MIGRATION_HANDOFF_NAME)
}

/// 交接内容：`{format:1, base_dir, target_version, issued_at_ms}`。它是程序性证据
/// （与 `RCLAW_ALLOW_FIRST_MIGRATION` 同级的人工可写面），只证明「这次启动由一次
/// 受控升级拉起」；实际停旧仍以开库前进程扫描为准。
fn update_handoff_ok(canonical: &str) -> bool {
    let Ok(raw) = std::fs::read(migration_handoff_path(canonical)) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return false;
    };
    if value.get("format").and_then(|value| value.as_i64()) != Some(1) {
        return false;
    }
    if value.get("base_dir").and_then(|value| value.as_str()) != Some(canonical) {
        return false;
    }
    if value
        .get("target_version")
        .and_then(|value| value.as_str())
        .is_none_or(|version| version.trim().is_empty())
    {
        return false;
    }
    let issued = value
        .get("issued_at_ms")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    let now = chrono::Utc::now().timestamp_millis();
    now >= issued && now - issued <= MIGRATION_HANDOFF_TTL_MS
}

/// 迁移完成后消费交接（避免旧交接在 TTL 内继续作为证据）。
fn consume_migration_handoff(layout: &Layout) {
    let canonical = canonical_base(layout);
    let _ = std::fs::remove_file(migration_handoff_path(&canonical));
}

/// Windows 停旧门：对**已有库**的任何首迁/续跑许可统一要求同安装族的旧 worker
/// 已退出（R18/R19/R20 P0）。非 Windows 无此交接。
fn ensure_no_foreign_worker(db_version: Option<i64>) -> Result<()> {
    if cfg!(windows) && db_version.is_some() {
        // 主动停止同族旧进程并确认退出（R23 P0-01）：仅凭时间点快照无法保证
        // 迁移提交前旧 worker 不会重启。停不下来就 fail closed。
        if !stop_foreign_rclaw_processes() {
            anyhow::bail!(
                "检测到仍有 RClaw 进程在这台机器上运行（可能是旧版桌面 / 独立 CLI / \
                 后台服务），且无法确认其已退出。它们不参与新版清扫锁，迁移会在其 \
                 连接仍存活时开始。请手动结束后重试；本次启动已在打开数据库之前停止，\
                 待领票与运行状态保持不变。"
            );
        }
    }
    Ok(())
}

/// Windows：确认没有同一安装族 / 同一目录的 RClaw 进程仍在运行。
///
/// 旧版二进制不参与新版清扫锁，`legacy-released` 迁移必须建立在「旧 worker 已
/// 退出」的证明上（R18 P0-02）。策略是保守的 fail closed：
/// - 任何名为 `rclaw*` 的可执行文件进程（按进程快照名，跨用户也能看到）都算；
/// - 其余进程若能取到映像路径，且其目录与当前安装目录相同，也算。
///   自己按 PID 排除。进程快照都拿不到时返回 false（无法证明退出）。
#[cfg(windows)]
fn foreign_rclaw_processes() -> Option<Vec<u32>> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn rclaw_family(name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        stem.starts_with("rclaw") || stem.starts_with("r-claw")
    }

    let self_pid = std::process::id();
    let self_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.to_path_buf()));
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    let mut found = Vec::new();
    while has_entry {
        let pid = entry.th32ProcessID;
        if pid != self_pid {
            let name_len = entry
                .szExeFile
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..name_len]);
            if rclaw_family(&name) {
                found.push(pid);
            } else {
                let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
                if !process.is_null() {
                    let mut buffer = [0u16; 32_768];
                    let mut len = buffer.len() as u32;
                    let queried = unsafe {
                        QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut len)
                    } != 0;
                    let image_dir = queried
                        .then(|| String::from_utf16_lossy(&buffer[..len as usize]))
                        .and_then(|path| {
                            std::path::Path::new(&path)
                                .parent()
                                .map(|parent| parent.to_path_buf())
                        });
                    unsafe { CloseHandle(process) };
                    if let (Some(image_dir), Some(self_dir)) = (image_dir, self_dir.as_ref()) {
                        if &image_dir == self_dir {
                            found.push(pid);
                        }
                    }
                }
            }
        }
        has_entry = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    Some(found)
}

#[cfg(windows)]
fn no_foreign_rclaw_processes() -> bool {
    foreign_rclaw_processes().is_some_and(|pids| pids.is_empty())
}

/// 停止同族旧进程（Windows 首迁）：终止自己以外的 rclaw* / 同安装目录进程，
/// 最多等 3 秒确认全部退出。返回 true = 已确认清场（R23 P0-01：不只是快照）。
#[cfg(windows)]
fn stop_foreign_rclaw_processes() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

    for _ in 0..30 {
        let Some(pids) = foreign_rclaw_processes() else {
            return false;
        };
        if pids.is_empty() {
            return true;
        }
        for pid in pids {
            let process = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
            if !process.is_null() {
                unsafe {
                    TerminateProcess(process, 1);
                    CloseHandle(process);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    no_foreign_rclaw_processes()
}

#[cfg(not(windows))]
fn stop_foreign_rclaw_processes() -> bool {
    // 非 Windows 没有需要主动停止的旧 worker（APK 由系统包替换保证）。
    true
}

/// 库文件身份：Unix dev/ino，Windows 卷序列 + 文件索引。文件不存在 → None。
/// 首迁许可绑定它，防止「同 schema 但被换掉的库」沿用旧迁移计划（R19 P1-09）。
#[cfg(unix)]
fn db_file_identity(path: &std::path::Path) -> std::io::Result<Option<String>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(format!("unix:{}:{}", meta.dev(), meta.ino()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn db_file_identity(path: &std::path::Path) -> std::io::Result<Option<String>> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_NORMAL,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0x80, // FILE_READ_ATTRIBUTES
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        // 缺库与「查询失败」必须区分（R20 P1-09）：只有 NotFound 才是缺库。
        let error = std::io::Error::last_os_error();
        return if error.kind() == std::io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    let error = (ok == 0).then(std::io::Error::last_os_error);
    unsafe { CloseHandle(handle) };
    if let Some(error) = error {
        return Err(error);
    }
    let index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    if index == 0 {
        // 部分网络/FAT/重定向卷不提供稳定文件索引：0 会让同卷文件都「相等」，
        // 不能作为身份证据（R22 P1-09 备注）。
        return Ok(None);
    }
    Ok(Some(format!("win:{}:{}", info.dwVolumeSerialNumber, index)))
}

#[cfg(not(any(unix, windows)))]
fn db_file_identity(_path: &std::path::Path) -> std::io::Result<Option<String>> {
    Ok(None)
}

/// Android APK 安装代际见证：`state.apk_install.json` 由 Kotlin 在每次进程启动、
/// `nativeStart` 之前从 PackageManager 读出并原子写入（lastUpdateTime /
/// firstInstallTime / base.apk 路径）。Rust 侧核对字段与 base.apk 确实存在。
///
/// Kotlin 只知道默认数据根 `filesDir/agent`；用户自定义 `agent.base_dir` 时文件
/// 仍在 filesDir 根，所以只认数据根向上第一个 `files` 祖先里的见证。
fn android_apk_witness_ok(layout: &Layout) -> bool {
    android_apk_install_generation(layout).is_some()
}

/// 见证里的安装代际（lastUpdateTime ms）。读取成功后由 marker 一并记录，
/// 把这次迁移绑定到具体安装代际（R18 P1-09）。
fn android_apk_install_generation(layout: &Layout) -> Option<i64> {
    if !cfg!(target_os = "android") {
        // 其它平台的 marker 不记录 APK 代际；也避免把用户目录里碰巧叫 `files`
        // 的祖先当成 filesDir。
        return None;
    }
    // 首选宿主边界下发的 PackageManager 事实（Java 启动 JSON → 进程私有环境
    // 变量），它与本次进程同源，无法被工作区文件伪造（R19 P1-03）。
    match apk_install_facts_from_env() {
        ApkInstallFacts::Valid(generation) => return Some(generation),
        // 宿主下发的事实存在但不合法：不能让可陈旧的落盘见证顶替（R20 P1-03）。
        ApkInstallFacts::Invalid => return None,
        ApkInstallFacts::Absent => {}
    }
    // 兜底：filesDir 根的落盘见证（Kotlin 原子写）。只认固定私有位置——数据根
    // 内部或祖先上的同名文件可能是工作区可写内容，不能作为迁移见证。
    let root = files_dir_ancestor(layout)?;
    apk_install_generation_at(&root.join("state.apk_install.json"))
}

/// 宿主下发事实的三种状态：完全缺席（旧宿主）才允许回退落盘见证。
enum ApkInstallFacts {
    Absent,
    Invalid,
    Valid(i64),
}

/// filesDir = 从数据根向上、限定深度内、父目录为包名目录的 `files` 祖先。
///
/// 自定义 base_dir 可能嵌套同名 `files` 目录：父目录不是包名的同名目录不能
/// 遮蔽真实 filesDir（R20 P1-03）。
fn files_dir_ancestor(layout: &Layout) -> Option<std::path::PathBuf> {
    let package = std::env::var("RCLAW_APK_PACKAGE").ok();
    layout
        .base
        .ancestors()
        .take(5)
        .find(|dir| {
            if dir.file_name().and_then(|name| name.to_str()) != Some("files") {
                return false;
            }
            match package.as_deref() {
                Some(package) => {
                    dir.parent()
                        .and_then(|parent| parent.file_name())
                        .and_then(|name| name.to_str())
                        == Some(package)
                }
                None => true,
            }
        })
        .map(std::path::Path::to_path_buf)
}

fn apk_install_facts_from_env() -> ApkInstallFacts {
    let version = std::env::var("RCLAW_APK_FACTS_VERSION").ok();
    let last = std::env::var("RCLAW_APK_INSTALL_LAST_UPDATE_MS");
    let first = std::env::var("RCLAW_APK_INSTALL_FIRST_INSTALL_MS");
    let source = std::env::var("RCLAW_APK_SOURCE_DIR");
    let package = std::env::var("RCLAW_APK_PACKAGE");
    let files_dir = std::env::var("RCLAW_APK_FILES_DIR");
    match version.as_deref() {
        // 新宿主必带事实版本：四个字段不完整 = 本次取证失败，不能回退落盘见证
        //（R22 P2-04）。
        Some("1") => {}
        Some(_) => return ApkInstallFacts::Invalid,
        None => {
            if last.is_err()
                && first.is_err()
                && source.is_err()
                && package.is_err()
                && files_dir.is_err()
            {
                return ApkInstallFacts::Absent;
            }
        }
    }
    let (Ok(last), Ok(first), Ok(source), Ok(package), Ok(files_dir)) =
        (last, first, source, package, files_dir)
    else {
        return ApkInstallFacts::Invalid;
    };
    let (Ok(last), Ok(first)) = (last.parse::<i64>(), first.parse::<i64>()) else {
        return ApkInstallFacts::Invalid;
    };
    if apk_install_fields_ok(last, first, &source, &package)
        && apk_files_dir_ok(&package, &files_dir)
    {
        ApkInstallFacts::Valid(last)
    } else {
        ApkInstallFacts::Invalid
    }
}

fn apk_install_fields_ok(last: i64, first: i64, source: &str, package: &str) -> bool {
    const APK_PACKAGE: &str = "ai.rclaw.app";
    package == APK_PACKAGE
        && last > 0
        && first > 0
        && last >= first
        && !source.is_empty()
        && source.contains(APK_PACKAGE)
        && std::path::Path::new(source).is_file()
}

/// filesDir 必须是本包私有目录：`<parent>/<package>/files`。
fn apk_files_dir_ok(package: &str, files_dir: &str) -> bool {
    let path = std::path::Path::new(files_dir);
    path.is_dir()
        && path.file_name().and_then(|name| name.to_str()) == Some("files")
        && path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            == Some(package)
}

fn apk_install_generation_at(path: &std::path::Path) -> Option<i64> {
    let raw = std::fs::read(path).ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(&raw).ok()?;
    // 与当前安装绑定：包名必须是本应用，且 base.apk 路径落在本包的安装目录里。
    let package = value.get("package").and_then(|value| value.as_str())?;
    // 见证必须位于 `<parent>/<package>/files`（无 env 时也排除自定义 base_dir 里
    // 嵌套的同名 `files` 目录，R21 P1-03）。
    let files_dir = path.parent()?;
    if files_dir.file_name().and_then(|name| name.to_str()) != Some("files")
        || files_dir
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            != Some(package)
    {
        return None;
    }
    let last = value
        .get("last_update_time_ms")
        .and_then(|value| value.as_i64())?;
    let first = value
        .get("first_install_time_ms")
        .and_then(|value| value.as_i64())?;
    let source = value.get("source_dir").and_then(|value| value.as_str())?;
    apk_install_fields_ok(last, first, source, package).then_some(last)
}

/// 更新器/人工写的迁移见证文件：JSON 绑目录与目标版本（两者缺一不可）。
fn migration_witness_file_ok(canonical: &str) -> bool {
    let Ok(path) = std::env::var("RCLAW_MIGRATION_WITNESS") else {
        return false;
    };
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    // 只接受 JSON：目录与**目标版本**都必须绑定且有效，否则无法证明这次交接
    // 对应的迁移目标（R18 P1-09）；人工应急走
    // RCLAW_ALLOW_FIRST_MIGRATION。
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
        return false;
    };
    if value.get("base_dir").and_then(|value| value.as_str()) != Some(canonical) {
        return false;
    }
    value.get("target_version").and_then(|value| value.as_i64())
        == Some(rclaw_store::db::SCHEMA_VERSION)
}

/// 与通道无关的核心组件集合。
///
/// `_mcp_manager` 必须存活到进程结束（MCP 子进程由它托管），故以字段形式持有。
pub struct CoreComponents {
    /// 热切换 provider 句柄（`/llmodel` 斜杠命令持久化目标）。
    pub hot: Arc<SwappableProvider>,
    /// agent loop 使用的 provider（即 `hot` 的 trait 对象形态）。
    pub provider: Arc<dyn Provider>,
    pub session: SessionStore,
    pub memory: MemoryStore,
    pub layout: Layout,
    pub tools: Arc<ToolRegistry>,
    pub opts: AgentOptions,
    pub cron: Arc<CronController>,
    pub slash: Arc<SlashRegistry>,
    /// 多 agent 工具运行时句柄（桌面版「Agent 状态」面板读取后台执行快照）。
    pub agent_runtime: AgentToolRuntime,
    /// Bot Mode：bot 注册表（persona / 花名册 / 每 bot 记忆）。
    pub bots: Arc<BotRegistry>,
    /// Bot Mode：BotRouter 延迟回填句柄——工具注册发生在装配期，
    /// 而 router 需要 inbound 发送端（二进制建总线后 set）。
    pub bot_router_slot: Arc<OnceLock<Arc<rclaw_runtime::BotRouter>>>,
    /// 评审专用辅助 provider（`[llm] review_provider`，缺省 None = 复用主 provider）。
    pub review_provider: Option<Arc<dyn Provider>>,
    #[allow(dead_code)]
    pub web_search_control: Option<Arc<WebSearchControl>>,
    pub _mcp_manager: Option<Arc<rclaw_tools::mcp::McpManager>>,
    /// 多端同步：宿主建出 `AgentLoop` 之后用 [`crate::sync::SyncSeed::attach`] 接上
    /// （在 `run()` 之前）。同步没开时接上的只是一个空句柄。
    pub sync: crate::sync::SyncSeed,
}

/// 装配全部核心组件。
///
/// - `layout`：[`prepare_storage`] 的返回值（调用方已完成目录初始化）；
/// - `channel_info`：由各二进制按自己的通道集合构造（桌面版只有 desktop 虚拟通道）；
/// - `slash_config_path`：`/llmodel` 持久化目标（CLI 为 cwd 的 `rclaw.toml`，
///   桌面版为用户数据目录下的 `rclaw.toml`）。
///
/// 行为保真说明：`main.rs` 原实现给 [`AgentToolRuntime`] 传的是「精简 opts」
///（stream/daemon/verify_candidate_patches，其余取默认），给 AgentLoop 传「完整 opts」
///（压缩预算派生等）。子 agent 不做历史压缩，所以压缩相关差异无影响；但 ZCode 移植的
/// 子代理选项（`background_wake_*`、`subagent_auto_background`、`subagent_request_stagger`、
/// `plan_escalation_wait_secs`）只被 AgentToolRuntime 读取——目前没有 toml 配置项、两边
/// 都是默认值；将来若接入配置，必须写进 `runtime_opts`，写进 AgentLoop 的 `opts` 不会
/// 生效。`recent_days` 两边都读（TurnManager 的推理尾部 / 摘要 / `/context`，与子代理的
/// 近期笔记注入），接入配置时必须两份 opts 都写。
pub async fn assemble_core(
    cfg: &Config,
    layout: &Layout,
    channel_info: &RuntimeChannelInfo,
    daemon: bool,
    slash_config_path: PathBuf,
) -> Result<CoreComponents> {
    assemble_core_with(cfg, layout, channel_info, daemon, slash_config_path, |_| {}).await
}

/// 与 [`assemble_core`] 相同，但允许宿主在注册表定型（`Arc` 化）前追加/覆盖工具。
///
/// `customize` 在内置工具、web_search、MCP 工具注册完毕、多 agent 工具注册之前调用，
/// 因此宿主追加的工具同样对子 agent 可见。设计给 Android APK 宿主注册进程内 gbrain
/// 工具用；CLI 与桌面版经 [`assemble_core`] 传空闭包，行为与拆分前逐项一致。
/// 启动期恢复出的待重投票据：等总线就绪后由宿主取走重放。
static RECOVERED_PENDING: std::sync::Mutex<Vec<rclaw_store::web_store::RecoveredPendingTurn>> =
    std::sync::Mutex::new(Vec::new());

fn store_recovered_pending(items: Vec<rclaw_store::web_store::RecoveredPendingTurn>) {
    if let Ok(mut guard) = RECOVERED_PENDING.lock() {
        guard.clear();
        guard.extend(items);
    }
}

/// 取走启动期恢复出的待重投票据（只返回一次）。
pub fn take_recovered_pending() -> Vec<rclaw_store::web_store::RecoveredPendingTurn> {
    RECOVERED_PENDING
        .lock()
        .map(|mut guard| std::mem::take(&mut *guard))
        .unwrap_or_default()
}

pub async fn assemble_core_with(
    cfg: &Config,
    layout: &Layout,
    channel_info: &RuntimeChannelInfo,
    daemon: bool,
    slash_config_path: PathBuf,
    customize: impl FnOnce(&mut ToolRegistry),
) -> Result<CoreComponents> {
    // 媒体沙箱目录：外部 channel 共用（绝对路径，供 shell 子进程经环境变量读取）。
    let media_dir = if layout.base.is_absolute() {
        layout.base.join("media")
    } else {
        std::env::current_dir()?.join(&layout.base).join("media")
    };
    let media_dir_str = media_dir.to_string_lossy().replace('\\', "/");
    // 同根不变量（dsh R2 约束 5）：宿主上报的媒体目录与本处从 layout 派生的路径
    // 必须一致——三宿主（CLI/桌面/APK）当前都从 layout.base/media 构造，漂移即宿主
    // 装配 bug。debug_assert 之外还提供 [`media_dir_consistent`] 供单测直接覆盖。
    debug_assert!(
        media_dir_consistent(channel_info.media_dir.as_deref(), &media_dir_str),
        "channel_info.media_dir({:?}) 与 bootstrap 派生 media_dir({media_dir_str}) 不一致",
        channel_info.media_dir,
    );
    // 子进程契约：技能脚本（publish_media.py / md2html.py 等）经 os.environ 读取。
    std::env::set_var("RCLAW_MEDIA_DIR", &media_dir_str);
    // 子进程契约：对声明了媒体能力的 channel 导出 RCLAW_<NAME>_ENABLED=1，
    // publish_media.py 据此决定能否为该 channel 发 MEDIA_MARKER。桌面/desktop
    // 渠道此前无人导出（cli main.rs 只显式处理 weixin/napcat，与其幂等重复），
    // 导致会话里 agent 发布媒体一直拿不到回执。
    for caps in &channel_info.channels {
        let flag = format!(
            "RCLAW_{}_ENABLED",
            caps.name.to_ascii_uppercase().replace('-', "_")
        );
        if caps.media {
            std::env::set_var(&flag, "1");
        } else {
            std::env::remove_var(&flag);
        }
    }

    // 多端同步的私有目录 `<rclaw.toml 所在目录>/sync/`（空间密钥、存储凭据、同步状态）是
    // 文件工具的禁区（docs/multi-device-sync.md §11.4）。不管同步开没开都登记：不能让模型
    // 抢在开启之前往里面放东西。
    let data_root = crate::sync::data_root_of(&slash_config_path);
    rclaw_tools::access::protect_dir(&data_root.join("sync"));

    // [skills] 技能执行参数：stdout/stderr 单流字节限额（进程级槽位，技能入口
    // 工具执行时读取；缺省 64 KiB 与历史一致——桌面/Termux 不写该键零行为变化）。
    match cfg.skills.max_output_bytes {
        Some(bytes) => rclaw_tools::set_skill_output_limit(bytes),
        None => rclaw_tools::clear_skill_output_limit(),
    }

    // [agent] soul_enabled：SOUL 人格是否注入 system prompt（进程级开关，三宿主同源）。
    rclaw_runtime::context::set_soul_enabled(cfg.agent.soul_enabled);
    if !cfg.agent.soul_enabled {
        tracing::info!("SOUL 已禁用（[agent] soul_enabled = false）：人格文件保留但不注入系统提示");
    }

    // Provider（DeepSeek / 智谱等 OpenAI 兼容）。SwappableProvider 支持 /llmodel 热切换。
    let pcfg = cfg.build_provider_config()?;
    let hot = Arc::new(SwappableProvider::new(pcfg)?);
    let provider: Arc<dyn Provider> = hot.clone();

    // 评审专用辅助 provider（[llm] review_provider）：自进化评审用便宜模型跑。
    // 与主 provider 同名时视为未配置；构造失败直接启动报错（配置 typo 早暴露）。
    let review_provider: Option<Arc<dyn Provider>> = match cfg.llm.review_provider.as_deref() {
        None | Some("") => None,
        Some(name) if name == cfg.llm.provider => None,
        Some(name) => {
            let pcfg = cfg.build_provider_config_for(name)?;
            Some(Arc::new(SwappableProvider::new(pcfg)?))
        }
    };

    // Windows 停旧最后门（R21 P0-01）：扫描/交接通过之后、真正打开库之前，仍可能
    // 有人启动旧 worker。需要 schema 迁移时在可写开库前**再扫一次**；检出即拒绝
    //（库仍是旧 schema，没有写入任何迁移）。已完成的库不需要（旧二进制打开更高
    // schema 会拒绝）。
    #[cfg(windows)]
    {
        let state_db = layout.base.join("state.sqlite");
        if let Some(version) = rclaw_store::db::read_schema_version(&state_db)? {
            if version != rclaw_store::db::SCHEMA_VERSION {
                ensure_no_foreign_worker(Some(version))?;
            }
        }
    }
    // 存储句柄：会话状态库 agent/state.sqlite（打开失败 = 启动失败，不能带着无法落盘的
    // 会话跑）。MEMORY.md / USER.md 的字符上限由配置决定。
    let session = SessionStore::open(layout.clone())?;
    // DB 打开（含 schema 迁移）成功后才把迁移结果从 prepared 推进到 migrated。
    // 失败必须中止装配：prepared 继续运行会让下次启动走「首迁中断」分支，而且
    // 重投清扫要在迁移结果落盘之后才允许开始（R17 P1-09）。
    finalize_migration_result(layout)
        .context("迁移结果发布失败，已停止装配（待领票与运行状态保持不变）")?;
    let memory = MemoryStore::new(layout.clone())
        .with_char_limits(cfg.agent.memory_char_limit, cfg.agent.user_char_limit);

    // cron 控制器 + 工具注册表（共享同一份 cron 任务表）。
    let cron = Arc::new(CronController::load(layout.clone())?);
    let mut tools = ToolRegistry::with_defaults(layout.base.clone(), cron.clone());
    let agent_tools_registry = Arc::new(OnceLock::new());

    // memory 工具：模型在 turn 中主动维护 MEMORY.md / USER.md（与后台自动 review 互补）。
    tools.register(Box::new(MemoryTool::new(memory.clone())));

    // skill_manage 工具：把「自进化」从建议落地为真实技能改动。
    tools.register(Box::new(SkillManageTool::new(layout.skills_dir.clone())));
    // skills_list 工具：只读技能清单（模型发现 + 桌面版技能面板共用）。
    tools.register(Box::new(SkillListTool::new(layout.skills_dir.clone())));

    // session_search 工具：跨会话历史检索（B1——agent 能召回自己的过往经历）。
    tools.register(Box::new(SessionSearchTool::new(session.clone())));
    // session_handoff 工具：跨会话上下文交接（ZCode 移植 · Layer 5，ReadSessionContext
    // 同源）——按 query 相关性把另一段会话压缩成有界交接素材。
    tools.register(Box::new(
        rclaw_runtime::session_handoff::SessionHandoffTool::new(session.clone()),
    ));
    // wxbot_* 工具：读 wxbot 通道落库的微信消息（私聊/群聊全量入库，只读）。库由
    // 通道启动时创建——通道未启用/未收到消息时工具返回友好提示，不影响装配。
    let wxbot_db_path = media_dir.join("wxbot").join("message_index.db");
    tools.register(Box::new(WxbotChatListTool::new(wxbot_db_path.clone())));
    tools.register(Box::new(WxbotChatHistoryTool::new(wxbot_db_path.clone())));
    tools.register(Box::new(WxbotMessageSearchTool::new(wxbot_db_path)));

    // provider_quota 工具：查询已配置 provider 的剩余额度（余额/窗口用量/限流配额）。
    // 只收有 api_key 的条目；单条构造失败不阻断启动，但进入「装配失败」清单随工具
    // 如实呈现（不能让模型误以为用户没配 key，dsh r1 bootstrap P1）。
    let mut quota_targets = Vec::new();
    let mut quota_failed = Vec::new();
    for entry in &cfg.llm.providers {
        // trim 后非空的 key 才值得构造（空 key 条目保持静默跳过）。
        let Some(trimmed_key) = entry
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
        else {
            continue;
        };
        match cfg.build_provider_config_for(&entry.name) {
            Ok(pcfg) => quota_targets.push(QuotaTarget::from(pcfg)),
            Err(error) => {
                // build_provider_config_for 的错误文案只含字段名与配置值、绝不含 key
                //（config.rs 全部 bail!/context 均无 key 内插）；此处仍对本条目
                // base_url 与 key 做替换兜底（base_url 可能被配成带 userinfo/query
                // 的畸形 URL），reason 会随工具输出进模型可见文本。
                let reason =
                    sanitize_quota_failure_reason(&error.to_string(), &entry.base_url, trimmed_key);
                tracing::warn!(
                    "provider '{}' 额度查询装配失败，已跳过: {reason}",
                    entry.name
                );
                quota_failed.push(FailedQuotaTarget {
                    name: entry.name.clone(),
                    reason,
                });
            }
        }
    }
    tools.register(Box::new(ProviderQuotaTool::new(
        quota_targets,
        quota_failed,
    )));

    // 浏览器能力统一为 CDP browser_* 工具面，由宿主装配钩子注册（桌面/APK 的
    // customize 调 rclaw_tools::cdp_browser::register）；CLI/Termux 无浏览器工具。
    // web_search 工具：router 统一负责顺序、启禁、fallback、总时间预算和熔断。
    let web_search_control = if let Some(web_cfg) = cfg.web_search_runtime_config()? {
        let control = Arc::new(
            WebSearchControl::new(
                web_cfg.order,
                &web_cfg.enabled,
                web_cfg.fallback,
                web_cfg.circuit_failure_threshold,
                std::time::Duration::from_secs(web_cfg.circuit_cooldown_secs),
            )
            .map_err(anyhow::Error::msg)?,
        );
        let mut search_backends: Vec<Arc<dyn SearchBackend>> = Vec::new();
        let mut reader_backends: Vec<Arc<dyn ReaderBackend>> = Vec::new();
        let standalone_max_results = web_cfg.tool.max_results;

        if let Some(provider_cfg) = web_cfg.doubao_custom {
            let backend = Arc::new(DoubaoBackend::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(backend.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(backend);
        }
        if let Some(provider_cfg) = web_cfg.tavily {
            let client = Arc::new(TavilyClient::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(client.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(client.clone());
            reader_backends.push(client.clone());
            tools.register(Box::new(
                TavilyExtract::from_client(client, control.clone()).map_err(anyhow::Error::msg)?,
            ));
        }
        if let Some(provider_cfg) = web_cfg.deepseek {
            let backend = Arc::new(DeepSeekBackend::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(backend.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(backend.clone());
            reader_backends.push(backend);
        }
        if let Some(provider_cfg) = web_cfg.zhipu {
            let backend = Arc::new(ZhipuBackend::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(backend.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(backend.clone());
            reader_backends.push(backend);
        }
        if let Some(provider_cfg) = web_cfg.doubao_global {
            let backend = Arc::new(DoubaoBackend::new(provider_cfg).map_err(anyhow::Error::msg)?);
            tools.register(Box::new(
                ProviderSearchTool::new(backend.clone(), control.clone(), standalone_max_results)
                    .map_err(anyhow::Error::msg)?,
            ));
            search_backends.push(backend);
        }

        let tool = WebSearch::new(
            web_cfg.tool,
            control.clone(),
            search_backends,
            reader_backends,
        )
        .map_err(anyhow::Error::msg)?;
        tools.register(Box::new(tool));
        Some(control)
    } else {
        None
    };

    // MCP：解析 `[mcp]` 段，自动启动服务器并注册远端工具（限定名 `<server>__<tool>`）。
    let mcp_resolved = rclaw_tools::mcp::config::McpResolved::build(cfg.mcp.clone())
        .map_err(|e| anyhow::anyhow!("MCP 配置错误: {e}"))?;
    let _mcp_manager = if !mcp_resolved.servers.is_empty() {
        let manager = Arc::new(rclaw_tools::mcp::McpManager::load(mcp_resolved).await?);
        let before = tools.schemas().len();
        manager.extend_registry(&mut tools).await?;
        let added = tools.schemas().len() - before;
        tracing::info!("已注册 {added} 个 MCP 工具");
        Some(manager)
    } else {
        None
    };

    // 宿主定制点（APK：进程内 gbrain 工具等）；默认空操作。
    customize(&mut tools);

    // 精简 opts：与原 main.rs 一致，传给 AgentToolRuntime（见函数注释）——
    // stream/daemon 之外带上子代理也会读的行为开关：verify_candidate_patches（交叉验证
    // 在 run_task_inner 里跑）与工具结果落盘阈值（子代理工具循环同样走 spill）；不随
    // 配置传入就永远停在默认值。子代理专属选项（唤醒 / 自动转后台 / 升级等待等）
    // 当前无配置项，取默认值。
    // LLM 重试总预算按 provider 单次超时派生（两边同一个值）：预算写死 600s 时，用户把
    // `[llm] request_timeout_secs` 调到 600s 以上，每次合法长调用都会被预算截断。
    let llm_retry_budget = rclaw_runtime::options::derive_llm_retry_budget(
        std::time::Duration::from_secs(cfg.llm.request_timeout_secs),
    );
    let runtime_opts = AgentOptions {
        stream_enabled: cfg.llm.stream,
        llm_retry_budget,
        daemon,
        verify_candidate_patches: cfg.agent.verify_candidate_patches,
        tool_result_artifact_enabled: cfg.agent.tool_result_artifact_enabled,
        tool_result_artifact_bytes: cfg.agent.tool_result_artifact_bytes,
        workflow_background: cfg.agent.workflow_background,
        workflow_legacy_tool: cfg.agent.workflow_legacy_tool,
        max_active_workflow_runs: cfg.agent.max_active_workflow_runs.max(1),
        workflow_command_confirm: cfg.agent.workflow_command_confirm,
        workflow_activation: cfg.agent.workflow_activation,
        // ask_user 的等待/容量必须写进 runtime_opts（codex r1 P1-13）：工具运行时只读
        // 这一份 opts；max_concurrent_turns 供装配期与全局 pending 上限联动钳制。
        // 传原始值不做 max(1)——0/1 并发意味着 ask 容量应为 0（禁用），伪造成 1
        // 会把无人能答的轮次占满唯一执行槽。
        max_concurrent_turns: cfg.agent.max_concurrent_turns,
        ask_user_wait_secs: cfg.agent.ask_user_wait_secs,
        ask_user_max_per_chat: cfg.agent.ask_user_max_per_chat,
        ask_user_max_global: cfg.agent.ask_user_max_global,
        ..AgentOptions::default()
    };

    // 按 [[llm.providers]] 名字构建独立 provider 的解析器：Bot Mode 的 BotRegistry
    // 与子代理 `model` 入参（Layer 2b）共用同一套语义，只建一份。
    let provider_factory: rclaw_runtime::agent_tools::ModelFactory = {
        let cfg = cfg.clone();
        Arc::new(move |name: &str| -> Option<Arc<dyn rclaw_llm::Provider>> {
            cfg.build_provider_config_for(name)
                .ok()
                .and_then(|pcfg| rclaw_llm::SwappableProvider::new(pcfg).ok())
                .map(|p| Arc::new(p) as Arc<dyn rclaw_llm::Provider>)
        })
    };

    // 多 agent 工具：子 agent 共享同一套普通工具；OnceLock 延迟回填避免自引用构造。
    // Bot Mode（ADR-0006）：bot 注册表 + message_agent 交接工具。registry 在
    // web_search_control 之后构建（bot 提示需要搜索工具面状态）；此时 Agent/Task
    // 等多 agent 工具还没注册，装配完成后由 set_tool_schemas 回填终态注册快照并
    // 重建 persona；router 由二进制建 inbound 总线后经 bot_router_slot 回填。
    let bots = Arc::new(BotRegistry::new(
        layout,
        provider_factory.clone(),
        web_search_control.as_deref(),
        cfg.agent.memory_char_limit,
        cfg.agent.user_char_limit,
    ));
    let agent_runtime = AgentToolRuntime::new(
        provider.clone(),
        memory.clone(),
        layout.clone(),
        session.journal(),
        runtime_opts,
        agent_tools_registry.clone(),
        channel_info.clone(),
        web_search_control.clone(),
    )
    .with_bot_registry(bots.clone());
    // Layer 2b（ZCode 移植）：子代理独立模型/推理级别——Agent 工具的 `model` 入参按
    // [[llm.providers]] 名字解析为独立 provider（入参校验期已拒绝未知名字）。
    // 必须在任何 clone 交给工具之前注入（factory 槽位对全部 clone 共享，这里只是
    // 让装配顺序一眼可见）。
    agent_runtime.set_model_factory(provider_factory.clone());
    tools.register(Box::new(TeamCreateTool::new(agent_runtime.clone())));
    tools.register(Box::new(TeamDeleteTool::new(agent_runtime.clone())));
    tools.register(Box::new(TaskCreateTool::new(agent_runtime.clone())));
    tools.register(Box::new(TaskUpdateTool::new(agent_runtime.clone())));
    tools.register(Box::new(TaskListTool::new(agent_runtime.clone())));
    tools.register(Box::new(TaskGetTool::new(agent_runtime.clone())));
    tools.register(Box::new(AgentStatusTool::new(agent_runtime.clone())));
    tools.register(Box::new(AgentWaitTool::new(agent_runtime.clone())));
    tools.register(Box::new(AgentCancelTool::new(agent_runtime.clone())));
    tools.register(Box::new(AgentResumeTool::new(agent_runtime.clone())));
    tools.register(Box::new(SendMessageTool::new(agent_runtime.clone())));
    // 确定性计划工作流：主循环专用（子代理被 is_subagent_blocked_tool 拒绝，计划不可嵌套）。
    tools.register(Box::new(PlanRunTool::new(agent_runtime.clone())));
    // Layer 3（ZCode 移植）：escalate 提问通道——计划步骤内提问（子代理面），
    // ResolveWorkflowQuestion 应答（主代理面；对子代理屏蔽）。
    tools.register(Box::new(rclaw_runtime::agent_tools::EscalateTool::new(
        agent_runtime.clone(),
    )));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::ResolveWorkflowQuestionTool::new(agent_runtime.clone()),
    ));
    // ask_user（ZCode AskUserQuestion 对标）：主会话向用户结构化提问（桌面 GUI 专属，
    // 子代理被 is_subagent_blocked_tool 拒绝；无头宿主经 interactive 门控拒绝）。
    tools.register(Box::new(rclaw_runtime::agent_tools::AskUserTool::new(
        agent_runtime.clone(),
    )));
    // Layer 5（ZCode 移植）：write/edit/delete 文件 checkpoint + 按 messageId 选点回滚
    //（checkpoint 与会话消息同库，按当前会话键隔离）。
    tools.register(Box::new(rclaw_runtime::turn::rewind::RewindFilesTool::new(
        session.clone(),
    )));
    // Layer 3 引擎：动态工作流工具面（主代理专属，子代理被屏蔽表拒绝）。
    // 技能文件首次安装 / 旧契约版本刷新 + 完整读取观察者（技能门 hash 登记）。
    if let Err(error) = rclaw_runtime::agent_tools::ensure_skill_file(&layout.base) {
        tracing::warn!(
            "安装 dynamic-workflows 技能文件失败（文件缺失时技能门无法通过；旧版文件仍在时模型会继续读到旧契约）: {error}"
        );
    }
    rclaw_runtime::agent_tools::install_workflow_skill_observer(
        session.journal(),
        layout.base.clone(),
    );
    let workflow_service = rclaw_runtime::agent_tools::WorkflowService::new(
        agent_runtime.clone(),
        layout,
        rclaw_runtime::agent_tools::WorkflowOptions {
            background: cfg.agent.workflow_background,
            legacy_tool: cfg.agent.workflow_legacy_tool,
            max_active: cfg.agent.max_active_workflow_runs.max(1),
            command_confirm: cfg.agent.workflow_command_confirm,
            activation: cfg.agent.workflow_activation,
        },
    );
    tools.register(Box::new(
        rclaw_runtime::agent_tools::CreateWorkflowTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::AmendWorkflowTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::ResumeWorkflowRunTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::ListWorkflowRunsTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::GetWorkflowRunTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::CancelWorkflowRunTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(rclaw_runtime::agent_tools::SaveWorkflowTool::new(
        workflow_service.clone(),
    )));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::ListSavedWorkflowsTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::EvalWorkflowSnippetTool::new(workflow_service.clone()),
    ));
    tools.register(Box::new(
        rclaw_runtime::agent_tools::FillWorkflowHoleTool::new(workflow_service.clone()),
    ));
    if cfg.agent.workflow_legacy_tool {
        tools.register(Box::new(rclaw_runtime::agent_tools::WorkflowRunTool::new(
            workflow_service.clone(),
        )));
    }
    let bot_router_slot: Arc<OnceLock<Arc<rclaw_runtime::BotRouter>>> = Arc::new(OnceLock::new());
    tools.register(Box::new(MessageAgentTool::new(
        bots.clone(),
        bot_router_slot.clone(),
    )));
    // 保留一个句柄给调用方（AgentToolRuntime 是 Clone 的 Arc 聚合）。
    let agent_runtime_handle = agent_runtime.clone();
    tools.register(Box::new(ClaudeAgentTool::new(
        agent_runtime.clone(),
        "Agent",
    )));
    tools.register(Box::new(ClaudeAgentTool::new(agent_runtime, "Task")));

    // 全部工具注册完毕：回填终态注册快照并重建 bot persona（按注册差异裁剪的
    // 提示文案从此与实际工具面一致）。
    bots.set_tool_schemas(tools.schemas().to_vec());

    let tools = Arc::new(tools);

    // 压缩 token 预算派生：context_length / threshold / tail 未显式配置时按模型窗口派生。
    let (derived_threshold, derived_tail) =
        rclaw_runtime::options::derive_compression_token_budgets(
            cfg.selected_context_length(),
            cfg.selected_effective_max_tokens(),
        );
    // 运行期实际采用的阈值/尾窗（显式配置优先）——注册表与 AgentOptions 必须
    // 用同一份值做会话模型窗口校验，不能拿派生值代替。
    let effective_threshold = if cfg.agent.compression_threshold_tokens != 0 {
        cfg.agent.compression_threshold_tokens
    } else {
        derived_threshold
    };
    let effective_tail = if cfg.agent.compression_tail_token_budget != 0 {
        cfg.agent.compression_tail_token_budget
    } else {
        derived_tail
    };

    // 斜杠命令注册表：搜索控制与模型/思考切换持久化到调用方指定的 rclaw.toml 路径。
    // 后面收尾没存完的同步设置还要写回同一个文件：留一份路径。
    let sync_config_path = slash_config_path.clone();
    // 恢复：超过 TTL 的 pending / 无活动 turn 的 claimed 票据一律 rejected，
    // 仍有效的 pending 交给宿主在总线就绪后按原 send_id 重投（A02）。
    match session.recover_pending_turns(chrono::Utc::now().timestamp(), 15 * 60) {
        Ok(pending) => store_recovered_pending(pending),
        Err(error) => tracing::warn!(%error, "读取待重投发送票据失败"),
    }
    // 多模型对比：重启把没有运行任务的未完成尝试/轮次标 interrupted（§26.2）。
    let multi_store = rclaw_store::web_store::FreeMultiStore::new(session.clone());
    let _ = multi_store.recover_interrupted(chrono::Utc::now().timestamp());
    // 外发预览/确认是进程内授权：重启后一律失效，要求重新确认（§15.3/§26.1）。
    // 清理失败必须中止装配（R18 P1-03）：清不掉就可能复用上一个进程的确认，
    // 而「重启后必须重新确认」正是这些清理的唯一保证。
    multi_store
        .clear_previews()
        .map_err(|error| anyhow::anyhow!("清理过期外发预览失败（已停止装配）: {error}"))?;
    multi_store
        .clear_web_egress_state()
        .map_err(|error| anyhow::anyhow!("清理外发授权状态失败（已停止装配）: {error}"))?;
    // `[web_models] enabled=false`：完全不挂载 WebModels（选择器无免费分组，
    // 已保存的 web 选择加载报「未启用」，绝不静默回落付费）。
    let web_models = if cfg.web_models.enabled {
        Some(Arc::new(
            rclaw_runtime::web_models::WebModels::new(rclaw_llm::web::store::platform_store(
                &layout.base,
            ))
            .with_session_store(session.clone()),
        ))
    } else {
        None
    };
    if let Some(web) = web_models.as_ref() {
        // §21.3：启动时对**未知 TTL** 的凭据做身份校验（明确无效才清除；网络失败保留）。
        let verify = web.clone();
        tokio::spawn(async move {
            for vendor in rclaw_llm::web::WebVendor::ALL {
                verify.verify_or_clear(vendor).await;
            }
        });
        // §20.2/§21.2：登录成功 / 手动刷新 / 每 24h 拉一次；启动时立即补拉缺失或
        // 过期目录，之后每 6h 检查一次（失败保留旧目录并标 stale）。
        // 同时按生命周期重复「未知 TTL 凭据」的身份校验（§21.3）。
        let refresh = web.clone();
        tokio::spawn(async move {
            loop {
                for vendor in rclaw_llm::web::WebVendor::ALL {
                    if refresh.login_state(vendor) == rclaw_runtime::web_models::LoginState::Ready
                        && refresh.catalog_stale(vendor)
                    {
                        if let Err(error) = refresh.refresh_catalog(vendor).await {
                            tracing::debug!(
                                vendor = vendor.id(),
                                %error,
                                "定时刷新模型目录失败（保留旧目录）"
                            );
                        }
                    }
                }
                for vendor in rclaw_llm::web::WebVendor::ALL {
                    refresh.verify_or_clear(vendor).await;
                }
                tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
            }
        });
    }
    let slash = Arc::new({
        let reg = SlashRegistry::new(
            hot.clone(),
            slash_config_path,
            cfg.effective_provider_name().to_string(),
        )
        .with_bot_registry(&bots)
        .with_session_store(session.clone())
        .with_session_budget(effective_threshold, effective_tail)
        .with_optional_web_models(web_models)
        // 跨 provider 切换用：解析调用方传入的**事务快照文本**（与写回同一份），
        // 不做遗留节物理写回，选中目标条目并用它自己的 key 构造；构造失败时
        // 调用方明确报错且不改运行时。
        .with_provider_factory(Arc::new(
            move |name: &str,
                  text: &str,
                  over: Option<&rclaw_runtime::slash::ProviderProfileOverride<'_>>| {
                // 解析调用方传入的事务快照，不再独立读盘：校验、编辑、构造 live 用同一份文本。
                let latest = Config::from_toml(text)
                    .map_err(|error| rclaw_llm::redact_secrets(&format!("{error:#}")))?;
                let built = match over {
                    Some(over) => latest.build_provider_config_for_profile(
                        name,
                        &crate::config::ProviderProfileParams {
                            model: over.model,
                            media_wire: over.media_wire,
                            thinking: over.thinking,
                            reasoning_effort: over.reasoning_effort,
                            reasoning_field: over.reasoning_field,
                            max_tokens_key: over.max_tokens_key,
                            max_tokens: over.max_tokens,
                        },
                    ),
                    None => latest.build_provider_config_for(name),
                };
                built.map_err(|error| rclaw_llm::redact_secrets(&format!("{error:#}")))
            },
        ));
        match web_search_control.clone() {
            Some(control) => reg.with_web_search_control(control),
            None => reg,
        }
    });
    bots.set_model_registry(slash.clone());
    bots.reload(web_search_control.as_deref());

    agent_runtime_handle.set_model_registry(&slash);
    // 重启恢复的工作流以工具注册表回填为就绪信号。原会话和 bot 模型必须先可解析。
    let _ = agent_tools_registry.set(tools.clone());
    let derived_summary_ceiling = rclaw_runtime::options::derive_summary_token_ceiling(
        cfg.selected_context_length(),
        cfg.agent.compression_summary_max_tokens as usize,
    );
    let opts = AgentOptions {
        stream_enabled: cfg.llm.stream,
        llm_retry_budget,
        max_concurrent_turns: cfg.agent.max_concurrent_turns,
        context_length: cfg.selected_context_length(),
        session_compression_enabled: cfg.agent.session_compression,
        compression_protect_first: cfg.agent.compression_protect_first,
        compression_keep_recent: cfg.agent.compression_keep_recent,
        compression_threshold_tokens: effective_threshold,
        compression_tail_token_budget: effective_tail,
        compression_tail_min_floor: cfg.agent.compression_tail_min_floor,
        compression_summary_max_tokens: cfg.agent.compression_summary_max_tokens,
        compression_summary_context_ceiling: derived_summary_ceiling,
        auto_memory_enabled: cfg.agent.auto_memory,
        auto_evolve_enabled: cfg.agent.auto_evolve,
        auto_review_tooled: cfg
            .agent
            .auto_review_tooled
            .unwrap_or(cfg.agent.auto_evolve),
        auto_review_max_iters: cfg.agent.auto_review_max_iters,
        auto_review_max_input_tokens: cfg.agent.auto_review_max_input_tokens,
        memory_review_nudge_interval: cfg.agent.memory_review_nudge_interval,
        skill_review_nudge_interval: cfg.agent.skill_review_nudge_interval,
        skill_curator_enabled: cfg.agent.skill_curator,
        skill_curator_interval_hours: cfg.agent.skill_curator_interval_hours,
        skill_stale_after_days: cfg.agent.skill_stale_after_days,
        skill_archive_after_days: cfg.agent.skill_archive_after_days,
        verify_candidate_patches: cfg.agent.verify_candidate_patches,
        goal_audit_enabled: cfg.agent.goal_audit_enabled,
        goal_max_windows: cfg.agent.goal_max_windows.clamp(1, 8),
        tool_result_artifact_enabled: cfg.agent.tool_result_artifact_enabled,
        tool_result_artifact_bytes: cfg.agent.tool_result_artifact_bytes,
        // 工作流启用方式两份 opts 都写：工具描述读 runtime_opts，主循环侧日后若按模式
        // 调整提示 / 用法文案时读这份，避免只在一边生效。
        workflow_activation: cfg.agent.workflow_activation,
        daemon,
        ..AgentOptions::default()
    };

    // 多端同步：这里只备料（不起线程、不碰磁盘），引擎要等宿主建出 AgentLoop 才能接上
    // ——它靠运行时的会话生命周期句柄与 turn 互斥。
    // 上次保存存储设置只写了一半（TOML 还没换上）：按落盘的更新意图把 `[sync]` 补齐，
    // 再交给引擎；secrets 由引擎按同一条意图收尾。两个文件最终收敛到同一套。
    // 补写必须和保存走同一把协议锁，并在锁内重读意图与磁盘上的配置：另一个进程可能
    // 刚好在这期间提交了另一套存储设置（TOML、凭据、连接都换了，意图也清了），拿锁外
    // 读到的旧意图或旧 TOML 写盘，会把已经生效的新设置回退。拿不到锁就整次让行。
    let mut sync_config = cfg.sync.clone();
    let sync_paths = rclaw_sync::SyncPaths::new(&data_root);
    match rclaw_sync::StorageLock::try_acquire(&sync_paths) {
        Ok(Some(_lock)) => {
            let on_disk = match std::fs::read_to_string(&sync_config_path) {
                Ok(text) => match Config::parse_str(&text) {
                    Ok(config) => Some(config.sync),
                    Err(error) => {
                        tracing::warn!(
                            "重读 {} 失败，本次启动不补写存储设置: {error}",
                            sync_config_path.display()
                        );
                        None
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // 还没有 rclaw.toml：以这次启动读到的配置为基准。
                    Some(sync_config.clone())
                }
                Err(error) => {
                    tracing::warn!(
                        "读 {} 失败，本次启动不补写存储设置: {error}",
                        sync_config_path.display()
                    );
                    None
                }
            };
            if let Some(base) = on_disk {
                match rclaw_sync::storage_intent_plan(&sync_paths, &base) {
                    Ok(Some(intent)) => {
                        // 意图只补存储设置（以及向导里明确编辑过的设备名）：这期间别处
                        // 改过的范围/通道不能被一份旧意图回退。
                        let mut merged = base.clone();
                        merged.apply_storage_from(&intent.config);
                        if let Some(edit) = &intent.device_name_edit {
                            // 只在名字仍是这次编辑的起点/终点时采用：之后别处已经改到
                            // 第三个名字的话，这次编辑过期了。
                            if merged.device_name == edit.from || merged.device_name == edit.to {
                                merged.device_name = edit.to.clone();
                            }
                        }
                        if merged != base {
                            match crate::sync::save_sync_config(&sync_config_path, &base, &merged) {
                                Ok(()) => sync_config = merged,
                                Err(error) => {
                                    // 没写成就按磁盘上这一份启动：意图留着，worker 的
                                    // `same_storage` 会因目标与配置不一致而保留它，下次
                                    // 启动再补。不能拿命令里的目标（还没落盘）去连存储。
                                    tracing::warn!(
                                        "补齐没存完的存储设置失败（下次启动再试）: {error}"
                                    );
                                    sync_config = base;
                                }
                            }
                        } else {
                            sync_config = base;
                        }
                    }
                    Ok(None) => sync_config = base,
                    Err(error) => tracing::warn!("读取没存完的存储设置失败: {error}"),
                }
            }
        }
        Ok(None) => {
            tracing::info!("另一个进程正在保存同步存储设置，启动补写让行（下次启动再试）")
        }
        Err(error) => {
            tracing::warn!("拿同步存储设置的协议锁失败，本次启动不补写: {error}")
        }
    }
    // 引擎在打开连接/待机接手前会调它，按磁盘确认同步设置（配置解析与宿主启动时
    // 完全同一条路：Windows 路径字面量归一化、退役节剥离都在 `Config::parse_str` 里）。
    let refresh_config: Option<rclaw_sync::ConfigRefresh> = Some(Arc::new({
        let path = sync_config_path;
        move || match std::fs::read_to_string(&path) {
            Ok(text) => match Config::parse_str(&text) {
                Ok(config) => Ok(Some(config.sync)),
                Err(error) => {
                    tracing::warn!(
                        "重读 {} 确认同步设置失败（稍后再试）: {error}",
                        path.display()
                    );
                    Err(())
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => {
                tracing::warn!(
                    "读 {} 确认同步设置失败（稍后再试）: {error}",
                    path.display()
                );
                Err(())
            }
        }
    }));
    let sync = crate::sync::SyncSeed::new(
        sync_config,
        data_root,
        session.clone(),
        memory.clone(),
        cron.clone(),
        bots.clone(),
        web_search_control.clone(),
        refresh_config,
    );

    Ok(CoreComponents {
        hot,
        provider,
        session,
        memory,
        layout: layout.clone(),
        tools,
        opts,
        cron,
        slash,
        agent_runtime: agent_runtime_handle,
        bots,
        bot_router_slot,
        review_provider,
        web_search_control,
        _mcp_manager,
        sync,
    })
}

/// 额度装配失败原因的双兜底脱敏：先换 base_url（可能内嵌 key，先换 key 会破坏
/// base_url 完整匹配）再换 key；两者为空时跳过——`str::replace("")` 会在每个
/// 字符边界插入占位符（dsh r3 bootstrap P2）。
fn sanitize_quota_failure_reason(error: &str, base_url: &str, api_key: &str) -> String {
    let mut reason = error.to_string();
    let base = base_url.trim();
    if !base.is_empty() {
        reason = reason.replace(base, "<endpoint>");
    }
    if !api_key.is_empty() {
        reason = reason.replace(api_key, "<redacted>");
    }
    reason
}

#[cfg(test)]
mod tests {
    use super::{media_dir_consistent, sanitize_quota_failure_reason};

    #[test]
    fn media_dir_consistency_invariant() {
        // 同根：宿主上报 == bootstrap 派生（三宿主的现行构造）。
        assert!(media_dir_consistent(
            Some("/data/app/files/agent/media"),
            "/data/app/files/agent/media"
        ));
        // None = 宿主未上报（未启用媒体），放行。
        assert!(media_dir_consistent(None, "/x/media"));
        // 不一致 = 宿主装配漂移，debug_assert 会炸。
        assert!(!media_dir_consistent(Some("/other/media"), "/x/media"));
    }

    #[test]
    fn quota_failure_reason_sanitizes_url_and_key() {
        // base_url 内嵌 key：先换 base_url 再换 key，两处都脱敏。
        let reason = sanitize_quota_failure_reason(
            "bad https://u:p@host.example/v1?key=sk-secret and sk-secret leaked",
            "https://u:p@host.example/v1?key=sk-secret",
            "sk-secret",
        );
        assert_eq!(reason, "bad <endpoint> and <redacted> leaked");
        // base_url 为空：不做 replace("")（否则逐字符插占位符），key 照常脱敏。
        let reason = sanitize_quota_failure_reason("base_url 为空 sk-secret", "  ", "sk-secret");
        assert_eq!(reason, "base_url 为空 <redacted>");
        // key 为空：跳过 key 替换。
        let reason = sanitize_quota_failure_reason("plain error", "https://h.example", "");
        assert_eq!(reason, "plain error");
    }
}
