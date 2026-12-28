//! Bot Mode 的持久化：bot 定义（`agent/bots/<name>.toml`）与群聊房间
//! （`agent/bots/groups/<id>.json`）。
//!
//! 本模块只负责「数据形状 + 读写」，编排逻辑（交接、轮转）在 runtime / 桌面层。
//! 每 bot 的独立数据目录 `agent/bots/<name>/memory/` 也在创建时一并建立。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fs::{atomic_create_private, atomic_write, atomic_write_group, ensure_dir};
use crate::{Result, StoreError};

/// 保留名：与群聊 @user 升级语义、主 persona 身份及全量指称冲突，不得用作 bot 名
/// （对齐 Hermes 的 reserved-token 防劫持设计）。
pub const RESERVED_BOT_NAMES: [&str; 7] = [
    "user", "rclaw", "main", "all", "everyone", "system", "groups",
];

/// bot 名字约束：小写字母/数字开头，可含 `-`/`_`，长度 1..=32，且不得是保留名。
/// 同时是 chat_id 前缀（`bot-<name>`）与目录名，字符集与 session 文件名安全集合兼容。
pub fn is_valid_bot_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit() => {}
        _ => return false,
    }
    let rest: usize = chars
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-' || *c == '_')
        .count();
    rest == name.len() - 1 && name.len() <= 32 && !RESERVED_BOT_NAMES.contains(&name)
}

/// 同步分支用大写 B 分隔（合法 bot 名只能用小写），防止分支误路由给同名后缀的 bot。
pub fn bot_name_for_chat(chat_id: &str) -> Option<&str> {
    let raw = chat_id.strip_prefix("bot-")?;
    let name = match raw.split_once("_B") {
        None => raw,
        Some((name, branch))
            if branch.len() == 8 && branch.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            name
        }
        _ => return None,
    };
    is_valid_bot_name(name).then_some(name)
}

/// 群聊 id 约束：8 位十六进制（与 cron id 同风格）。
pub fn is_valid_group_id(id: &str) -> bool {
    id.len() == 8
        && id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// 单个 bot 的定义（`agent/bots/<name>.toml`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotDef {
    /// 显示名（花名册与归属前缀用），1..=32 字符。
    pub title: String,
    /// 职责一句话（花名册行），0..=120 字符。
    #[serde(default)]
    pub description: String,
    /// 角色系统提示正文（人格 + 职责边界），非空。
    pub persona: String,
    /// 固定使用的 provider 名（`[[llm.providers]]` 之一）；None = 跟随主 provider。
    #[serde(default)]
    pub provider: Option<String>,
    /// 精确模型与思考档位。旧定义缺省时沿用 provider 配置。
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// 收窄的工具面（这些工具对 bot 不可见），默认空。
    #[serde(default)]
    pub denied_tools: Vec<String>,
}

/// bot 定义存储：`agent/bots/` 目录式 CRUD。
#[derive(Debug, Clone)]
pub struct BotStore {
    bots_dir: PathBuf,
}

const BUILTIN_BOTS: [(&str, &str); 4] = [
    ("duan", include_str!("../assets/bots/duan.toml")),
    ("buffett", include_str!("../assets/bots/buffett.toml")),
    ("munger", include_str!("../assets/bots/munger.toml")),
    ("lilu", include_str!("../assets/bots/lilu.toml")),
];

impl BotStore {
    /// `base` 为 agent 存储根（`Layout::base`）。
    pub fn new(base: impl AsRef<Path>) -> Self {
        BotStore {
            bots_dir: base.as_ref().join("bots"),
        }
    }

    /// 每个数据目录只安装一次四大师。保留已有同名定义，后续启动尊重用户的编辑和删除。
    ///
    /// 首次运行（无 `.ai-berkshire-seeded`）先给全部内置角色写 pending 标记、再写全局 seeded
    /// 标记，然后逐个处理并清 pending；后续启动只重试仍有 pending 的角色（例如因 `.custom`
    /// 残留被跳过的角色），不会重建用户删除的其他内置角色。中途失败的角色保留 pending 待重试。
    pub fn seed_berkshire_bots(&self) -> Result<()> {
        self.cleanup_stale_orphan_dirs();
        let marker = self.bots_dir.join(".ai-berkshire-seeded");
        let seeded = marker.try_exists()?;
        if !seeded {
            ensure_dir(&self.bots_dir)?;
            for (name, _) in BUILTIN_BOTS {
                let pending = self.seed_pending_marker(name);
                if !pending.try_exists()? {
                    atomic_write(&pending, b"")?;
                }
            }
            atomic_write(&marker, b"")?;
        }
        let mut errors: Vec<String> = Vec::new();
        for (name, _) in BUILTIN_BOTS {
            let pending = self.seed_pending_marker(name);
            if !pending.try_exists()? {
                continue;
            }
            let path = self.def_path(name)?;
            if Self::is_real_def_file(&path) {
                // 已存在的同名可用定义：内容与当前模板一致且没有显式自定义来源时补上来源标记。
                if !self.builtin_marker(name).is_file()
                    && !self.custom_marker(name).is_file()
                    && self.def_matches_builtin(name)
                {
                    ensure_dir(self.bots_dir.join(name))?;
                    atomic_write(self.builtin_marker(name), b"")?;
                }
                if let Err(error) = remove_file_if_exists(&pending) {
                    tracing::warn!("内置角色 {name} 清理待重试标记失败: {error}");
                    errors.push(format!("{name}: 清理待重试标记失败: {error}"));
                }
                continue;
            }
            if self.custom_marker(name).is_file() {
                tracing::warn!(
                    "内置角色 {name} 存在显式自定义数据残留，跳过自动创建（清理后下次启动会重试）"
                );
                continue;
            }
            match self.restore_builtin(name, true) {
                Ok(()) => {
                    if let Err(error) = remove_file_if_exists(&pending) {
                        tracing::warn!("内置角色 {name} 清理待重试标记失败: {error}");
                        errors.push(format!("{name}: 清理待重试标记失败: {error}"));
                    }
                }
                Err(error) => {
                    tracing::warn!("内置角色 {name} 自动创建失败，保留待重试: {error}");
                    errors.push(format!("{name}: {error}"));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(StoreError::Other(format!(
                "部分内置角色初始化失败: {}",
                errors.join("；")
            )))
        }
    }

    fn is_real_def_file(path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let Some(raw) = std::fs::read_to_string(path).ok() else {
            return false;
        };
        let Ok(def) = toml::from_str::<BotDef>(&raw) else {
            return false;
        };
        def_fields_valid(&def)
    }

    fn seed_pending_marker(&self, name: &str) -> PathBuf {
        self.bots_dir.join(format!(".ai-berkshire-pending-{name}"))
    }

    // 来源标记跟随 bot 数据目录一起删除，避免把同名自建 bot 当作内置角色。
    fn builtin_marker(&self, name: &str) -> PathBuf {
        self.bots_dir.join(name).join(".builtin")
    }

    /// 显式“自定义来源”标记：只在同步收到 `Some(false)` 的内置同名定义时写入，
    /// 用来区分“用户明确改成自定义（即使内容恰好等于模板）”与“旧数据丢了 `.builtin`”。
    fn custom_marker(&self, name: &str) -> PathBuf {
        self.bots_dir.join(name).join(".custom")
    }

    fn is_builtin_name(name: &str) -> bool {
        BUILTIN_BOTS.iter().any(|(id, _)| *id == name)
    }

    /// 缺失/不可用定义但显式自定义（`.custom`）数据仍在的内置同名孤儿（供 UI 清理入口）。
    pub fn orphan_custom_builtins(&self) -> Result<BTreeMap<String, String>> {
        crate::memory::check_memory_path_kind(&self.bots_dir, true)?;
        let mut out = BTreeMap::new();
        for (name, source) in BUILTIN_BOTS {
            if !self.custom_marker(name).is_file() {
                continue;
            }
            let path = self.def_path(name)?;
            if Self::is_real_def_file(&path) {
                continue;
            }
            let title = toml::from_str::<BotDef>(source)
                .map(|def| def.title)
                .unwrap_or_else(|_| name.to_string());
            out.insert(name.to_string(), title);
        }
        Ok(out)
    }

    /// 清理缺失/不可用定义的内置同名显式自定义孤儿数据目录（需用户确认）。
    /// 只删除数据目录（含 `.custom`），不触碰定义路径也不改写 pending 标记（下次启动 seed 仍会补装）；
    /// 若定义路径是空目录则一并移除，非空目录报错要求手动处理。
    pub fn cleanup_orphan_custom(&self, name: &str) -> Result<bool> {
        crate::memory::check_memory_path_kind(&self.bots_dir, true)?;
        if !Self::is_builtin_name(name) || !self.custom_marker(name).is_file() {
            return Err(StoreError::Other("没有可清理的自定义残留".into()));
        }
        let path = self.def_path(name)?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if Self::is_real_def_file(&path) {
                    return Err(StoreError::Other(
                        "该智能体定义仍存在，不是可清理的孤儿残留".into(),
                    ));
                }
            }
            Ok(meta) if meta.is_dir() => {
                let empty = std::fs::read_dir(&path)
                    .map_err(StoreError::Io)?
                    .next()
                    .is_none();
                if !empty {
                    return Err(StoreError::Other(format!(
                        "bot 定义路径是目录且非空，请手动清理: {}",
                        path.display()
                    )));
                }
                std::fs::remove_dir(&path).map_err(StoreError::Io)?;
            }
            Ok(_) => {
                if Self::is_real_def_file(&path) {
                    return Err(StoreError::Other(
                        "该智能体定义仍存在，不是可清理的孤儿残留".into(),
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Io(e)),
        }
        // 先移除不可用的链接/特殊定义条目（失败时数据与 .custom 仍在，可重试清理）。
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                remove_def_entry(&path)?;
            } else if !meta.is_dir() && !meta.is_file() {
                remove_file_if_exists(&path)?;
            }
        }
        let data_dir = self.bots_dir.join(name);
        match std::fs::symlink_metadata(&data_dir) {
            Ok(meta) if meta.is_dir() && crate::memory::check_memory_path(&data_dir).is_ok() => {
                crate::memory::check_tree_no_links(&data_dir)?;
                // 先原子挪开数据目录，再复核定义仍不存在；并发新建定义则挪回且不删除数据。
                let mut trash = self.unique_sidecar(name, ".rclaw-orphan-");
                let mut free = false;
                for _ in 0..16 {
                    if std::fs::symlink_metadata(&trash).is_err() {
                        free = true;
                        break;
                    }
                    trash = self.unique_sidecar(name, ".rclaw-orphan-");
                }
                if !free {
                    return Err(StoreError::Other(format!(
                        "无法为 bot「{name}」生成唯一清理临时名"
                    )));
                }
                std::fs::rename(&data_dir, &trash).map_err(StoreError::Io)?;
                if Self::is_real_def_file(&path) {
                    if let Err(error) = std::fs::rename(&trash, &data_dir) {
                        let (kept, protected) = self.keep_manual_backup(name, &trash);
                        let warn = if protected {
                            ""
                        } else {
                            "；警告：无法写入保留标记，启动清理可能稍后删除该临时目录，请立即手动恢复"
                        };
                        return Err(StoreError::Other(format!(
                            "定义已存在，恢复数据目录失败（{}）: {error}；旧数据保留在 {}，请手动恢复{warn}",
                            data_dir.display(),
                            kept.display()
                        )));
                    }
                    return Err(StoreError::Other(
                        "定义已在清理期间创建，已取消清理并保留数据".into(),
                    ));
                }
                if let Err(error) = std::fs::remove_dir_all(&trash) {
                    // 尽量挪回原位置；失败则挪到不自动清理的 recover 名并给出路径。
                    match std::fs::rename(&trash, &data_dir) {
                        Ok(()) => Err(StoreError::Other(format!(
                            "清理自定义残留数据目录失败（已恢复原状，{}）: {error}",
                            data_dir.display()
                        ))),
                        Err(restore) => {
                            let (kept, protected) = self.keep_manual_backup(name, &trash);
                            let warn = if protected {
                                ""
                            } else {
                                "；警告：无法写入保留标记，启动清理可能稍后删除该临时目录，请立即手动处理"
                            };
                            Err(StoreError::Other(format!(
                                "清理自定义残留数据目录失败（{}）: {error}；恢复原位置也失败: {restore}，请在 {} 手动处理{warn}",
                                data_dir.display(),
                                kept.display()
                            )))
                        }
                    }
                } else {
                    Ok(true)
                }
            }
            Ok(_) => Err(StoreError::Other(format!(
                "bot 数据路径不是普通目录，拒绝清理: {}",
                data_dir.display()
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(StoreError::Io(e)),
        }
    }

    fn def_matches_builtin(&self, name: &str) -> bool {
        let Ok(path) = self.def_path(name) else {
            return false;
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return false;
        };
        let Ok(def) = toml::from_str::<BotDef>(&raw) else {
            return false;
        };
        def_matches_builtin(name, &def)
    }

    /// 记忆面板不能经链接读写另一位 bot 或主控的数据。允许尚未生成的目录和文件。
    pub fn check_memory_paths(&self, name: &str) -> Result<()> {
        self.def_path(name)?;
        crate::memory::check_memory_path_kind(&self.bots_dir, true)?;
        let bot = self.bots_dir.join(name);
        crate::memory::check_memory_path_kind(&bot, true)?;
        crate::memory::MemoryStore::new(crate::fs::Layout::new(bot.clone())).check_paths()
    }

    /// 仅列出可重置的内置角色和可重新添加的空位。
    pub fn builtin_templates(&self) -> Result<BTreeMap<String, String>> {
        let mut templates = BTreeMap::new();
        for (name, source) in BUILTIN_BOTS {
            let path = self.def_path(name)?;
            // 显式自定义来源（即使定义缺失/内容等于模板）不提供内置恢复入口。
            if self.custom_marker(name).is_file() {
                continue;
            }
            // 存在的路径只有在目标为普通文件时才提供恢复入口（目录/指向目录的链接不可恢复，
            // 不给死按钮）；悬空 symlink 的 try_exists 为 false，保留修复入口。
            if path.try_exists()? {
                let file_target = std::fs::metadata(&path).is_ok_and(|meta| meta.is_file());
                if !file_target {
                    continue;
                }
                if !self.builtin_marker(name).is_file()
                    && !self.def_matches_builtin(name)
                    && Self::is_real_def_file(&path)
                {
                    continue;
                }
            }
            let def: BotDef =
                toml::from_str(source).map_err(|e| StoreError::Other(e.to_string()))?;
            templates.insert(name.to_string(), def.title);
        }
        Ok(templates)
    }

    /// 重建/修复内置定义。
    ///
    /// - 定义文件已存在（损坏、链接、内置来源或与模板一致）：只重写定义与来源标记，
    ///   **保留**现有数据目录/记忆（修复不应造成数据丢失）；
    /// - 定义文件不存在（删除后重新添加）：安全清理残留数据目录（旧记忆/旧标记），
    ///   再创建全新内置角色。
    pub fn restore_builtin(&self, name: &str, recreate: bool) -> Result<()> {
        let (_, source) = BUILTIN_BOTS
            .iter()
            .find(|(id, _)| *id == name)
            .ok_or_else(|| StoreError::Other("没有对应的内置模板".into()))?;
        let path = self.def_path(name)?;
        let marker = self.builtin_marker(name);
        if !recreate {
            self.check_restore_builtin(name)?;
            // 先补来源标记再写定义：标记写入失败时配置仍保持原样。
            if !marker.is_file() {
                ensure_dir(self.bots_dir.join(name))?;
                atomic_write(&marker, b"")?;
            }
            return atomic_write(&path, source.as_bytes());
        }
        crate::memory::check_memory_path_kind(&self.bots_dir, true)?;
        let bot_dir = self.bots_dir.join(name);
        let path_meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(StoreError::Io(e)),
        };
        if let Some(meta) = &path_meta {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                return Err(StoreError::Other("bot 定义路径是目录，无法重建".into()));
            }
            let is_link = crate::memory::check_memory_path(&path).is_err();
            let is_valid_custom = if is_link || !Self::is_real_def_file(&path) {
                false
            } else {
                match std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|raw| toml::from_str::<BotDef>(&raw).ok())
                {
                    Some(def) => !def_matches_builtin(name, &def),
                    None => false,
                }
            };
            let explicit_custom = self.custom_marker(name).is_file();
            if explicit_custom || (is_valid_custom && !marker.is_file()) {
                return Err(StoreError::Other(format!(
                    "同名自定义智能体已存在，不能覆盖: {name}"
                )));
            }
            // 修复已有定义：不删除数据目录；只确认写入目标（数据目录/标记/定义）
            // 安全可写。数据目录里的坏布局留给用户修复或记忆面板处理。
            match std::fs::symlink_metadata(&bot_dir) {
                Ok(meta) if meta.is_dir() && crate::memory::check_memory_path(&bot_dir).is_ok() => {
                }
                Ok(_) => {
                    return Err(StoreError::Other(format!(
                        "bot 数据路径不是普通目录，无法写入来源标记: {}",
                        bot_dir.display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    ensure_dir(&bot_dir)?;
                }
                Err(e) => return Err(StoreError::Io(e)),
            }
            crate::memory::check_memory_path_kind(&marker, false)?;
            if is_link {
                // 覆盖链接条目本身（不跟随目标），再写入模板。
                remove_def_entry(&path)?;
                atomic_create_private(&path, source.as_bytes())?;
            } else {
                atomic_write(&path, source.as_bytes())?;
            }
            atomic_write(&marker, b"")?;
            remove_file_if_exists(&self.custom_marker(name))?;
            return Ok(());
        }
        // 定义缺失但数据目录仍带显式自定义来源：不能静默清掉自定义重建内置。
        if self.custom_marker(name).is_file() {
            return Err(StoreError::Other(format!(
                "同名显式自定义智能体的数据仍在，不能覆盖重建: {name}（如需重建请先删除目录 {}）",
                bot_dir.display()
            )));
        }
        // 定义缺失：清理残留数据目录。先递归确认树里没有链接/junction，防止
        // remove_dir_all 越界；随后新建模板定义与标记。
        crate::memory::check_tree_no_links(&bot_dir)?;
        match std::fs::symlink_metadata(&bot_dir) {
            Ok(meta) if meta.is_dir() => {
                std::fs::remove_dir_all(&bot_dir).map_err(|e| {
                    StoreError::Other(format!(
                        "清理旧 bot 数据目录失败（{}）: {e}",
                        bot_dir.display()
                    ))
                })?;
            }
            Ok(_) => {
                return Err(StoreError::Other(format!(
                    "bot 数据路径不是目录，无法重建: {}",
                    bot_dir.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Io(e)),
        }
        ensure_dir(bot_dir.join("memory"))?;
        atomic_create_private(&path, source.as_bytes())?;
        atomic_write(&marker, b"")?;
        remove_file_if_exists(&self.custom_marker(name))?;
        Ok(())
    }

    /// 恢复默认配置的前置校验（只读）：必须是已安装的内置角色且定义文件存在。
    pub fn check_restore_builtin(&self, name: &str) -> Result<()> {
        if !BUILTIN_BOTS.iter().any(|(id, _)| *id == name) {
            return Err(StoreError::Other("没有对应的内置模板".into()));
        }
        let path = self.def_path(name)?;
        let corrupt_file = path.is_file() && !Self::is_real_def_file(&path);
        let is_builtin = !self.custom_marker(name).is_file()
            && (self.builtin_marker(name).is_file()
                || self.def_matches_builtin(name)
                || corrupt_file);
        if !is_builtin || !path.is_file() {
            return Err(StoreError::Other("只能恢复已安装的内置智能体".into()));
        }
        Ok(())
    }

    fn def_path(&self, name: &str) -> Result<PathBuf> {
        // 保留名单独报错：对用户而言 "user" 之类看起来完全合法，
        // 笼统的「非法名」会误导排查方向。
        if RESERVED_BOT_NAMES.contains(&name) {
            return Err(StoreError::InvalidPath(format!(
                "「{name}」是保留名，不可用作 bot 名"
            )));
        }
        if !is_valid_bot_name(name) {
            return Err(StoreError::InvalidPath(format!("非法 bot 名: {name}")));
        }
        Ok(self.bots_dir.join(format!("{name}.toml")))
    }

    /// 列出全部 bot（按名排序）。单个文件损坏时跳过并告警，不影响其余。
    pub fn list(&self) -> Vec<(String, BotDef)> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.bots_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // 文件名即 bot 名（chat_id 前缀与数据目录名）：非法名字的散落文件
            // 直接跳过——例如 "..toml" 会让 persona 解析到 agent 根目录。
            if !is_valid_bot_name(stem) {
                tracing::warn!("跳过非法名字的 bot 定义文件 {}: {stem}", path.display());
                continue;
            }
            match std::fs::read_to_string(&path)
                .map_err(StoreError::Io)
                .and_then(|s| {
                    toml::from_str::<BotDef>(&s).map_err(|e| StoreError::Other(e.to_string()))
                }) {
                Ok(def) if def_fields_valid(&def) => out.push((stem.to_string(), def)),
                Ok(_) => tracing::warn!("跳过字段不合规的 bot 定义 {}", path.display()),
                Err(e) => tracing::warn!("跳过无法解析的 bot 定义 {}: {e}", path.display()),
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// 读取单个 bot。
    pub fn get(&self, name: &str) -> Result<BotDef> {
        let path = self.def_path(name)?;
        let raw = std::fs::read_to_string(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => StoreError::Other(format!("bot 不存在: {name}")),
            _ => StoreError::Io(e),
        })?;
        toml::from_str(&raw).map_err(|e| StoreError::Other(format!("bot 定义解析失败: {e}")))
    }

    /// 创建 / 覆盖保存 bot 定义，并确保其数据目录存在。
    /// `title` 与 `persona` 去空白后必须非空；`denied_tools` 去重。
    pub fn save(&self, name: &str, mut def: BotDef) -> Result<()> {
        def.title = def.title.trim().to_string();
        def.description = def.description.trim().to_string();
        def.persona = def.persona.trim().to_string();
        if def.title.is_empty() {
            return Err(StoreError::Definition("bot 显示名不能为空".into()));
        }
        if def.title.chars().count() > 32 {
            return Err(StoreError::Definition("bot 显示名超过 32 字符".into()));
        }
        if def.description.chars().count() > 120 {
            return Err(StoreError::Definition("bot 职责描述超过 120 字符".into()));
        }
        if def.persona.is_empty() {
            return Err(StoreError::Definition("bot persona 不能为空".into()));
        }
        def.denied_tools.sort();
        def.denied_tools.dedup();
        // 校验 provider 名非空字符串（存在性由装配层对配置校验）。
        if let Some(p) = def.provider.as_deref() {
            if p.trim().is_empty() {
                def.provider = None;
            }
        }

        if def.provider.is_none() && (def.model.is_some() || def.effort.is_some()) {
            return Err(StoreError::Definition(
                "指定模型或思考档位须选择 provider".into(),
            ));
        }

        let path = self.def_path(name)?;
        // 已有定义路径必须是普通文件或不存在（链接/目录拒绝），并完整快照原字节供失败回滚。
        crate::memory::check_memory_path_kind(&path, false)?;
        let prev_def = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => Some(std::fs::read(&path)?),
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(StoreError::Io(e)),
        };
        let had_valid_def = prev_def
            .as_ref()
            .and_then(|raw| std::str::from_utf8(raw).ok())
            .and_then(|raw| toml::from_str::<BotDef>(raw).ok())
            .is_some();
        let matches = def_matches_builtin(name, &def);
        let custom = self.custom_marker(name).is_file();
        let marker = self.builtin_marker(name);
        // 序列化与标记可写性预检都放到任何目录/文件写入之前。
        let body = toml::to_string_pretty(&def)
            .map_err(|e| StoreError::Definition(format!("bot 定义序列化失败: {e}")))?;
        let had_marker = marker.is_file();
        let mut removed_marker = false;
        if matches {
            if custom {
                remove_file_if_exists(&marker)?;
                removed_marker = had_marker;
            } else {
                // 不依赖 is_file：marker 为 symlink/目录等类型也要在写定义前拒绝。
                crate::memory::check_memory_path_kind(&marker, false)?;
            }
        } else if !had_valid_def {
            remove_file_if_exists(&marker)?;
            removed_marker = had_marker;
        }
        let write_result = (|| -> Result<()> {
            ensure_dir(&self.bots_dir)?;
            ensure_dir(self.bots_dir.join(name).join("memory"))?;
            atomic_write(&path, body.as_bytes())?;
            // 内置来源标记：内容与内置模板一致（例如同步落地）时补记；显式自定义来源
            // 保持自定义，新建同名自定义 bot 时已在写定义前清掉残留旧标记。
            if matches && !custom && !marker.is_file() {
                if let Err(error) = atomic_write(&marker, b"") {
                    // 定义已写、marker 写失败：回滚定义到写入前状态。
                    match &prev_def {
                        Some(bytes) => {
                            if let Err(rollback) = atomic_write(&path, bytes) {
                                tracing::warn!("本地保存回滚定义失败: {rollback}");
                            }
                        }
                        None => {
                            if let Err(rollback) = remove_file_if_exists(&path) {
                                tracing::warn!("本地保存清理新定义失败: {rollback}");
                            }
                        }
                    }
                    return Err(error);
                }
            }
            Ok(())
        })();
        if let Err(error) = write_result {
            if removed_marker {
                if let Err(rollback) = restore_marker(&self.bots_dir.join(name), &marker, true) {
                    tracing::warn!("本地保存 bot 失败后恢复来源标记也失败: {rollback}");
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// 当前 bot 是否带内置来源。同步发布时作为来源信息。
    ///
    /// 优先级：显式自定义来源（`.custom`）→ 自定义；内置来源（`.builtin`）→ 内置；
    /// 两者都没有（旧数据）才回退到模板内容匹配。
    pub fn is_builtin_role(&self, name: &str) -> bool {
        if self.custom_marker(name).is_file() {
            return false;
        }
        self.builtin_marker(name).is_file() || self.def_matches_builtin(name)
    }

    /// 多端同步落地远端定义（[`crate::BotStore::save`] 的同步变体）。
    ///
    /// `builtin` 是远端携带的来源：`Some(true)` 保留/补记内置来源（含用户编辑过的
    /// 内置角色）；`Some(false)` 明确的自定义覆盖清掉旧标记并记显式自定义来源；
    /// `None`（旧版本发送方无来源字段）沿用内容匹配/现有标记的兼容行为。
    ///
    /// 先校验目录/标记路径无链接；定义写成功后若标记写入/删除失败，会回滚定义与
    /// 标记到改动前状态再返回错误，避免本地来源状态与已落盘定义不一致。
    /// 已有链接定义路径不会被覆盖（按路径非法在本地修复后重试）。
    pub fn save_synced(&self, name: &str, def: BotDef, builtin: Option<bool>) -> Result<()> {
        let path = self.def_path(name)?;
        let bot_dir = self.bots_dir.join(name);
        let marker = self.builtin_marker(name);
        let custom_marker = self.custom_marker(name);
        crate::memory::check_memory_path_kind(&self.bots_dir, true)?;
        crate::memory::check_memory_path_kind(&bot_dir, true)?;
        crate::memory::check_memory_path_kind(&bot_dir.join("memory"), true)?;
        crate::memory::check_memory_path_kind(&path, false)?;
        // 标记路径只拒绝链接；若是目录等类型，留给写/删步骤失败后统一回滚。
        crate::memory::check_memory_path(&marker)?;
        crate::memory::check_memory_path(&custom_marker)?;
        let prev_def = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => Some(std::fs::read(&path)?),
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(StoreError::Io(e)),
        };
        let prev_marker = marker.is_file();
        let prev_custom = custom_marker.is_file();
        let matches = def_matches_builtin(name, &def);
        if let Err(error) = self.save(name, def) {
            // Definition 是保存前校验/序列化失败，尚未写任何文件：不回滚（避免无谓重写）。
            if !matches!(error, StoreError::Definition(_)) {
                if let Err(rollback) = self.rollback_bot_files(
                    &path,
                    &bot_dir,
                    &marker,
                    &custom_marker,
                    prev_def.as_deref(),
                    prev_marker,
                    prev_custom,
                ) {
                    tracing::warn!("同步保存 bot「{name}」失败后回滚也失败: {rollback}");
                }
            }
            return Err(error);
        }
        let want_marker = match builtin {
            Some(flag) => flag,
            // 旧版本 None：模板匹配时补内置来源，但不覆盖显式自定义来源。
            None => matches && !custom_marker.is_file(),
        };
        let marker_result = (|| -> Result<()> {
            if want_marker {
                if !marker.is_file() {
                    atomic_write(&marker, b"")?;
                }
                remove_file_if_exists(&custom_marker)?;
            } else if builtin == Some(false) {
                remove_file_if_exists(&marker)?;
                if Self::is_builtin_name(name) && !custom_marker.is_file() {
                    atomic_write(&custom_marker, b"")?;
                }
            } else if custom_marker.is_file() {
                // 旧端 None 遇到显式自定义：保留自定义来源，顺手清掉残留的 .builtin。
                remove_file_if_exists(&marker)?;
            }
            Ok(())
        })();
        if let Err(error) = marker_result {
            if let Err(rollback) = self.rollback_bot_files(
                &path,
                &bot_dir,
                &marker,
                &custom_marker,
                prev_def.as_deref(),
                prev_marker,
                prev_custom,
            ) {
                tracing::warn!("同步保存 bot「{name}」标记失败后回滚也失败: {rollback}");
            }
            return Err(error);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn rollback_bot_files(
        &self,
        path: &Path,
        bot_dir: &Path,
        marker: &Path,
        custom_marker: &Path,
        prev_def: Option<&[u8]>,
        prev_marker: bool,
        prev_custom: bool,
    ) -> Result<()> {
        match prev_def {
            Some(bytes) => atomic_write(path, bytes)?,
            None => match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Io(e)),
            },
        }
        restore_marker(bot_dir, marker, prev_marker)?;
        restore_marker(bot_dir, custom_marker, prev_custom)
    }

    /// 删除 bot 定义与其数据目录。返回是否真的删除了（定义与数据目录都不存在 = false）。
    ///
    /// 定义先原子挪到同目录 `.rclaw-deleting-<name>.*` 临时名（可删除性预检 + 可回滚），
    /// 再删数据目录；数据目录清理失败时把定义挪回原位并报错，避免“数据已删、定义仍在”
    /// 的半删除状态。清理历史遗留 trash 在下次对同名调用 delete 时进行。
    pub fn delete(&self, name: &str) -> Result<bool> {
        self.delete_inner(name, true, None)
    }

    /// 远端删除只能保留或归档数据目录，不可递归删除本机文件。
    pub fn delete_synced(&self, name: &str, archive: Option<&Path>) -> Result<bool> {
        self.delete_inner(name, archive.is_some(), archive)
    }

    fn delete_inner(&self, name: &str, remove_data: bool, archive: Option<&Path>) -> Result<bool> {
        crate::memory::check_memory_path_kind(&self.bots_dir, true)?;
        let path = self.def_path(name)?;
        let def_exists = match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.is_dir() {
                    return Err(StoreError::Other(format!(
                        "bot 定义路径是目录，拒绝删除: {}",
                        path.display()
                    )));
                }
                if meta.file_type().is_symlink()
                    && std::fs::metadata(&path).is_ok_and(|target| target.is_dir())
                {
                    return Err(StoreError::Other(format!(
                        "bot 定义路径是指向目录的链接，拒绝删除: {}",
                        path.display()
                    )));
                }
                #[cfg(windows)]
                if meta.permissions().readonly() {
                    return Err(StoreError::Other(format!(
                        "bot 定义文件只读，无法删除: {}",
                        path.display()
                    )));
                }
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(StoreError::Io(e)),
        };
        let data_dir = self.bots_dir.join(name);
        let data_exists = match std::fs::symlink_metadata(&data_dir) {
            Ok(meta) if meta.is_dir() && crate::memory::check_memory_path(&data_dir).is_ok() => {
                // 删除前递归确认目录树内没有符号链接/Windows 目录联接，防止 remove_dir_all
                // 越出 bot 自己的数据目录。
                crate::memory::check_tree_no_links(&data_dir)?;
                true
            }
            Ok(_) => {
                return Err(StoreError::Other(format!(
                    "bot 数据路径不是普通目录，拒绝删除: {}",
                    data_dir.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(StoreError::Io(e)),
        };
        if !def_exists && !data_exists {
            let cleaned = self.cleanup_stale_trash(name)?;
            return Ok(cleaned);
        }
        let trash = if def_exists {
            // 定义原子挪开：既探测目录可写/定义可删，也保留数据删除失败时的回滚能力。
            let mut trash = self.trash_path(name);
            let mut free = false;
            for _ in 0..16 {
                if std::fs::symlink_metadata(&trash).is_err() {
                    free = true;
                    break;
                }
                trash = self.trash_path(name);
            }
            if !free {
                return Err(StoreError::Other(format!(
                    "无法为 bot「{name}」生成唯一删除临时名"
                )));
            }
            std::fs::rename(&path, &trash).map_err(|e| {
                StoreError::Other(format!("无法删除 bot 定义（{}）: {e}", path.display()))
            })?;
            Some(trash)
        } else {
            None
        };
        if data_exists && remove_data {
            let removed = if let Some(dest) = archive {
                std::fs::rename(&data_dir, dest)
            } else {
                std::fs::remove_dir_all(&data_dir)
            };
            if let Err(error) = removed {
                if let Some(trash) = &trash {
                    if let Err(restore) = std::fs::rename(trash, &path) {
                        // 恢复失败：把唯一定义备份挪到不自动清理的 recover 名，避免后续清理误删。
                        let mut recover = self.recover_path(name);
                        for _ in 0..16 {
                            if std::fs::symlink_metadata(&recover).is_err() {
                                break;
                            }
                            recover = self.recover_path(name);
                        }
                        let kept = if std::fs::symlink_metadata(&recover).is_err()
                            && std::fs::rename(trash, &recover).is_ok()
                        {
                            recover
                        } else {
                            trash.clone()
                        };
                        return Err(StoreError::Other(format!(
                            "删除 bot 数据目录失败（{}）: {error}（数据目录可能已部分清理）；\
                             恢复定义也失败: {restore}；原定义保留在 {}，请手动恢复",
                            data_dir.display(),
                            kept.display()
                        )));
                    }
                }
                return Err(StoreError::Other(format!(
                    "删除 bot 数据目录失败（{}）: {error}（数据目录可能已部分清理）",
                    data_dir.display()
                )));
            }
            if !def_exists {
                let _ = self.cleanup_stale_trash(name)?;
            }
        }
        if let Some(trash) = trash {
            if let Err(error) = std::fs::remove_file(&trash) {
                return Err(StoreError::Other(format!(
                    "bot 已删除，但清理定义临时文件失败（{}）: {error}；重试删除会自动清理",
                    trash.display()
                )));
            }
        }
        Ok(true)
    }

    fn trash_path(&self, name: &str) -> PathBuf {
        self.unique_sidecar(name, ".rclaw-deleting-")
    }

    fn recover_path(&self, name: &str) -> PathBuf {
        self.unique_sidecar(name, ".rclaw-recover-")
    }

    /// 失败时保留唯一数据备份：优先改名为不自动清理的 `.rclaw-recover-*`；
    /// 改名失败则写 `.rclaw-keep-<name>` 让启动清理跳过该 `.rclaw-orphan-*`。
    fn keep_manual_backup(&self, name: &str, trash: &Path) -> (PathBuf, bool) {
        let mut recover = self.recover_path(name);
        for _ in 0..16 {
            if std::fs::symlink_metadata(&recover).is_err() {
                break;
            }
            recover = self.recover_path(name);
        }
        if std::fs::symlink_metadata(&recover).is_err() && std::fs::rename(trash, &recover).is_ok()
        {
            return (recover, true);
        }
        let keep = self.keep_marker_path(trash);
        let saved = ensure_dir(&self.bots_dir)
            .and_then(|()| atomic_write(&keep, b""))
            .is_ok();
        (trash.to_path_buf(), saved)
    }

    fn keep_marker_path(&self, trash: &Path) -> PathBuf {
        let fname = trash
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.bots_dir.join(format!(".rclaw-keep-{fname}"))
    }

    fn unique_sidecar(&self, name: &str, kind: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        // bot 名不允许 '.'，用 '.' 分隔名字与后缀避免 "a" 清理前缀误命中 "a-b"。
        self.bots_dir.join(format!(
            "{kind}{name}.{}.{}.{seq}",
            std::process::id(),
            crate::db::now_ms()
        ))
    }

    /// 清理该名字历史删除残留的 trash（仅 `!def_exists && !data_exists` 时调用）：
    /// 只匹配 `.<name>.` 边界，避免误删更长名字的 bot；返回是否清理了任意文件。
    fn cleanup_stale_trash(&self, name: &str) -> Result<bool> {
        let prefix = format!(".rclaw-deleting-{name}.");
        let entries = match std::fs::read_dir(&self.bots_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(StoreError::Io(e)),
        };
        let mut cleaned = false;
        for entry in entries {
            let entry = entry.map_err(StoreError::Io)?;
            if !entry.file_name().to_string_lossy().starts_with(&prefix) {
                continue;
            }
            let meta = match std::fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(StoreError::Io(e)),
            };
            if meta.is_file() || meta.file_type().is_symlink() {
                remove_file_if_exists(&entry.path())?;
                cleaned = true;
            }
        }
        Ok(cleaned)
    }

    /// 启动时清理进程崩溃/失败遗留的 `.rclaw-orphan-*` 临时数据目录。
    fn cleanup_stale_orphan_dirs(&self) {
        if crate::memory::check_memory_path_kind(&self.bots_dir, true).is_err() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&self.bots_dir) else {
            return;
        };
        let stale_after = std::time::Duration::from_secs(300);
        for entry in entries.flatten() {
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rclaw-orphan-")
            {
                continue;
            }
            let keep_marker = self.keep_marker_path(&entry.path());
            match keep_marker.try_exists() {
                Ok(true) => {
                    tracing::warn!(
                        "{} 标记为手动恢复备份，跳过启动清理",
                        entry.path().display()
                    );
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(
                        "无法检查保留标记（{}），保守跳过启动清理: {error}",
                        keep_marker.display()
                    );
                    continue;
                }
            }
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            // 只清理足够旧的残留，避免误删另一进程正在进行的清理临时目录。
            let stale = meta
                .modified()
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= stale_after);
            if !stale {
                continue;
            }
            let result = if meta.is_dir() {
                if crate::memory::check_memory_path(&path).is_err()
                    || crate::memory::check_tree_no_links(&path).is_err()
                {
                    tracing::warn!(
                        "遗留孤儿临时目录含链接/异常布局，跳过自动清理: {}",
                        path.display()
                    );
                    continue;
                }
                std::fs::remove_dir_all(&path)
            } else if meta.is_file() || meta.file_type().is_symlink() {
                remove_file_if_exists(&path).map_err(|e| std::io::Error::other(e.to_string()))
            } else {
                tracing::warn!("遗留孤儿临时路径类型异常，跳过自动清理: {}", path.display());
                continue;
            };
            if let Err(error) = result {
                tracing::warn!(
                    "清理遗留孤儿数据临时目录失败（{}）: {error}",
                    path.display()
                );
            }
        }
        // 清理已无对应临时备份的旧保留标记（用户手动恢复/删除备份后的生命周期收口）。
        if let Ok(entries) = std::fs::read_dir(&self.bots_dir) {
            for entry in entries.flatten() {
                let fname = entry.file_name();
                let mask = fname.to_string_lossy().to_string();
                let Some(orphan_name) = mask.strip_prefix(".rclaw-keep-") else {
                    continue;
                };
                if !orphan_name.starts_with(".rclaw-orphan-") {
                    continue;
                }
                let orphan = self.bots_dir.join(orphan_name);
                match orphan.try_exists() {
                    Ok(false) => {
                        let _ = remove_file_if_exists(&entry.path());
                    }
                    Ok(true) => {}
                    Err(error) => tracing::warn!(
                        "检查保留标记对应的临时备份失败（{}）: {error}",
                        orphan.display()
                    ),
                }
            }
        }
    }
}

fn def_fields_valid(def: &BotDef) -> bool {
    let title = def.title.trim();
    let description = def.description.trim();
    let persona = def.persona.trim();
    !title.is_empty()
        && title.chars().count() <= 32
        && description.chars().count() <= 120
        && !persona.is_empty()
        && ((def.model.is_none() && def.effort.is_none())
            || def
                .provider
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty()))
}

fn remove_def_entry(path: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(StoreError::Io(e)),
    };
    if meta.file_type().is_symlink() || meta.is_file() {
        #[cfg(windows)]
        if meta.file_type().is_symlink()
            && std::fs::metadata(path).is_ok_and(|target| target.is_dir())
        {
            return std::fs::remove_dir(path).map_err(StoreError::Io);
        }
        let first = std::fs::remove_file(path);
        if first.is_err() && meta.file_type().is_symlink() {
            // Windows 上悬空目录 symlink 的 metadata 可能失败，回退按目录链接删除。
            if std::fs::remove_dir(path).is_ok() {
                return Ok(());
            }
        }
        return first.map_err(StoreError::Io);
    }
    if !meta.is_dir() {
        return remove_file_if_exists(path);
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StoreError::Io(e)),
    }
}

fn restore_marker(bot_dir: &Path, marker: &Path, existed: bool) -> Result<()> {
    if existed {
        if !marker.is_file() {
            ensure_dir(bot_dir)?;
            atomic_write(marker, b"")?;
        }
    } else if marker.is_file() {
        remove_file_if_exists(marker)?;
    }
    Ok(())
}

fn builtin_template_def(name: &str) -> Option<BotDef> {
    let (_, source) = BUILTIN_BOTS.iter().find(|(id, _)| *id == name)?;
    toml::from_str(source).ok()
}

fn normalized_def(mut def: BotDef) -> BotDef {
    def.title = def.title.trim().to_string();
    def.description = def.description.trim().to_string();
    def.persona = def.persona.trim().to_string();
    def.denied_tools.sort();
    def.denied_tools.dedup();
    if def.provider.as_deref().is_some_and(|p| p.trim().is_empty()) {
        def.provider = None;
    }
    def
}

fn def_matches_builtin(name: &str, def: &BotDef) -> bool {
    let Some(template) = builtin_template_def(name) else {
        return false;
    };
    let a = normalized_def(def.clone());
    let b = normalized_def(template);
    a.title == b.title
        && a.description == b.description
        && a.persona == b.persona
        && a.provider == b.provider
        && a.model == b.model
        && a.effort == b.effort
        && a.denied_tools == b.denied_tools
}

// ---------------------------------------------------------------------------
// 群聊房间
// ---------------------------------------------------------------------------

/// 房间日志上限（超出丢最旧，seq 保持单调不减）。
pub const GROUP_LOG_MAX_LINES: usize = 500;
/// 活动流上限。
pub const GROUP_ACTIVITY_MAX: usize = 200;

/// 群聊上限（对齐 Hermes Bot Mode 的有界协调面板）。
pub const GROUP_MIN_MEMBERS: usize = 2;
pub const GROUP_MAX_MEMBERS: usize = 6;

/// 一条房间消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupLine {
    /// 单调递增序号（水位线锚点）。
    pub seq: u64,
    /// 发言者：`"user"` / `"bot:<name>"` / `"web:<canonical>"`。
    pub who: String,
    pub text: String,
    /// unix 秒。
    pub ts: i64,
    /// 可信来源（服务端 `push_line` 按 who 写入；投影只认这个字段，
    /// 不把正文里伪造的 `用户：` / `@名字` 当来源，§21.4/§27.6）。
    #[serde(default)]
    pub source: String,
}

/// 一条活动流记录（非发言类事件：排队/工作/弃权/收敛/超时等）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupActivity {
    pub ts: i64,
    /// 事件类型：queued / working / passed / settled / capped / failed / timeout。
    pub kind: String,
    /// 相关成员（bot 名；群级事件为空）。
    #[serde(default)]
    pub who: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// 旧版群聊的网页成员，仅用于历史读取与跨版本同步。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebMember {
    /// 厂商 id（`WebVendor::id()`）。
    pub vendor: String,
    /// canonical 模型 id（`<vendor>/<encoded>`）。
    pub model: String,
    /// 房间显示名（房内唯一，支持 Unicode）。
    pub label: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub search: bool,
}

impl WebMember {
    /// 成员 id：`web:<canonical>`。
    pub fn member_id(&self) -> String {
        format!("web:{}", self.model)
    }
}

/// 群聊房间（`agent/bots/groups/<id>.json`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupRoom {
    pub id: String,
    pub name: String,
    /// 房间实例身份（§4.4，R15 P1-06）：创建时生成、跨保存保留；删除后新房间
    /// 重新生成。与 version 一起证明「仍是同一例」，旧 JSON 恢复不能冒用。
    #[serde(default)]
    pub instance_id: String,
    /// 单调版本号（§4.4）：每次 CAS 保存 +1，`0` 仅存在于尚未落盘的新房间。
    /// 陈旧快照的保存会因版本不匹配被拒绝（防删除后旧快照复活）。
    #[serde(default)]
    pub version: u64,
    /// 成员 bot 名（2..=6，创建时校验）。
    pub members: Vec<String>,
    /// 仅保留旧房间的网页成员，供历史展示和同步。
    #[serde(default)]
    pub web_members: Vec<WebMember>,
    pub created_ts: i64,
    /// 下一条消息的 seq。
    #[serde(default)]
    pub next_seq: u64,
    /// 是否有编排正在进行（用户发送后、收敛/封顶前为 true）。
    #[serde(default)]
    pub running: bool,
    /// 当前运行的唯一标记（总结/编排的所有权见证；空 = 无运行）。收尾清理只在
    /// 标记仍是自己这一次运行时执行（R15 P1-07）。
    #[serde(default)]
    pub run_marker: String,
    /// 房间日志（有界）。
    #[serde(default)]
    pub lines: Vec<GroupLine>,
    /// 每成员已读水位线（seq；增量 = 水位线之后的消息）。
    #[serde(default)]
    pub watermarks: BTreeMap<String, u64>,
    /// 活动流（有界）。
    #[serde(default)]
    pub activities: Vec<GroupActivity>,
    /// 尚未随版本保存归档的已移出热窗口旧行（不落盘；保存成功后才清空）。
    #[serde(skip)]
    pub pending_evicted: Vec<GroupLine>,
}

impl GroupRoom {
    /// 创建新房间（校验成员数与成员名）。
    /// 房间 id/名的共同校验（新建路径与纯 web 房间共用）。
    fn validate_room_header(id: &str, name: &str) -> Result<String> {
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 40 {
            return Err(StoreError::Other("群聊名须为 1..=40 字符".into()));
        }
        Ok(name.to_string())
    }

    pub fn new(id: &str, name: &str, members: Vec<String>, created_ts: i64) -> Result<Self> {
        let name = Self::validate_room_header(id, name)?;
        let members: Vec<String> = members.into_iter().map(|m| m.trim().to_string()).collect();
        if members.iter().any(|m| !is_valid_bot_name(m)) {
            return Err(StoreError::Other("群成员名非法".into()));
        }
        if members.len() < GROUP_MIN_MEMBERS || members.len() > GROUP_MAX_MEMBERS {
            return Err(StoreError::Other(format!(
                "群成员数须在 {GROUP_MIN_MEMBERS}..={GROUP_MAX_MEMBERS}"
            )));
        }
        if members
            .iter()
            .any(|m| members.iter().filter(|x| x == &m).count() > 1)
        {
            return Err(StoreError::Other("群成员不得重复".into()));
        }
        Ok(GroupRoom {
            id: id.to_string(),
            name: name.to_string(),
            instance_id: new_room_instance_id(),
            version: 0,
            members,
            web_members: Vec::new(),
            created_ts,
            next_seq: 1,
            running: false,
            run_marker: String::new(),
            lines: Vec::new(),
            watermarks: BTreeMap::new(),
            activities: Vec::new(),
            pending_evicted: Vec::new(),
        })
    }

    /// 导入旧版同步数据时还原网页成员；新建群聊使用 GroupRoom::new。
    pub fn new_with_web(
        id: &str,
        name: &str,
        members: Vec<String>,
        web_members: Vec<WebMember>,
        created_ts: i64,
    ) -> Result<Self> {
        // 统一构造：人数 2..=6 只按「bot + web 总数」校验（1 bot + 1 web 合法，
        // 纯 web 也合法）；bot 名本身仍逐条校验合法性与唯一性。
        let name = Self::validate_room_header(id, name)?;
        let members: Vec<String> = members.into_iter().map(|m| m.trim().to_string()).collect();
        if members.iter().any(|member| !is_valid_bot_name(member)) {
            return Err(StoreError::Other("群成员名非法".into()));
        }
        if members
            .iter()
            .any(|member| members.iter().filter(|other| *other == member).count() > 1)
        {
            return Err(StoreError::Other("群成员不得重复".into()));
        }
        let mut room = GroupRoom {
            id: id.to_string(),
            name,
            instance_id: new_room_instance_id(),
            version: 0,
            members,
            web_members: Vec::new(),
            created_ts,
            next_seq: 1,
            running: false,
            run_marker: String::new(),
            lines: Vec::new(),
            watermarks: BTreeMap::new(),
            activities: Vec::new(),
            pending_evicted: Vec::new(),
        };
        let total = room.members.len() + web_members.len();
        if !(GROUP_MIN_MEMBERS..=GROUP_MAX_MEMBERS).contains(&total) {
            return Err(StoreError::Other(format!(
                "群成员数（bot + 免费模型）须在 {GROUP_MIN_MEMBERS}..={GROUP_MAX_MEMBERS}"
            )));
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut labels = std::collections::BTreeSet::new();
        for member in &room.members {
            ids.insert(format!("bot:{member}"));
            labels.insert(member.to_lowercase());
        }
        let web_members: Vec<WebMember> = web_members
            .into_iter()
            .map(|mut member| {
                member.label = member.label.trim().to_string();
                member
            })
            .collect();
        for member in &web_members {
            if !member.model.starts_with(&format!("{}/", member.vendor)) {
                return Err(StoreError::Other(format!(
                    "免费模型成员「{}」的模型 id 与厂商不匹配",
                    crate::redact::safe_display_text(&member.label, "未知模型")
                )));
            }
            if !ids.insert(member.member_id()) {
                return Err(StoreError::Other("同一免费模型只能入群一次".into()));
            }
            let label = member.label.trim();
            if label.is_empty() || label.chars().count() > 20 {
                return Err(StoreError::Other("免费模型显示名须为 1..=20 字符".into()));
            }
            if !labels.insert(label.to_lowercase()) {
                return Err(StoreError::Other(format!("显示名「{label}」在房内重复")));
            }
        }
        room.web_members = web_members;
        Ok(room)
    }

    /// 成员 id 列表（bot: 前缀 / web: 前缀），用于水位线与 @mention。
    pub fn member_ids(&self) -> Vec<String> {
        let mut out = self
            .members
            .iter()
            .map(|member| format!("bot:{member}"))
            .collect::<Vec<_>>();
        out.extend(self.web_members.iter().map(WebMember::member_id));
        out
    }

    /// 按显示名解析 @mention 到成员 id（bot 名或 web label）。
    pub fn member_id_for_label(&self, label: &str) -> Option<String> {
        let lower = label.to_lowercase();
        if let Some(member) = self
            .members
            .iter()
            .find(|member| member.to_lowercase() == lower)
        {
            return Some(format!("bot:{member}"));
        }
        self.web_members
            .iter()
            .find(|member| member.label.to_lowercase() == lower)
            .map(WebMember::member_id)
    }

    /// 追加一条发言并按需裁剪；返回其 seq。
    pub fn push_line(&mut self, who: &str, text: &str, ts: i64) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        let source = if who == "user" {
            "user"
        } else if who.starts_with("bot:") {
            "bot"
        } else if who.starts_with("web:") {
            "web"
        } else {
            "internal"
        };
        self.lines.push(GroupLine {
            seq,
            who: who.to_string(),
            text: text.to_string(),
            ts,
            source: source.to_string(),
        });
        if self.lines.len() > GROUP_LOG_MAX_LINES {
            let drop = self.lines.len() - GROUP_LOG_MAX_LINES;
            self.pending_evicted.extend(self.lines.drain(..drop));
        }
        seq
    }

    /// 追加活动流并按需裁剪。
    pub fn push_activity(&mut self, kind: &str, who: &str, detail: Option<String>, ts: i64) {
        self.activities.push(GroupActivity {
            ts,
            kind: kind.to_string(),
            who: who.to_string(),
            detail,
        });
        if self.activities.len() > GROUP_ACTIVITY_MAX {
            let drop = self.activities.len() - GROUP_ACTIVITY_MAX;
            self.activities.drain(..drop);
        }
    }

    /// 读取某成员水位线之后的增量日志。
    pub fn lines_after(&self, member: &str) -> &[GroupLine] {
        let mark = self.watermarks.get(member).copied().unwrap_or(0);
        let idx = self.lines.partition_point(|l| l.seq <= mark);
        &self.lines[idx..]
    }

    /// 推进成员水位线到当前最新 seq。
    pub fn advance_watermark(&mut self, member: &str) {
        let latest = self.lines.last().map(|l| l.seq).unwrap_or(0);
        self.watermarks.insert(member.to_string(), latest);
    }
}

/// 群聊房间存储。
#[derive(Debug, Clone)]
pub struct GroupStore {
    base: PathBuf,
    groups_dir: PathBuf,
}

/// 句柄相对的受保护递归删除：从 base 逐级打开真实目录（Unix openat/O_NOFOLLOW，
/// Windows NtCreateFile FILE_OPEN_REPARSE_POINT），拒绝任何链接/重解析点；
/// 在最后一级目录句柄上相对遍历并删除子项，不再按完整路径解析父目录。
#[cfg(unix)]
fn remove_tree_handle_relative(
    base: &Path,
    parts: &[&str],
    expected_identity: Option<&str>,
) -> std::io::Result<()> {
    // codex R10 #5/#21：归档目录的破坏性清理必须带已核验身份，且只删除归档拥有的
    // 条目（见 unix_remove_entry_via_cleanup_dir）。
    let Some(expected) = expected_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "归档目录清理缺少期望对象身份，已拒绝",
        ));
    };
    if parts.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "归档目录路径为空",
        ));
    }
    let (leaf, parent_parts) = parts.split_last().expect("parts 非空");
    let leaf: &str = *leaf;
    let cleanup = cleanup_dir_name_for_hidden(leaf);
    unix_remove_entry_via_cleanup_dir(base, parent_parts, leaf, expected, true, cleanup.as_deref())
}

#[cfg(unix)]
fn remove_file_handle_relative(
    base: &Path,
    parts: &[&str],
    expected_identity: Option<&str>,
) -> std::io::Result<()> {
    // codex R10 #21：破坏性移除在已核验的独占清理目录内进行（不再 fstatat 后直接
    // unlink 可变的暂存名）；缺少期望身份一律拒绝。
    let Some(expected) = expected_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "文件清理缺少期望对象身份，已拒绝",
        ));
    };
    if parts.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "归档文件路径为空",
        ));
    }
    let (leaf, parent_parts) = parts.split_last().expect("parts 非空");
    let leaf: &str = *leaf;
    let cleanup = cleanup_dir_name_for_hidden(leaf);
    unix_remove_entry_via_cleanup_dir(
        base,
        parent_parts,
        leaf,
        expected,
        false,
        cleanup.as_deref(),
    )
}

/// Unix 破坏性清理协议（codex R10 #5/#19/#21）：打开已核验父目录句柄（逐级 openat
/// O_NOFOLLOW），核对源条目身份与类型；在父目录独占创建 0700 清理目录；用
/// renameat_noreplace 把条目移入清理目录并复核移动后身份（不符则无覆盖移回并
/// 报错，绝不删除替换对象）；在清理目录内删除（文件 unlinkat；归档目录只删除白名单
/// 内的普通文件，出现非预期子项/目录/链接立即中止，不递归销毁）；最后移除清理目录。
/// 崩溃幂等：源隐藏名缺失而清理目录内保留已核验条目时继续完成清理；两者皆无视为
/// 已清理。`cleanup_name` 为 None 时用随机名（重建归档清理用）；暂存清理传入由
/// 隐藏名推导的确定性清理目录名，崩溃后可继续。
#[cfg(unix)]
fn unix_remove_entry_via_cleanup_dir(
    base: &Path,
    dir_parts: &[&str],
    entry_name: &str,
    expected: &str,
    expect_dir: bool,
    cleanup_name: Option<&str>,
) -> std::io::Result<()> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    fn cstr(name: &str) -> std::io::Result<CString> {
        CString::new(name.as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径包含 NUL"))
    }
    fn stat_entry(parent_fd: libc::c_int, name: &CStr) -> std::io::Result<Option<libc::stat>> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(parent_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) }
            != 0
        {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error);
        }
        Ok(Some(st))
    }
    fn identity_of(st: &libc::stat) -> String {
        format!("{}:{}", st.st_dev, st.st_ino)
    }
    fn check_type(st: &libc::stat, expect_dir: bool) -> std::io::Result<()> {
        let mode = st.st_mode & libc::S_IFMT;
        if expect_dir && mode != libc::S_IFDIR {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "归档路径不是真实目录，已拒绝删除",
            ));
        }
        if !expect_dir && mode != libc::S_IFREG {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "目标路径不是普通文件，已拒绝删除",
            ));
        }
        Ok(())
    }
    fn list_dir_names(fd: libc::c_int) -> std::io::Result<Vec<Vec<u8>>> {
        let dup = unsafe {
            libc::openat(
                fd,
                b".\0".as_ptr().cast(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if dup < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let dirp = unsafe { libc::fdopendir(dup) };
        if dirp.is_null() {
            let error = std::io::Error::last_os_error();
            unsafe { libc::close(dup) };
            return Err(error);
        }
        let result = (|| -> std::io::Result<Vec<Vec<u8>>> {
            let mut names = Vec::new();
            loop {
                // readdir 同时用空指针表示结束和失败，枚举不完整时不能进入删除阶段。
                #[cfg(target_os = "linux")]
                let errno = unsafe { libc::__errno_location() };
                #[cfg(target_os = "android")]
                let errno = unsafe { libc::__errno() };
                #[cfg(target_os = "macos")]
                let errno = unsafe { libc::__error() };
                #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
                let errno: *mut libc::c_int = std::ptr::null_mut();
                if errno.is_null() {
                    return Err(std::io::ErrorKind::Unsupported.into());
                }
                unsafe { *errno = 0 };
                let entry = unsafe { libc::readdir(dirp) };
                if entry.is_null() {
                    let code = unsafe { *errno };
                    return if code == 0 {
                        Ok(names)
                    } else {
                        Err(std::io::Error::from_raw_os_error(code))
                    };
                }
                let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
                let bytes = name.to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                names.push(bytes.to_vec());
            }
        })();
        unsafe { libc::closedir(dirp) };
        result
    }
    fn verify_private_dir(dir_fd: libc::c_int, parent_fd: libc::c_int) -> std::io::Result<()> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(dir_fd, &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut pst: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(parent_fd, &mut pst) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let uid = unsafe { libc::geteuid() };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || st.st_uid != uid
            || (st.st_mode & 0o077) != 0
            || st.st_dev != pst.st_dev
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "无法确立清理目录的独占所有权，已拒绝删除",
            ));
        }
        Ok(())
    }
    // 归档目录校验：只允许归档拥有的普通文件（meta.json / seg-N.json 及其
    // atomic_write sidecar），子目录/链接/其它名字都拒绝（codex R10 #5）。返回
    // `(条目名, dev:ino)` 供删除阶段复核对象仍是同一份。
    fn validate_archive_dir(item_fd: libc::c_int) -> std::io::Result<Vec<(String, String)>> {
        let names = list_dir_names(item_fd)?;
        let mut validated = Vec::with_capacity(names.len());
        for raw in &names {
            let text = std::str::from_utf8(raw).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "归档目录包含非 UTF-8 条目名，已拒绝删除",
                )
            })?;
            if !is_owned_archive_entry(text) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("归档目录包含非预期条目 {text:?}，已拒绝删除"),
                ));
            }
            let name = cstr(text)?;
            let Some(st) = stat_entry(item_fd, &name)? else {
                continue;
            };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("归档条目 {text:?} 不是普通文件，已拒绝删除"),
                ));
            }
            validated.push((text.to_string(), identity_of(&st)));
        }
        Ok(validated)
    }
    fn delete_cleanup_item(
        q_fd: libc::c_int,
        item: &CStr,
        expect_dir: bool,
    ) -> std::io::Result<()> {
        if !expect_dir {
            if unsafe { libc::unlinkat(q_fd, item.as_ptr(), 0) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::NotFound {
                    return Ok(());
                }
                return Err(error);
            }
            return Ok(());
        }
        let child_raw = unsafe {
            libc::openat(
                q_fd,
                item.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if child_raw < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(error);
        }
        let child = unsafe { std::fs::File::from_raw_fd(child_raw) };
        let validated = validate_archive_dir(child.as_raw_fd())?;
        for (text, recorded_identity) in validated {
            let name = cstr(&text)?;
            let Some(st) = stat_entry(child.as_raw_fd(), &name)? else {
                continue;
            };
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("归档条目 {text:?} 不是普通文件，已拒绝删除"),
                ));
            }
            if identity_of(&st) != recorded_identity {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("归档条目 {text:?} 在删除前被替换，已拒绝删除"),
                ));
            }
            if unsafe { libc::unlinkat(child.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(error);
                }
            }
        }
        drop(child);
        if unsafe { libc::unlinkat(q_fd, item.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        Ok(())
    }
    if entry_name.is_empty()
        || entry_name.contains('/')
        || entry_name.contains('\0')
        || entry_name == "."
        || entry_name == ".."
        || expected.is_empty()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "清理目标名或期望身份非法",
        ));
    }
    let base_c = CString::new(base.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径包含 NUL"))?;
    let base_raw = unsafe {
        libc::open(
            base_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if base_raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut current = unsafe { std::fs::File::from_raw_fd(base_raw) };
    for part in dir_parts {
        let name = cstr(part)?;
        let raw = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(error);
        }
        current = unsafe { std::fs::File::from_raw_fd(raw) };
    }
    let parent_fd = current.as_raw_fd();
    let entry_c = cstr(entry_name)?;
    let item_c = cstr("item")?;
    let qname = match cleanup_name {
        Some(name) => name.to_string(),
        None => format!(".rclaw-cleanup-{:016x}", rand::random::<u64>()),
    };
    if qname.is_empty()
        || qname.contains('/')
        || qname.contains('\0')
        || qname == "."
        || qname == ".."
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "清理目录名非法",
        ));
    }
    let q_c = cstr(&qname)?;
    // 打开既有清理目录（崩溃恢复场景）。
    let mut q_file: Option<std::fs::File> = match unsafe {
        libc::openat(
            parent_fd,
            q_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    } {
        raw if raw >= 0 => {
            let file = unsafe { std::fs::File::from_raw_fd(raw) };
            verify_private_dir(file.as_raw_fd(), parent_fd)?;
            Some(file)
        }
        _ => {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
            None
        }
    };
    let mut item_in_q = false;
    if let Some(q) = q_file.as_ref() {
        let names = list_dir_names(q.as_raw_fd())?;
        for raw in names {
            if raw == b"item" {
                item_in_q = true;
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("清理目录 {qname} 包含非预期条目，已拒绝继续"),
                ));
            }
        }
    }
    let source = stat_entry(parent_fd, &entry_c)?;
    if let Some(st) = &source {
        check_type(st, expect_dir)?;
        if identity_of(st) != expected {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "暂存对象身份与清单不一致（清单 {expected}，实际 {}），已拒绝删除",
                    identity_of(st)
                ),
            ));
        }
    }
    if source.is_none() {
        // 源名缺失：若清理目录里保留着已移入的条目，则继续完成核验与清理；
        // 否则视为已清理（崩溃发生在移入前/清理完成后）。
        let Some(q) = q_file.as_ref() else {
            return Ok(());
        };
        let q_fd = q.as_raw_fd();
        if !item_in_q {
            if unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(error);
                }
            }
            return Ok(());
        }
        let Some(st) = stat_entry(q_fd, &item_c)? else {
            let _ = unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) };
            return Ok(());
        };
        check_type(&st, expect_dir)?;
        if identity_of(&st) != expected {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "清理目录中的对象身份与清单不一致（清单 {expected}，实际 {}），已拒绝删除",
                    identity_of(&st)
                ),
            ));
        }
        if expect_dir {
            let validation = {
                let child_raw = unsafe {
                    libc::openat(
                        q_fd,
                        item_c.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if child_raw < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    let child = unsafe { std::fs::File::from_raw_fd(child_raw) };
                    validate_archive_dir(child.as_raw_fd())
                }
            };
            validation?;
        }
        delete_cleanup_item(q_fd, &item_c, expect_dir)?;
        drop(q_file.take());
        if unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
        }
        return Ok(());
    }
    if item_in_q {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("清理目录 {qname} 与源暂存名同时存在对象，已拒绝继续"),
        ));
    }
    if q_file.is_none() {
        if unsafe { libc::mkdirat(parent_fd, q_c.as_ptr(), 0o700 as libc::mode_t) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let raw = unsafe {
            libc::openat(
                parent_fd,
                q_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let error = std::io::Error::last_os_error();
            let _ = unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) };
            return Err(error);
        }
        let file = unsafe { std::fs::File::from_raw_fd(raw) };
        if let Err(error) = verify_private_dir(file.as_raw_fd(), parent_fd) {
            drop(file);
            let _ = unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) };
            return Err(error);
        }
        q_file = Some(file);
    }
    let q_fd = q_file.as_ref().expect("已打开清理目录").as_raw_fd();
    match renameat_across_noreplace(parent_fd, &entry_c, q_fd, &item_c, expect_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            drop(q_file.take());
            let _ = unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) };
            return Ok(());
        }
        Err(error) => {
            drop(q_file.take());
            let _ = unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) };
            return Err(error);
        }
    }
    // 复核移动后的目标身份：最后一次 fstatat 之后源被替换时，这里如实发现，
    // 把移入的替换对象无覆盖移回原暂存名并失败退出（绝不删除它）。
    let moved_ok = match stat_entry(q_fd, &item_c) {
        Ok(Some(st)) => check_type(&st, expect_dir).is_ok() && identity_of(&st) == expected,
        Ok(None) => false,
        Err(_) => false,
    };
    if !moved_ok {
        let restored =
            renameat_across_noreplace(q_fd, &item_c, parent_fd, &entry_c, expect_dir).is_ok();
        drop(q_file.take());
        if restored {
            let _ = unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) };
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            if restored {
                format!("移动后对象身份/类型不符，已无覆盖还原到 {entry_name} 并取消清理")
            } else {
                format!("移动后对象身份/类型不符，对象保留在清理目录 {qname}/item")
            },
        ));
    }
    if expect_dir {
        // 归档目录先在清理目录内校验全部子项；发现非预期子项时不删除任何文件，
        // 把整个目录无覆盖移回暂存名后失败（保留数据与清单）。
        let validation = {
            let child_raw = unsafe {
                libc::openat(
                    q_fd,
                    item_c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if child_raw < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                let child = unsafe { std::fs::File::from_raw_fd(child_raw) };
                validate_archive_dir(child.as_raw_fd())
            }
        };
        if let Err(error) = validation {
            let restored =
                renameat_across_noreplace(q_fd, &item_c, parent_fd, &entry_c, expect_dir).is_ok();
            drop(q_file.take());
            if restored {
                let _ = unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) };
            }
            return Err(error);
        }
    }
    match delete_cleanup_item(q_fd, &item_c, expect_dir) {
        Ok(()) => {
            drop(q_file.take());
            if unsafe { libc::unlinkat(parent_fd, q_c.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(error);
                }
            }
            Ok(())
        }
        Err(error) => {
            // 删除失败：已核验对象保留在清理目录内（清单保留、下次恢复继续）；
            // 不把可能已被部分删除的目录移回暂存名。
            let q_kept = q_file.is_some();
            drop(q_file.take());
            if q_kept {
                tracing::warn!("清理目录 {qname} 中对象删除未完成，保留待下次恢复: {error}");
            }
            Err(error)
        }
    }
}

#[cfg(unix)]
fn unix_remove_staged_entry(
    base: &Path,
    dir_parts: &[&str],
    hidden: &str,
    expected: &str,
    expect_dir: bool,
) -> std::io::Result<()> {
    let Some(cleanup) = cleanup_dir_name_for_hidden(hidden) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "暂存隐藏名不符合生成格式，已拒绝清理",
        ));
    };
    unix_remove_entry_via_cleanup_dir(
        base,
        dir_parts,
        hidden,
        expected,
        expect_dir,
        Some(cleanup.as_str()),
    )
}

/// 句柄相对同目录重命名（codex R8 #3/#4，codex R9 #10 修正）：从 base 逐级
/// openat(O_NOFOLLOW) 打开真实父目录，在固定父句柄上做**无覆盖**改名——目标
/// 已存在返回 AlreadyExists（绝不覆盖）。不再依赖「先探测目标、再覆盖
/// renameat」的两步序列：两步之间存在竞态，覆盖式 renameat 会把其它写者刚
/// 放进目标名的对象整个换掉。成功时返回 Some(源对象身份)（dev:ino，供暂存
/// 清单在不可逆清理前复核，codex R9 #10）；源不存在（含父目录链缺失）返回
/// Ok(None)。
#[cfg(unix)]
fn rename_in_dir_handle_relative(
    base: &Path,
    dir_parts: &[&str],
    src_name: &str,
    dst_name: &str,
    expect_dir: bool,
) -> std::io::Result<Option<String>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    if src_name.is_empty()
        || dst_name.is_empty()
        || src_name.contains('/')
        || dst_name.contains('/')
        || src_name.contains('\0')
        || dst_name.contains('\0')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "重命名文件名非法",
        ));
    }
    let base_c = CString::new(base.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径包含 NUL"))?;
    let base_raw = unsafe {
        libc::open(
            base_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if base_raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut current = unsafe { std::fs::File::from_raw_fd(base_raw) };
    for part in dir_parts {
        let name = CString::new(part.as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径包含 NUL"))?;
        let raw = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error);
        }
        current = unsafe { std::fs::File::from_raw_fd(raw) };
    }
    let src_c = CString::new(src_name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径包含 NUL"))?;
    let dst_c = CString::new(dst_name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径包含 NUL"))?;
    let parent_fd = current.as_raw_fd();
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            parent_fd,
            src_c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(error);
    }
    let mode = st.st_mode & libc::S_IFMT;
    if expect_dir && mode != libc::S_IFDIR {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "群聊归档路径不是真实目录，已拒绝删除",
        ));
    }
    if !expect_dir && mode == libc::S_IFDIR {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "群聊房间路径是目录，已拒绝删除",
        ));
    }
    // 类型核对与上面的 fstatat 读同一 inode 数据；身份以【移动后】重 fstatat 的
    // 结果为准返回（codex R10 #18），pre-move 身份不再外泄。
    match renameat_noreplace(parent_fd, &src_c, &dst_c, expect_dir) {
        Ok(()) => {
            // codex R10 #18：移到目标名之后重新 fstatat 目标项，返回【移动后】的实际
            // 身份——最后一次源 fstatat 之后的替换会被真切识别（moved != expected），
            // staging 立即失败并回滚，而不是把替换对象当原对象提交并销毁其它槽。
            // 改名后目标消失同样按失败处理（不再返回旧 identity 蒙混过关）。
            let mut moved: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    parent_fd,
                    dst_c.as_ptr(),
                    &mut moved,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::NotFound {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "改名后目标消失，按暂存失败处理",
                    ));
                }
                return Err(error);
            }
            let moved_mode = moved.st_mode & libc::S_IFMT;
            if expect_dir && moved_mode != libc::S_IFDIR {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "改名后的归档路径不是真实目录，按暂存失败处理",
                ));
            }
            if !expect_dir && moved_mode != libc::S_IFREG {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "改名后的房间路径不是普通文件，按暂存失败处理",
                ));
            }
            Ok(Some(format!("{}:{}", moved.st_dev, moved.st_ino)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// 只用原子独占改名，避免检查后再删除或覆盖可变目录中的替换对象。
#[cfg(unix)]
fn renameat_noreplace(
    parent: libc::c_int,
    src: &std::ffi::CStr,
    dst: &std::ffi::CStr,
    expect_dir: bool,
) -> std::io::Result<()> {
    renameat_across_noreplace(parent, src, parent, dst, expect_dir)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn renameat_across_noreplace(
    src_parent: libc::c_int,
    src: &std::ffi::CStr,
    dst_parent: libc::c_int,
    dst: &std::ffi::CStr,
    _expect_dir: bool,
) -> std::io::Result<()> {
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            src_parent as libc::c_long,
            src.as_ptr(),
            dst_parent as libc::c_long,
            dst.as_ptr(),
            1 as libc::c_ulong, // RENAME_NOREPLACE
        )
    };
    if rc == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

#[cfg(target_os = "macos")]
fn renameat_across_noreplace(
    src_parent: libc::c_int,
    src: &std::ffi::CStr,
    dst_parent: libc::c_int,
    dst: &std::ffi::CStr,
    _expect_dir: bool,
) -> std::io::Result<()> {
    extern "C" {
        fn renameatx_np(
            oldfd: libc::c_int,
            old: *const libc::c_char,
            newfd: libc::c_int,
            new: *const libc::c_char,
            flags: libc::c_uint,
        ) -> libc::c_int;
    }
    // codex R10 #17：Darwin 的 RENAME_EXCL = 0x4（0x2 是 RENAME_SWAP——会把已存在
    // 目标交换进来而不是拒绝）。用 0x4 实现「目标存在即 EEXIST」的独占改名。
    const RENAME_EXCL: libc::c_uint = 0x4;
    let rc = unsafe {
        renameatx_np(
            src_parent,
            src.as_ptr(),
            dst_parent,
            dst.as_ptr(),
            RENAME_EXCL,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_os = "macos"))
))]
fn renameat_across_noreplace(
    src_parent: libc::c_int,
    src: &std::ffi::CStr,
    dst_parent: libc::c_int,
    dst: &std::ffi::CStr,
    expect_dir: bool,
) -> std::io::Result<()> {
    let _ = (src_parent, src, dst_parent, dst, expect_dir);
    Err(std::io::ErrorKind::Unsupported.into())
}

/// 读取一个完整路径指向对象的当前身份（codex R9 #10）。`Ok(None)` = 条目不存在；
/// `Ok(Some(id))` = 现存（id 为空串表示符号链接/重解析点或身份不可得，调用方必须
/// 按「无法核对」拒绝销毁）；`Err` = 查询失败。
fn entry_object_identity(path: &Path) -> std::io::Result<Option<String>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() {
        return Ok(Some(String::new()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(Some(format!("{}:{}", meta.dev(), meta.ino())))
    }
    #[cfg(windows)]
    {
        if meta.is_dir() {
            Ok(Some(crate::document::directory_object_identity(path)))
        } else {
            Ok(Some(crate::document::file_object_identity(path)))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(Some(String::new()))
    }
}

/// 从 base 逐段拼接目录链 + 叶子名的完整路径（身份查询用）。
fn join_fs_parts(base: &Path, parts: &[&str], leaf: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for part in parts {
        path.push(part);
    }
    path.push(leaf);
    path
}

/// 句柄相对重新打开并核验一个条目的身份与类型（codex R10 #18）：逐级
/// openat/句柄打开父目录（不跟随链接/重解析点），对最后一级取实际身份与 `expected`
/// 比对。`Ok(false)` 表示条目不存在；类型不符/身份不一致返回 `Ok(false)` 或 `Err`。
/// 供 staging 提交前的逐个目标复核使用，不按完整路径重新解析父目录。
#[cfg(unix)]
fn verify_entry_identity_handle_relative(
    base: &Path,
    parts: &[&str],
    expected: &str,
    expect_dir: bool,
) -> std::io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    if parts.is_empty() || expected.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "核验路径或期望身份为空",
        ));
    }
    let base_c = CString::new(base.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径包含 NUL"))?;
    let base_raw = unsafe {
        libc::open(
            base_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if base_raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut current = unsafe { std::fs::File::from_raw_fd(base_raw) };
    for (index, part) in parts.iter().enumerate() {
        let name = CString::new(part.as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径包含 NUL"))?;
        let last = index + 1 == parts.len();
        if last {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    current.as_raw_fd(),
                    name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::NotFound {
                    return Ok(false);
                }
                return Err(error);
            }
            let mode = st.st_mode & libc::S_IFMT;
            if (expect_dir && mode != libc::S_IFDIR) || (!expect_dir && mode != libc::S_IFREG) {
                return Ok(false);
            }
            return Ok(format!("{}:{}", st.st_dev, st.st_ino) == expected);
        }
        let raw = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(false);
            }
            return Err(error);
        }
        current = unsafe { std::fs::File::from_raw_fd(raw) };
    }
    Ok(false)
}

#[cfg(windows)]
fn verify_entry_identity_handle_relative(
    base: &Path,
    parts: &[&str],
    expected: &str,
    expect_dir: bool,
) -> std::io::Result<bool> {
    use nt::*;
    if parts.is_empty() || expected.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "核验路径或期望身份为空",
        ));
    }
    let root_wide = wide_nt_path(base)?;
    let root = open_dir(0, &root_wide, false)?;
    if let Err(error) = verify_no_reparse(root) {
        unsafe { CloseHandle(root) };
        return Err(error);
    }
    let mut current = root;
    for (index, part) in parts.iter().enumerate() {
        let name: Vec<u16> = part.encode_utf16().collect();
        let last = index + 1 == parts.len();
        if last {
            let handle = match open_relative_any(current, &name, FILE_READ_ATTRIBUTES | SYNCHRONIZE)
            {
                Ok(handle) => handle,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    unsafe { CloseHandle(current) };
                    return Ok(false);
                }
                Err(error) => {
                    unsafe { CloseHandle(current) };
                    return Err(error);
                }
            };
            let result = (|| -> std::io::Result<bool> {
                verify_no_reparse(handle)?;
                if handle_is_directory(handle)? != expect_dir {
                    return Ok(false);
                }
                let actual = handle_object_identity(handle);
                Ok(!actual.is_empty() && actual == expected)
            })();
            unsafe {
                CloseHandle(handle);
                CloseHandle(current);
            }
            return result;
        }
        let next = match open_dir(current, &name, false) {
            Ok(next) => next,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                unsafe { CloseHandle(current) };
                return Ok(false);
            }
            Err(error) => {
                unsafe { CloseHandle(current) };
                return Err(error);
            }
        };
        if let Err(error) = verify_no_reparse(next) {
            unsafe {
                CloseHandle(next);
                CloseHandle(current);
            }
            return Err(error);
        }
        unsafe { CloseHandle(current) };
        current = next;
    }
    unsafe { CloseHandle(current) };
    Ok(false)
}

#[cfg(not(any(unix, windows)))]
fn verify_entry_identity_handle_relative(
    _base: &Path,
    _parts: &[&str],
    _expected: &str,
    _expect_dir: bool,
) -> std::io::Result<bool> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台不支持句柄相对身份核验",
    ))
}

/// Windows 归档删除的 NT 原语（codex R7 #3/#5）：目录树删除与旁支文件删除共用同一组句柄原语（不跟随重解析点打开、句柄置删除位、原生布局枚举）。
#[cfg(windows)]
#[allow(
    non_snake_case,
    non_camel_case_types,
    non_upper_case_globals,
    dead_code
)]
pub(crate) mod nt {
    use std::ffi::c_void;
    use std::path::Path;
    pub(crate) const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
    pub(crate) const FILE_ADD_FILE: u32 = 0x0000_0002;
    pub(crate) const FILE_ADD_SUBDIRECTORY: u32 = 0x0000_0004;
    pub(crate) const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    pub(crate) const DELETE_ACCESS: u32 = 0x0001_0000;
    pub(crate) const SYNCHRONIZE: u32 = 0x0010_0000;
    pub(crate) const FILE_SHARE_READ_WRITE_DELETE: u32 = 0x1 | 0x2 | 0x4;
    pub(crate) const FILE_OPEN: u32 = 1;
    pub(crate) const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
    pub(crate) const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
    pub(crate) const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
    pub(crate) const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    pub(crate) const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    pub(crate) const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    pub(crate) const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    pub(crate) const FileAttributeTagInfo: i32 = 9;
    pub(crate) const FileDispositionInfo: i32 = 4;
    const FileRenameInformation: u32 = 10;
    pub(crate) const FileDirectoryInformation: u32 = 1;
    pub(crate) const STATUS_NO_MORE_FILES: i32 = 0x8000_0006u32 as i32;
    pub(crate) const STATUS_NO_SUCH_FILE: i32 = 0xC000_000Fu32 as i32;

    #[repr(C)]
    pub(crate) struct UNICODE_STRING {
        length: u16,
        maximum_length: u16,
        _pad: u32,
        buffer: *mut u16,
    }
    #[repr(C)]
    pub(crate) struct IO_STATUS_BLOCK {
        status: i32,
        _pad: u32,
        information: u64,
    }
    #[repr(C)]
    pub(crate) struct OBJECT_ATTRIBUTES {
        length: u32,
        _pad: u32,
        root_directory: isize,
        object_name: *mut UNICODE_STRING,
        attributes: u32,
        _pad2: u32,
        security_descriptor: *mut c_void,
        security_quality_of_service: *mut c_void,
    }
    #[repr(C)]
    #[derive(Default)]
    pub(crate) struct FILE_ATTRIBUTE_TAG_INFORMATION {
        file_attributes: u32,
        reparse_tag: u32,
    }
    #[repr(C)]
    pub(crate) struct FILE_DISPOSITION_INFORMATION {
        delete_file: u8,
    }
    /// NT 相对改名以已核验的父目录为根，文件名长度按 UTF-16 字节数计算。
    #[repr(C)]
    struct FILE_RENAME_INFORMATION {
        replace_if_exists: u8,
        root_directory: isize,
        file_name_length: u32,
        file_name: [u16; 1],
    }
    #[link(name = "ntdll")]
    extern "system" {
        pub(crate) fn NtCreateFile(
            file_handle: *mut isize,
            desired_access: u32,
            object_attributes: *const OBJECT_ATTRIBUTES,
            io_status_block: *mut IO_STATUS_BLOCK,
            allocation_size: *const u64,
            file_attributes: u32,
            share_access: u32,
            create_disposition: u32,
            create_options: u32,
            ea_buffer: *const c_void,
            ea_length: u32,
        ) -> i32;
        fn NtSetInformationFile(
            file_handle: isize,
            io_status_block: *mut IO_STATUS_BLOCK,
            file_information: *const c_void,
            length: u32,
            file_information_class: u32,
        ) -> i32;
        pub(crate) fn NtQueryDirectoryFile(
            file_handle: isize,
            event: isize,
            apc_routine: *const c_void,
            apc_context: *const c_void,
            io_status_block: *mut IO_STATUS_BLOCK,
            file_information: *mut c_void,
            length: u32,
            file_information_class: u32,
            return_single_entry: u8,
            file_name: *mut UNICODE_STRING,
            restart_scan: u8,
        ) -> i32;
    }
    extern "system" {
        pub(crate) fn CloseHandle(handle: isize) -> i32;
        pub(crate) fn GetFileInformationByHandleEx(
            handle: isize,
            info_class: i32,
            info: *mut c_void,
            length: u32,
        ) -> i32;
        pub(crate) fn SetFileInformationByHandle(
            handle: isize,
            info_class: i32,
            info: *const c_void,
            length: u32,
        ) -> i32;
        pub(crate) fn GetFileInformationByHandle(
            handle: isize,
            info: *mut ByHandleFileInformation,
        ) -> i32;
    }
    /// BY_HANDLE_FILE_INFORMATION（codex R9 #10：句柄身份查询用）。
    #[repr(C)]
    pub(crate) struct ByHandleFileInformation {
        pub(crate) attributes: u32,
        creation_time: [u32; 2],
        last_access_time: [u32; 2],
        last_write_time: [u32; 2],
        pub(crate) volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    /// 已打开句柄的对象身份（volume_serial:file_index，codex R9 #10）。取不到
    /// 返回空串——调用方必须按「无法核对」处理，不得当作匹配。
    pub(crate) fn handle_object_identity(handle: isize) -> String {
        let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        if ok == 0 {
            return String::new();
        }
        let index = ((info.file_index_high as u64) << 32) | info.file_index_low as u64;
        format!("{}:{}", info.volume_serial_number, index)
    }
    /// NT 命名空间路径（`\??\` 前缀，单反斜杠）：NtCreateFile 的 ObjectAttributes
    /// 用「计数字符串」（UNICODE_STRING.Length 不含终止 NUL），且 `\??\` 才是
    /// 内核对象管理器认可的 DOS 设备前缀——`\\??\` 会被当成两个重复分隔符解析
    /// 失败（codex R7 #3）。返回值不含终止 NUL；构造 UNICODE_STRING 时 Length
    /// = UTF-16 字节数，调用方需要 NUL 终止时自行补一个。
    pub(crate) fn wide_nt_path(path: &Path) -> std::io::Result<Vec<u16>> {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let text = absolute.to_string_lossy();
        let nt = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            format!(r"\??\UNC\{}", rest)
        } else if let Some(rest) = text.strip_prefix(r"\\?\") {
            format!(r"\??\{}", rest)
        } else if let Some(rest) = text.strip_prefix(r"\\") {
            // 普通 UNC（\\server\share）同样必须走计数的 \??\UNC\server\share 表示
            // （codex R8 #39）：落到盘符分支会得到无效的 \??\\server\share。
            format!(r"\??\UNC\{}", rest)
        } else {
            format!(r"\??\{}", text)
        };
        Ok(nt.encode_utf16().collect())
    }
    /// NTSTATUS → Win32 风格 io::Error：NtCreateFile 返回的是 NTSTATUS（0xCxxxxxxx），
    /// 直接塞给 from_raw_os_error 会被误读成 Win32 码，调用方的
    /// `error.kind() == NotFound` 判断失真（codex R7 #3）。这里把删除流程关心的
    /// 常见状态映射成正确 ErrorKind，其余统一为 Other。
    pub(crate) fn nt_status_to_io_error(status: i32) -> std::io::Error {
        let raw = status as u32;
        let kind = match raw {
            0xC000_0034 /* STATUS_OBJECT_NAME_NOT_FOUND */
            | 0xC000_003A /* STATUS_OBJECT_PATH_NOT_FOUND */
            | 0xC000_000F /* STATUS_NO_SUCH_FILE */ => std::io::ErrorKind::NotFound,
            0xC000_0035 => std::io::ErrorKind::AlreadyExists, // STATUS_OBJECT_NAME_COLLISION
            0xC000_0022 /* STATUS_ACCESS_DENIED */
            | 0xC000_0043 /* STATUS_SHARING_VIOLATION */
            | 0xC000_0056 /* STATUS_DELETE_PENDING */ => std::io::ErrorKind::PermissionDenied,
            0xC000_0023 => std::io::ErrorKind::InvalidInput, // STATUS_BUFFER_TOO_SMALL
            _ => std::io::ErrorKind::Other,
        };
        std::io::Error::new(kind, format!("NT 文件操作失败（NTSTATUS {raw:#010x}）"))
    }
    pub(crate) fn open_dir(root: isize, name: &[u16], delete: bool) -> std::io::Result<isize> {
        open_with(
            root,
            name,
            FILE_LIST_DIRECTORY
                | FILE_READ_ATTRIBUTES
                | SYNCHRONIZE
                | if delete { DELETE_ACCESS } else { 0 },
            FILE_DIRECTORY_FILE,
        )
    }
    /// 目录打开（可附加重命名目标需要的 FILE_ADD_FILE/FILE_ADD_SUBDIRECTORY 权限）。
    pub(crate) fn open_dir_for_rename(root: isize, name: &[u16]) -> std::io::Result<isize> {
        open_with(
            root,
            name,
            FILE_LIST_DIRECTORY
                | FILE_ADD_FILE
                | FILE_ADD_SUBDIRECTORY
                | FILE_READ_ATTRIBUTES
                | SYNCHRONIZE,
            FILE_DIRECTORY_FILE,
        )
    }
    /// 不限制文件/目录类型的相对打开（句柄相对重命名与存在性探测用）。
    pub(crate) fn open_relative_any(
        root: isize,
        name: &[u16],
        access: u32,
    ) -> std::io::Result<isize> {
        open_with(root, name, access, 0)
    }
    fn open_with(
        root: isize,
        name: &[u16],
        access: u32,
        type_options: u32,
    ) -> std::io::Result<isize> {
        let mut name_buf = name.to_vec();
        let mut us = UNICODE_STRING {
            length: (name_buf.len() * 2) as u16,
            maximum_length: (name_buf.len() * 2) as u16,
            _pad: 0,
            buffer: name_buf.as_mut_ptr(),
        };
        let attrs = OBJECT_ATTRIBUTES {
            length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            _pad: 0,
            root_directory: root,
            object_name: &mut us,
            attributes: OBJ_CASE_INSENSITIVE,
            _pad2: 0,
            security_descriptor: std::ptr::null_mut(),
            security_quality_of_service: std::ptr::null_mut(),
        };
        let mut iosb = IO_STATUS_BLOCK {
            status: 0,
            _pad: 0,
            information: 0,
        };
        let mut handle = 0isize;
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attrs,
                &mut iosb,
                std::ptr::null(),
                0,
                FILE_SHARE_READ_WRITE_DELETE,
                FILE_OPEN,
                type_options | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
                std::ptr::null(),
                0,
            )
        };
        if status < 0 {
            return Err(nt_status_to_io_error(status));
        }
        Ok(handle)
    }
    /// 句柄是否目录（按属性核验，不跟随重解析点）。
    pub(crate) fn handle_is_directory(handle: isize) -> std::io::Result<bool> {
        let mut info = FILE_ATTRIBUTE_TAG_INFORMATION::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(info.file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0)
    }
    pub(crate) fn verify_no_reparse(handle: isize) -> std::io::Result<()> {
        let mut info = FILE_ATTRIBUTE_TAG_INFORMATION::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "归档目录包含重解析点，已拒绝删除",
            ));
        }
        Ok(())
    }
    /// Win32 的 FileRenameInfo 在部分系统上拒绝非空的 RootDirectory（错误 87）。
    /// 直接按 NT 相对名改名，内核在同一次操作中拒绝覆盖，包括探测后才出现的目标。
    pub(super) fn rename_noreplace(
        source: isize,
        parent: isize,
        name: &[u16],
    ) -> std::io::Result<()> {
        let offset = std::mem::offset_of!(FILE_RENAME_INFORMATION, file_name);
        let bytes = std::mem::size_of_val(name);
        let total = (offset + bytes).max(std::mem::size_of::<FILE_RENAME_INFORMATION>());
        let mut buffer = vec![0u64; total.div_ceil(8)];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        let mut iosb = IO_STATUS_BLOCK {
            status: 0,
            _pad: 0,
            information: 0,
        };
        let status = unsafe {
            (*info).replace_if_exists = 0;
            (*info).root_directory = parent;
            (*info).file_name_length = bytes as u32;
            let dst = info.cast::<u8>().add(offset).cast::<u16>();
            std::ptr::copy_nonoverlapping(name.as_ptr(), dst, name.len());
            NtSetInformationFile(
                source,
                &mut iosb,
                info.cast(),
                total as u32,
                FileRenameInformation,
            )
        };
        if status != 0 {
            return Err(nt_status_to_io_error(status));
        }
        Ok(())
    }
    pub(crate) fn mark_delete(handle: isize) -> std::io::Result<()> {
        let info = FILE_DISPOSITION_INFORMATION { delete_file: 1 };
        let ok = unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                &info as *const _ as *const c_void,
                std::mem::size_of::<FILE_DISPOSITION_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    pub(crate) fn open_child_file(root: isize, name: &[u16]) -> std::io::Result<isize> {
        let mut name_buf = name.to_vec();
        let mut us = UNICODE_STRING {
            length: (name_buf.len() * 2) as u16,
            maximum_length: (name_buf.len() * 2) as u16,
            _pad: 0,
            buffer: name_buf.as_mut_ptr(),
        };
        let attrs = OBJECT_ATTRIBUTES {
            length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            _pad: 0,
            root_directory: root,
            object_name: &mut us,
            attributes: OBJ_CASE_INSENSITIVE,
            _pad2: 0,
            security_descriptor: std::ptr::null_mut(),
            security_quality_of_service: std::ptr::null_mut(),
        };
        let mut iosb = IO_STATUS_BLOCK {
            status: 0,
            _pad: 0,
            information: 0,
        };
        let mut handle = 0isize;
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                DELETE_ACCESS | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                &attrs,
                &mut iosb,
                std::ptr::null(),
                0,
                FILE_SHARE_READ_WRITE_DELETE,
                FILE_OPEN,
                FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
                std::ptr::null(),
                0,
            )
        };
        if status < 0 {
            return Err(nt_status_to_io_error(status));
        }
        Ok(handle)
    }
    /// FILE_DIRECTORY_INFORMATION 的原生布局（codex R8 #2）：Windows 原生结构
    /// 含 ChangeTime（偏移 32）与 AllocationSize（偏移 48），因此 FileNameLength
    /// 在偏移 60、FileName 从偏移 64 开始（旧实现漏了两字段，把长度读在 44/48
    /// 处，普通目录项的长度恒为 0 导致归档删除中止）。这里按 repr(C) 结构体 +
    /// `offset_of!` 编译期断言锁死偏移，并以 `iosb.Information` 做边界校验。
    #[repr(C)]
    pub(crate) struct FILE_DIRECTORY_INFORMATION {
        next_entry_offset: u32,
        file_index: u32,
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        end_of_file: i64,
        allocation_size: i64,
        file_attributes: u32,
        file_name_length: u32,
    }
    pub(crate) const FILE_DIRECTORY_INFORMATION_NAME_LENGTH_OFFSET: usize =
        std::mem::offset_of!(FILE_DIRECTORY_INFORMATION, file_name_length);
    pub(crate) const FILE_DIRECTORY_INFORMATION_NAME_OFFSET: usize =
        std::mem::offset_of!(FILE_DIRECTORY_INFORMATION, file_name_length)
            + std::mem::size_of::<u32>();
    const _: () = assert!(FILE_DIRECTORY_INFORMATION_NAME_LENGTH_OFFSET == 60);
    const _: () = assert!(FILE_DIRECTORY_INFORMATION_NAME_OFFSET == 64);
    const _: () = assert!(std::mem::size_of::<FILE_DIRECTORY_INFORMATION>() == 64);

    pub(crate) fn next_entry(handle: isize, restart: bool) -> std::io::Result<Option<Vec<u16>>> {
        let mut buffer = vec![0u64; 8192];
        let mut iosb = IO_STATUS_BLOCK {
            status: 0,
            _pad: 0,
            information: 0,
        };
        let status = unsafe {
            NtQueryDirectoryFile(
                handle,
                0,
                std::ptr::null(),
                std::ptr::null(),
                &mut iosb,
                buffer.as_mut_ptr() as *mut c_void,
                (buffer.len() * 8) as u32,
                FileDirectoryInformation,
                1,
                std::ptr::null_mut(),
                if restart { 1 } else { 0 },
            )
        };
        if status == STATUS_NO_MORE_FILES || status == STATUS_NO_SUCH_FILE {
            return Ok(None);
        }
        if status < 0 {
            return Err(nt_status_to_io_error(status));
        }
        let returned = iosb.information as usize;
        if returned > buffer.len() * 8 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "目录枚举返回长度异常，已拒绝删除",
            ));
        }
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr() as *const u8, returned) };
        if returned < FILE_DIRECTORY_INFORMATION_NAME_OFFSET {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "目录枚举条目不完整，已拒绝删除",
            ));
        }
        // 只解析本条（return_single_entry=1，一次一条）；长度从原生偏移读取。
        let head = unsafe { &*(buffer.as_ptr() as *const FILE_DIRECTORY_INFORMATION) };
        let name_len = head.file_name_length as usize;
        let name_start = FILE_DIRECTORY_INFORMATION_NAME_OFFSET;
        if name_len == 0 || !name_len.is_multiple_of(2) || name_start + name_len > returned {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "目录枚举条目文件名长度异常，已拒绝删除",
            ));
        }
        let mut name = Vec::with_capacity(name_len / 2);
        for chunk in bytes[name_start..name_start + name_len].chunks_exact(2) {
            name.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        Ok(Some(name))
    }
}

#[cfg(windows)]
fn remove_owned_archive_children(dir_handle: isize) -> std::io::Result<()> {
    use nt::*;
    verify_no_reparse(dir_handle)?;
    // 第一遍：只核验全部子项（名字属于归档拥有的普通文件），不删除任何东西；
    // 发现非预期子项/子目录/重解析点时整个目录保持原样（codex R10 #5）。
    let mut owned: Vec<(Vec<u16>, String)> = Vec::new();
    let mut restart = true;
    while let Some(name) = next_entry(dir_handle, restart)? {
        restart = false;
        if name == [b'.' as u16] || name == [b'.' as u16, b'.' as u16] {
            continue;
        }
        let text = String::from_utf16(&name).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "归档目录条目名非法，已拒绝删除",
            )
        })?;
        if !is_owned_archive_entry(&text) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("归档目录包含非预期条目 {text:?}，已拒绝删除"),
            ));
        }
        let file = match open_child_file(dir_handle, &name) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("归档条目 {text:?} 不是普通文件或无法打开，已拒绝删除"),
                ));
            }
        };
        let identity = (|| -> std::io::Result<String> {
            verify_no_reparse(file)?;
            let identity = handle_object_identity(file);
            if identity.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("归档条目 {text:?} 身份不可核对，已拒绝删除"),
                ));
            }
            Ok(identity)
        })();
        unsafe { CloseHandle(file) };
        owned.push((name, identity?));
    }
    // 第二遍：只对已核验且身份未变的条目置删除位。
    for (name, recorded_identity) in owned {
        let file = match open_child_file(dir_handle, &name) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let result = (|| -> std::io::Result<()> {
            verify_no_reparse(file)?;
            let actual = handle_object_identity(file);
            if actual.is_empty() || actual != recorded_identity {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "归档条目在删除前被替换，已拒绝删除",
                ));
            }
            mark_delete(file)
        })();
        unsafe { CloseHandle(file) };
        result?;
    }
    Ok(())
}

#[cfg(windows)]
fn remove_tree_handle_relative(
    base: &Path,
    parts: &[&str],
    expected_identity: Option<&str>,
) -> std::io::Result<()> {
    use nt::*;
    // codex R10 #5/#21：无期望身份的递归删除一律拒绝；目录内只允许删除归档拥有的
    // 普通文件（非预期子项/子目录/重解析点 → 拒绝，保留数据）。
    let expected = expected_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "归档目录清理缺少期望对象身份，已拒绝",
            )
        })?;
    let root_wide = wide_nt_path(base)?;
    let root = open_dir(0, &root_wide, false)?;
    if let Err(error) = verify_no_reparse(root) {
        unsafe { CloseHandle(root) };
        return Err(error);
    }
    let mut current = root;
    for (index, part) in parts.iter().enumerate() {
        let name: Vec<u16> = part.encode_utf16().collect();
        let last = index + 1 == parts.len();
        let next = match open_dir(current, &name, last) {
            Ok(next) => next,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                unsafe { CloseHandle(current) };
                return Ok(());
            }
            Err(error) => {
                unsafe { CloseHandle(current) };
                return Err(error);
            }
        };
        if last {
            let result = (|| -> std::io::Result<()> {
                verify_no_reparse(next)?;
                // codex R9 #10：以已打开句柄的身份核对清单记录，后续清理全部作用在
                // 这个句柄上，不按路径重开被替换的目录。
                let actual = handle_object_identity(next);
                if actual.is_empty() || actual != expected {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "暂存对象身份与清单不一致（清单 {expected}，实际 {actual}），已拒绝删除"
                        ),
                    ));
                }
                remove_owned_archive_children(next)?;
                mark_delete(next)
            })();
            unsafe {
                CloseHandle(next);
                CloseHandle(current);
            }
            return result;
        }
        // 中间目录同样必须核对重解析属性（codex R7 #5）：FILE_OPEN_REPARSE_POINT
        // 打开时不会跟随链接，但打开成功不等于目标不是链接/junction 本身——
        // 不核对的话，后续删除会继续在重定向后的对象上展开。
        let verified = verify_no_reparse(next);
        if let Err(error) = verified {
            unsafe {
                CloseHandle(next);
                CloseHandle(current);
            }
            return Err(error);
        }
        unsafe { CloseHandle(current) };
        current = next;
    }
    unsafe { CloseHandle(current) };
    Ok(())
}

/// 句柄相对删除单个文件（codex R7 #5）：从 base 逐级打开真实目录（不跟随
/// 重解析点）固定父目录，再在父句柄上相对打开最后一级文件并按句柄置删除位。
/// 删除 `bots/groups/.archive/<id>.json` 这类「目录树之外的旁支文件」时不再
/// 按完整路径解析——父目录被换成链接也无法把删除引到别处。
#[cfg(windows)]
fn remove_file_handle_relative(
    base: &Path,
    parts: &[&str],
    expected_identity: Option<&str>,
) -> std::io::Result<()> {
    use nt::*;
    // codex R10 #21：缺少期望身份的破坏性删除一律拒绝。
    let expected = expected_identity
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "文件清理缺少期望对象身份，已拒绝",
            )
        })?;
    if parts.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "归档文件路径为空",
        ));
    }
    let root_wide = wide_nt_path(base)?;
    let root = open_dir(0, &root_wide, false)?;
    // 初始根句柄同样必须核对（codex R8 #3）：根被换成重解析点时不按它解析子项。
    if let Err(error) = verify_no_reparse(root) {
        unsafe { CloseHandle(root) };
        return Err(error);
    }
    let mut current = root;
    for (index, part) in parts.iter().enumerate() {
        let name: Vec<u16> = part.encode_utf16().collect();
        let last = index + 1 == parts.len();
        if last {
            let file = match open_child_file(current, &name) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    unsafe { CloseHandle(current) };
                    return Ok(());
                }
                Err(error) => {
                    unsafe { CloseHandle(current) };
                    return Err(error);
                }
            };
            let result = (|| -> std::io::Result<()> {
                verify_no_reparse(file)?;
                // codex R9 #10：按句柄身份核对清单后才置删除位（同一句柄，无路径重开竞态）。
                let actual = handle_object_identity(file);
                if actual.is_empty() || actual != expected {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "暂存对象身份与清单不一致（清单 {expected}，实际 {actual}），已拒绝删除"
                        ),
                    ));
                }
                mark_delete(file)
            })();
            unsafe { CloseHandle(file) };
            unsafe { CloseHandle(current) };
            return result;
        }
        let next = match open_dir(current, &name, false) {
            Ok(next) => next,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                unsafe { CloseHandle(current) };
                return Ok(());
            }
            Err(error) => {
                unsafe { CloseHandle(current) };
                return Err(error);
            }
        };
        let verified = verify_no_reparse(next);
        if let Err(error) = verified {
            unsafe {
                CloseHandle(next);
                CloseHandle(current);
            }
            return Err(error);
        }
        unsafe { CloseHandle(current) };
        current = next;
    }
    unsafe { CloseHandle(current) };
    Ok(())
}

/// 句柄相对同目录重命名（codex R8 #3/#4，codex R9 #10 修正）：从 base 逐级打开
/// 真实目录（不跟随重解析点）固定父目录句柄，再在固定父句柄上做无覆盖重命名。
/// 源不存在（含父目录链缺失）返回 Ok(None)；目标已存在返回 AlreadyExists（绝不
/// 覆盖）。成功时返回 Some(源对象身份)（volume:file_index，取自被改名的同一个
/// 句柄，供暂存清单在不可逆清理前复核）。组删除用它把归档目录/旧归档/活房间
/// JSON 可逆地暂存到同目录隐藏名。
#[cfg(windows)]
fn rename_in_dir_handle_relative(
    base: &Path,
    dir_parts: &[&str],
    src_name: &str,
    dst_name: &str,
    expect_dir: bool,
) -> std::io::Result<Option<String>> {
    use nt::*;
    if src_name.is_empty()
        || dst_name.is_empty()
        || src_name.contains(['/', '\\'])
        || dst_name.contains(['/', '\\'])
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "重命名文件名非法",
        ));
    }
    let root_wide = wide_nt_path(base)?;
    let root = open_dir(0, &root_wide, false)?;
    if let Err(error) = verify_no_reparse(root) {
        unsafe { CloseHandle(root) };
        return Err(error);
    }
    let mut current = root;
    for (index, part) in dir_parts.iter().enumerate() {
        let name: Vec<u16> = part.encode_utf16().collect();
        let is_last_dir = index + 1 == dir_parts.len();
        let opened = if is_last_dir {
            open_dir_for_rename(current, &name)
        } else {
            open_dir(current, &name, false)
        };
        let next = match opened {
            Ok(next) => next,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                unsafe { CloseHandle(current) };
                return Ok(None);
            }
            Err(error) => {
                unsafe { CloseHandle(current) };
                return Err(error);
            }
        };
        if let Err(error) = verify_no_reparse(next) {
            unsafe {
                CloseHandle(next);
                CloseHandle(current);
            }
            return Err(error);
        }
        unsafe { CloseHandle(current) };
        current = next;
    }
    let src_u16: Vec<u16> = src_name.encode_utf16().collect();
    let dst_u16: Vec<u16> = dst_name.encode_utf16().collect();
    // 目标存在探测（不覆盖）：能打开即已存在。
    match open_relative_any(current, &dst_u16, FILE_READ_ATTRIBUTES | SYNCHRONIZE) {
        Ok(existing) => {
            unsafe {
                CloseHandle(existing);
                CloseHandle(current);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "重命名目标已存在",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            unsafe { CloseHandle(current) };
            return Err(error);
        }
    }
    let source = match open_relative_any(
        current,
        &src_u16,
        DELETE_ACCESS | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
    ) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            unsafe { CloseHandle(current) };
            return Ok(None);
        }
        Err(error) => {
            unsafe { CloseHandle(current) };
            return Err(error);
        }
    };
    let result = (|| -> std::io::Result<String> {
        verify_no_reparse(source)?;
        let is_dir = handle_is_directory(source)?;
        if is_dir != expect_dir {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                if expect_dir {
                    "群聊归档路径不是真实目录，已拒绝删除"
                } else {
                    "群聊房间路径是目录，已拒绝删除"
                },
            ));
        }
        // 取不到句柄身份就不能证明后续还原或清理的对象，改名前拒绝。
        let identity = handle_object_identity(source);
        if identity.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "改名源对象身份不可核对",
            ));
        }
        rename_noreplace(source, current, &dst_u16)?;
        Ok(identity)
    })();
    unsafe {
        CloseHandle(source);
        CloseHandle(current);
    }
    result.map(Some)
}

#[cfg(not(any(unix, windows)))]
fn remove_file_handle_relative(
    _base: &Path,
    _parts: &[&str],
    _expected_identity: Option<&str>,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台不支持句柄相对归档删除",
    ))
}

#[cfg(not(any(unix, windows)))]
fn remove_tree_handle_relative(
    _base: &Path,
    _parts: &[&str],
    _expected_identity: Option<&str>,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台不支持句柄相对归档删除",
    ))
}

#[cfg(not(any(unix, windows)))]
fn rename_in_dir_handle_relative(
    _base: &Path,
    _dir_parts: &[&str],
    _src_name: &str,
    _dst_name: &str,
    _expect_dir: bool,
) -> std::io::Result<Option<String>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台不支持句柄相对重命名",
    ))
}

const ARCHIVE_SEGMENT_LINES: u64 = 500;

/// 群聊归档元信息（按房间实例隔离）：<groups>/.archive/<id>/meta.json。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
struct GroupArchiveMeta {
    #[serde(default)]
    instance_id: String,
    #[serde(default)]
    min_seq: u64,
    /// 归档可见性绑定到的房间版本：只有 <= 当前房间版本时才可见（失败保存留下的
    /// 归档尾部对旧房间不可见，下次保存会重建）。
    #[serde(default)]
    room_version: u64,
}

/// 群聊向前翻页结果。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GroupHistoryPage {
    pub lines: Vec<GroupLine>,
    /// 本页最早一条的 seq（0 = 无行）。
    pub oldest_seq: u64,
    /// 是否还有更早的发言（同实例归档里存在比本页更早的 seq）。
    pub has_older: bool,
    /// 当前实例已知最早保留下来的 seq（0 = 无记录）；> 1 时界面提示更早发言未保留。
    pub retained_from: u64,
}

/// 群房间实例身份：跨进程唯一性只需在本机范围内（创建只由本机 GUI 执行）。
fn new_room_instance_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!(
        "{:x}-{:x}-{:x}",
        std::process::id(),
        nanos,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// 群房间读-改-写的共享临界区（§4.4）：同一进程内所有 `GroupStore` 实例共用，
/// 版本比较 + 原子替换在锁内一体完成。群命令只在本机 GUI 进程执行，跨进程写入
/// 不属于该存储的合同（工作区直接改文件会因版本不匹配被拒绝）。
static GROUP_CRITICAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 群聊删除事务清单（codex R9 #9/#10）。删除不再只靠「依次改名到隐藏名」：
/// 动手之前先把删除意图（含每个对象在暂存时核验的身份）持久化到
/// `<groups>/.rclaw-delete-txn-<id>.txn`，之后每推进一步都同步更新清单。
/// 任何房间读、写、删除入口都会先按清单恢复中断的事务：
/// - `staging`：逻辑删除**未提交** —— 把已暂存对象无覆盖改回公共名（可逆恢复），
///   全部还原成功才删除清单；房间与历史恢复原样可见。
/// - `committed`：三个对象都已暂存（= 逻辑删除已提交）—— 逐个核对暂存对象的
///   当前身份与清单记录一致后才做不可逆清理；全部清理成功才删除清单，失败保留
///   隐藏对象与清单待下次重试（绝不把被换掉的无关对象递归删除）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct GroupDeleteTxn {
    id: String,
    /// "staging"（未提交，恢复 = 还原）或 "committed"（已提交，恢复 = 清理）。
    state: String,
    #[serde(default)]
    archive: GroupDeleteTxnSlot,
    #[serde(default)]
    legacy: GroupDeleteTxnSlot,
    #[serde(default)]
    room: GroupDeleteTxnSlot,
}

/// 删除事务里单个对象（归档目录 / 旧实例归档 / 活房间 JSON）的暂存进度与身份。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GroupDeleteTxnSlot {
    /// 已选定、清单已记录但尚未完成改名的隐藏名（崩溃后据此区分「改名前/后」）。
    #[serde(default)]
    pending: Option<String>,
    /// 改名已完成的隐藏名。
    #[serde(default)]
    staged: Option<String>,
    /// 暂存时核验的对象身份（dev:ino / volume:index）；不可逆清理前必须匹配。
    #[serde(default)]
    identity: Option<String>,
}

/// 删除事务里的三个被删对象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeleteSlot {
    /// `groups/.archive/<id>`（历史分段目录）。
    Archive,
    /// `groups/.archive/<id>.json`（旧实例归档文件）。
    Legacy,
    /// `groups/<id>.json`（活房间 JSON）。
    Room,
}

impl DeleteSlot {
    fn dir_parts(self) -> &'static [&'static str] {
        match self {
            DeleteSlot::Archive | DeleteSlot::Legacy => &["bots", "groups", ".archive"],
            DeleteSlot::Room => &["bots", "groups"],
        }
    }

    fn public_name(self, id: &str) -> String {
        match self {
            DeleteSlot::Archive => id.to_string(),
            DeleteSlot::Legacy | DeleteSlot::Room => format!("{id}.json"),
        }
    }

    fn expect_dir(self) -> bool {
        matches!(self, DeleteSlot::Archive)
    }

    fn hidden_suffix(self) -> &'static str {
        match self {
            DeleteSlot::Archive => "archive",
            DeleteSlot::Legacy => "legacy",
            DeleteSlot::Room => "room",
        }
    }

    fn label(self) -> &'static str {
        match self {
            DeleteSlot::Archive => "归档目录",
            DeleteSlot::Legacy => "旧实例归档",
            DeleteSlot::Room => "房间 JSON",
        }
    }

    fn slot(self, txn: &GroupDeleteTxn) -> &GroupDeleteTxnSlot {
        match self {
            DeleteSlot::Archive => &txn.archive,
            DeleteSlot::Legacy => &txn.legacy,
            DeleteSlot::Room => &txn.room,
        }
    }

    fn slot_mut(self, txn: &mut GroupDeleteTxn) -> &mut GroupDeleteTxnSlot {
        match self {
            DeleteSlot::Archive => &mut txn.archive,
            DeleteSlot::Legacy => &mut txn.legacy,
            DeleteSlot::Room => &mut txn.room,
        }
    }
}

/// 归档目录内允许的条目名（与 `ensure_archived` / `atomic_write` 的落盘命名一致）：
/// `meta.json`、`seg-<N>.json` 以及 `atomic_write` 的 sidecar（`.<name>.bak` /
/// `.<name>.<16hex>.tmp`）。其它任何名字（尤其子目录/链接）都不是归档拥有的内容，
/// 清理时必须拒绝而不是递归清掉（codex R10 #5/#21）。
fn is_owned_archive_entry(name: &str) -> bool {
    fn is_segment(name: &str) -> bool {
        name.strip_prefix("seg-")
            .and_then(|rest| rest.strip_suffix(".json"))
            .is_some_and(|num| {
                !num.is_empty() && num.len() <= 20 && num.bytes().all(|byte| byte.is_ascii_digit())
            })
    }
    if name == "meta.json" || is_segment(name) {
        return true;
    }
    let Some(body) = name.strip_prefix('.') else {
        return false;
    };
    if let Some(inner) = body.strip_suffix(".bak") {
        return inner == "meta.json" || is_segment(inner);
    }
    if let Some(inner) = body.strip_suffix(".tmp") {
        if let Some((inner_name, nonce)) = inner.rsplit_once('.') {
            let hex = nonce.len() == 16
                && nonce
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
            return hex && (inner_name == "meta.json" || is_segment(inner_name));
        }
    }
    false
}

/// 校验删除事务清单里的暂存名是否是系统为该 group id / 槽位生成的精确单段隐藏名
/// （codex R10 #4）：`.rclaw-deleting-{id}.{16hex}.{suffix}`，绝不允许路径分隔符、
/// 父级引用或绝对路径混进文件系统操作。
fn is_generated_delete_hidden_name(id: &str, slot: DeleteSlot, name: &str) -> bool {
    if !is_valid_group_id(id)
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
    {
        return false;
    }
    let prefix = format!(".rclaw-deleting-{id}.");
    let suffix = format!(".{}", slot.hidden_suffix());
    let Some(rest) = name.strip_prefix(&prefix) else {
        return false;
    };
    let Some(nonce) = rest.strip_suffix(&suffix) else {
        return false;
    };
    nonce.len() == 16
        && nonce
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 由已验证的暂存隐藏名推导「清理独占目录」名（Unix 破坏性清理用，codex R10 #21）：
/// 保留同样的 id/nonce/suffix，只是前缀换成 `.rclaw-cleanup-`（仍是单段、非 `.json`）。
#[cfg(unix)]
fn cleanup_dir_name_for_hidden(hidden: &str) -> Option<String> {
    let rest = hidden.strip_prefix(".rclaw-deleting-")?;
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('\\')
        || rest.contains('\0')
        || rest == "."
        || rest == ".."
    {
        return None;
    }
    Some(format!(".rclaw-cleanup-{rest}"))
}

/// 删除事务清单的完整校验（codex R10 #4）：任何文件系统操作之前先核对 group id、
/// state 与每个槽位的组合/生成的单段暂存名/身份形态。损坏或被替换的清单（例如
/// staged 指定绝对路径/父目录相对路径、state 未知、pending 与 staged 并存、committed
/// 仍带 pending）一律拒绝处理（恢复失败 → 该房间 fail-closed 封锁待人工处理）。
fn validate_delete_txn(id: &str, txn: &GroupDeleteTxn) -> Result<()> {
    if !is_valid_group_id(id) || txn.id != id {
        return Err(StoreError::Other(format!(
            "群聊 {id} 的删除事务清单 id 非法（清单记录 {}），已拒绝处理",
            txn.id
        )));
    }
    let state = txn.state.as_str();
    if state != "staging" && state != "committed" {
        return Err(StoreError::Other(format!(
            "群聊 {id} 的删除事务清单状态未知（{state:?}），已拒绝处理"
        )));
    }
    for slot in [DeleteSlot::Archive, DeleteSlot::Legacy, DeleteSlot::Room] {
        let entry = slot.slot(txn);
        if entry.pending.is_some() && entry.staged.is_some() {
            return Err(StoreError::Other(format!(
                "群聊 {id} 的{}删除事务记录冲突（pending 与 staged 同时存在），已拒绝处理",
                slot.label()
            )));
        }
        if state == "committed" && entry.pending.is_some() {
            return Err(StoreError::Other(format!(
                "群聊 {id} 的{}已提交删除事务仍带未完成暂存记录，已拒绝处理",
                slot.label()
            )));
        }
        let has_name = entry.pending.is_some() || entry.staged.is_some();
        for name in [entry.pending.as_deref(), entry.staged.as_deref()]
            .into_iter()
            .flatten()
        {
            if !is_generated_delete_hidden_name(id, slot, name) {
                return Err(StoreError::Other(format!(
                    "群聊 {id} 的{}删除事务暂存名非法（{name:?}），已拒绝处理",
                    slot.label()
                )));
            }
        }
        if let Some(identity) = entry.identity.as_deref() {
            let trimmed = identity.trim();
            if trimmed.is_empty()
                || trimmed != identity
                || identity.len() > 128
                || identity.contains('/')
                || identity.contains('\\')
                || identity.contains('\0')
                || identity.chars().any(char::is_control)
            {
                return Err(StoreError::Other(format!(
                    "群聊 {id} 的{}删除事务对象身份非法，已拒绝处理",
                    slot.label()
                )));
            }
        }
        if has_name
            && entry
                .identity
                .as_deref()
                .is_none_or(|identity| identity.trim().is_empty())
        {
            return Err(StoreError::Other(format!(
                "群聊 {id} 的{}删除事务缺少对象身份，已拒绝处理",
                slot.label()
            )));
        }
    }
    Ok(())
}

impl GroupStore {
    /// `base` 为 agent 存储根。
    pub fn new(base: impl AsRef<Path>) -> Self {
        GroupStore {
            base: base.as_ref().to_path_buf(),
            groups_dir: base.as_ref().join("bots").join("groups"),
        }
    }

    fn room_path(&self, id: &str) -> Result<PathBuf> {
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        Ok(self.groups_dir.join(format!("{id}.json")))
    }

    fn is_redirect_meta(meta: &std::fs::Metadata) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            meta.file_attributes() & 0x400 != 0
        }
        #[cfg(not(windows))]
        {
            meta.file_type().is_symlink()
        }
    }

    /// 逐段校验（可选创建）相对 base 的目录链：任何已存在分量必须是真实目录、
    /// 不得是符号链接/junction/重解析点；缺失分量只有 `create` 时逐段独占创建。
    /// 返回 false 表示链在某个缺失分量处停止（未创建）。
    fn validate_or_create_chain(&self, parts: &[&str], create: bool) -> Result<bool> {
        let mut cur = self.base.clone();
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if Self::is_redirect_meta(&meta) || !meta.is_dir() {
                    return Err(StoreError::Other(
                        "群聊存储根不是真实目录（包含符号链接/重解析点），已拒绝".into(),
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(false);
                }
                std::fs::create_dir(&cur).map_err(StoreError::Io)?;
                let meta = std::fs::symlink_metadata(&cur).map_err(StoreError::Io)?;
                if Self::is_redirect_meta(&meta) || !meta.is_dir() {
                    return Err(StoreError::Other("群聊存储根身份异常".into()));
                }
            }
            Err(error) => return Err(StoreError::Io(error)),
        }
        for (index, part) in parts.iter().enumerate() {
            cur.push(part);
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if Self::is_redirect_meta(&meta) || !meta.is_dir() {
                        return Err(StoreError::Other(format!(
                            "群聊存储目录包含符号链接/重解析点或不是目录，已拒绝: {}",
                            cur.display()
                        )));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(false);
                    }
                    std::fs::create_dir(&cur).map_err(StoreError::Io)?;
                    let meta = std::fs::symlink_metadata(&cur).map_err(StoreError::Io)?;
                    if Self::is_redirect_meta(&meta) || !meta.is_dir() {
                        return Err(StoreError::Other(format!(
                            "群聊存储目录身份异常: {}",
                            cur.display()
                        )));
                    }
                    let _ = index;
                }
                Err(error) => return Err(StoreError::Io(error)),
            }
        }
        Ok(true)
    }

    /// 缺失只认真实的 ENOENT。悬空链接、重解析点、非常规文件都不能当成空槽。
    fn read_group_file(&self, path: &Path) -> Result<Option<Vec<u8>>> {
        use std::io::Read as _;
        let relative = path
            .strip_prefix(&self.base)
            .map_err(|_| StoreError::InvalidPath("群聊路径越界".into()))?;
        let parts: Vec<_> = relative
            .iter()
            .map(|part| {
                part.to_str()
                    .ok_or_else(|| StoreError::InvalidPath("群聊路径非法".into()))
            })
            .collect::<Result<_>>()?;
        if parts.is_empty() || !self.validate_or_create_chain(&parts[..parts.len() - 1], false)? {
            return Ok(None);
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            options.custom_flags(0x0020_0000);
        }
        let mut file = match options.open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return match std::fs::symlink_metadata(path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    _ => Err(StoreError::Io(error)),
                };
            }
            Err(error) => return Err(StoreError::Io(error)),
        };
        let meta = file.metadata()?;
        let identity = crate::document::file_object_identity_from_handle(&file);
        if !meta.is_file()
            || Self::is_redirect_meta(&meta)
            || identity.is_empty()
            || !verify_entry_identity_handle_relative(&self.base, &parts, &identity, false)?
        {
            return Err(StoreError::Other(format!(
                "群聊文件身份不可核对: {}",
                path.display()
            )));
        }
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        Ok(Some(data))
    }

    fn read_room(&self, id: &str) -> Result<Option<GroupRoom>> {
        let Some(raw) = self.read_group_file(&self.room_path(id)?)? else {
            return Ok(None);
        };
        let room: GroupRoom = serde_json::from_slice(&raw)?;
        if room.id != id {
            return Err(StoreError::Other("群聊文件与房间身份不一致".into()));
        }
        Ok(Some(room))
    }

    fn archive_dir(&self, id: &str) -> Result<PathBuf> {
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        self.validate_or_create_chain(&["bots", "groups", ".archive", id], false)?;
        Ok(self.groups_dir.join(".archive").join(id))
    }

    /// 校验并确保归档目录链（含 `<id>`）全部是真实目录、无重定向。
    fn ensure_archive_dir(&self, id: &str) -> Result<PathBuf> {
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        self.validate_or_create_chain(&["bots", "groups", ".archive", id], true)?;
        Ok(self.groups_dir.join(".archive").join(id))
    }

    /// 受保护地清理某个归档子目录（重建路径，codex R10 #5）：先重新核对归档代次
    /// （`expected_meta_instance` 必须是已知旧实例 id）与
    /// 当前新实例不同，再绑定目录身份交由受保护清理——只删除归档拥有的普通文件，
    /// 出现非预期子项/子目录/链接即拒绝（不再无身份递归删除）。
    fn remove_archive_dir_checked(
        &self,
        id: &str,
        dir: &Path,
        expected_meta_instance: &str,
        new_instance_id: &str,
    ) -> Result<()> {
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        let expected_parent = self.groups_dir.join(".archive");
        if dir.parent() != Some(expected_parent.as_path())
            || dir.file_name().and_then(|value| value.to_str()) != Some(id)
        {
            return Err(StoreError::Other("群聊归档目录路径异常，已拒绝删除".into()));
        }
        let identity = match entry_object_identity(dir).map_err(StoreError::Io)? {
            None => return Ok(()),
            Some(identity) if identity.trim().is_empty() => {
                return Err(StoreError::Other(
                    "群聊归档目录身份不可核对（可能是符号链接/重解析点），已拒绝删除".into(),
                ));
            }
            Some(identity) => identity,
        };
        // 核对归档代次：清理对象必须仍是先前分析的那一代（且绝不是正在创建的新实例）。
        let meta = self.read_archive_meta(id)?;
        if expected_meta_instance.trim().is_empty()
            || meta.as_ref().map(|current| current.instance_id.as_str())
                != Some(expected_meta_instance)
        {
            return Err(StoreError::Other(
                "群聊归档元数据代次在重建清理前发生变化，已拒绝删除".into(),
            ));
        }
        if expected_meta_instance == new_instance_id {
            return Err(StoreError::Other(
                "群聊归档属于正在创建的新实例，已拒绝删除".into(),
            ));
        }
        let identity_after = match entry_object_identity(dir).map_err(StoreError::Io)? {
            None => return Ok(()),
            Some(identity_after) => identity_after,
        };
        if identity_after.is_empty() || identity_after != identity {
            return Err(StoreError::Other(
                "群聊归档目录在重建清理前身份发生变化，已拒绝删除".into(),
            ));
        }
        remove_tree_handle_relative(
            &self.base,
            &["bots", "groups", ".archive", id],
            Some(identity.as_str()),
        )
        .map_err(StoreError::Io)
    }

    fn read_archive_meta(&self, id: &str) -> Result<Option<GroupArchiveMeta>> {
        let path = self.archive_dir(id)?.join("meta.json");
        self.read_group_file(&path)?
            .map(|raw| serde_json::from_slice(&raw).map_err(StoreError::Json))
            .transpose()
    }

    fn write_archive_meta(&self, id: &str, meta: &GroupArchiveMeta) -> Result<()> {
        let dir = self.ensure_archive_dir(id)?;
        let body = serde_json::to_vec(meta).map_err(StoreError::Json)?;
        atomic_write_group(&dir.join("meta.json"), &body)
    }

    fn segment_path(dir: &Path, num: u64) -> PathBuf {
        dir.join(format!("seg-{num:012}.json"))
    }

    fn archive_segment_numbers(&self, id: &str) -> Result<Vec<u64>> {
        let dir = self.archive_dir(id)?;
        let mut nums = Vec::new();
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(nums),
            Err(error) => return Err(StoreError::Io(error)),
        };
        for entry in entries {
            let entry = entry.map_err(StoreError::Io)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(rest) = name
                .strip_prefix("seg-")
                .and_then(|v| v.strip_suffix(".json"))
            {
                if let Ok(num) = rest.parse::<u64>() {
                    nums.push(num);
                }
            }
        }
        nums.sort_unstable();
        Ok(nums)
    }

    fn read_archive_segment(&self, id: &str, num: u64) -> Result<Option<Vec<GroupLine>>> {
        let path = Self::segment_path(&self.archive_dir(id)?, num);
        self.read_group_file(&path)?
            .map(|raw| serde_json::from_slice(&raw).map_err(StoreError::Json))
            .transpose()
    }

    /// 读取并校验归档元数据：元数据不完整（instance_id 为空）或缺失但存在分段
    /// 时返回错误（保留分段），避免把损坏归档当作旧实例清理或静默读取。
    fn read_archive_meta_checked(
        &self,
        id: &str,
        segments: &[u64],
    ) -> Result<Option<GroupArchiveMeta>> {
        let meta = self.read_archive_meta(id)?;
        match meta {
            Some(meta) if meta.instance_id.trim().is_empty() => {
                if !segments.is_empty() {
                    return Err(StoreError::Other(
                        "群聊归档元数据不完整但存在分段，旧历史暂不可用（分段已保留）".into(),
                    ));
                }
                Ok(None)
            }
            Some(meta) => Ok(Some(meta)),
            None if !segments.is_empty() => Err(StoreError::Other(
                "群聊归档元数据缺失但存在分段，旧历史暂不可用（分段已保留）".into(),
            )),
            None => Ok(None),
        }
    }

    /// 把将被移出热窗口的旧行按 seq 幂等写入分段归档（每段 500 行、只重写受影响
    /// 分段；实例变化时清空旧实例分段）。归档失败返回错误，调用方中止房间替换。
    ///
    /// 每次保存都会按当前已提交房间边界核对归档：失败保存留下的未提交尾部（seq 仍
    /// 在当前热窗口内）必须在这里清除，冲突 seq 用本次提交的行覆盖——不能把上次
    /// 失败写入的分段当成已提交历史沿用。
    /// 把无法证明归属的归档目录隔离到同父目录的隐藏冲突目录（绝不递归删除）。
    fn quarantine_archive_dir(&self, id: &str, dir: &Path) -> Result<()> {
        let _ = self.validate_or_create_chain(&["bots", "groups", ".archive"], false)?;
        match std::fs::symlink_metadata(dir) {
            Ok(meta) => {
                if Self::is_redirect_meta(&meta) || !meta.is_dir() {
                    return Err(StoreError::Other(
                        "群聊归档目录是符号链接/重解析点，已拒绝隔离".into(),
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(StoreError::Io(error)),
        }
        let parent = dir
            .parent()
            .ok_or_else(|| StoreError::Other("归档目录缺少父目录".into()))?;
        let expected_parent = self.groups_dir.join(".archive");
        if parent != expected_parent || dir.file_name().and_then(|v| v.to_str()) != Some(id) {
            return Err(StoreError::Other("群聊归档目录路径异常，已拒绝隔离".into()));
        }
        let parent_identity = crate::document::directory_object_identity(parent);
        if parent_identity.is_empty() {
            return Err(StoreError::Other("无法核对归档父目录身份".into()));
        }
        let identity = crate::document::directory_object_identity(dir);
        if identity.is_empty() {
            return Err(StoreError::Other("无法核对待隔离归档身份".into()));
        }
        for _ in 0..16 {
            let target = format!("{id}.conflict-{:016x}.archive", rand::random::<u64>());
            if crate::document::directory_object_identity(parent) != parent_identity {
                return Err(StoreError::Other(
                    "群聊归档父目录在隔离前身份发生变化，已取消".into(),
                ));
            }
            match rename_in_dir_handle_relative(
                &self.base,
                &["bots", "groups", ".archive"],
                id,
                &target,
                true,
            ) {
                Ok(Some(moved)) if moved == identity => return Ok(()),
                Ok(_) => {
                    return Err(StoreError::Other(
                        "归档在隔离时消失或身份变化，已停止写入".into(),
                    ))
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(StoreError::Io(error)),
            }
        }
        Err(StoreError::Other("无法为冲突归档生成唯一隔离目录".into()))
    }

    /// 把将被移出热窗口的旧行按 seq 幂等写入分段归档（每段 500 行、只重写受影响
    /// 分段）。归档失败返回错误，调用方中止房间替换。
    ///
    /// 每次保存都会按当前已提交房间边界核对归档：失败保存留下的未提交尾部（seq 仍
    /// 在当前热窗口内）必须在这里清除，冲突 seq 用本次提交的行覆盖——不能把上次
    /// 失败写入的分段当成已提交历史沿用。归档元数据在写任何分段之前持久化归属
    /// （先以目标版本标为未提交），崩溃/失败后读者按当前房间边界隐藏未提交尾行，
    /// 后续保存可据此恢复；普通更新遇到归属冲突只隔离不销毁（重建才允许清空）。
    fn ensure_archived(
        &self,
        stored: &GroupRoom,
        current_version: u64,
        committed_boundary: u64,
        dropped: &[GroupLine],
        verified_recreation: bool,
    ) -> Result<()> {
        let id = stored.id.as_str();
        let instance_id = stored.instance_id.as_str();
        let target_version = stored.version;
        if instance_id.trim().is_empty() {
            return Err(StoreError::Other("群聊实例身份为空，无法写归档".into()));
        }
        let dir = self.archive_dir(id)?;
        let existing_meta = self.read_archive_meta(id)?;
        let existing_segments = self.archive_segment_numbers(id)?;

        if existing_meta.is_none() && existing_segments.is_empty() && dropped.is_empty() {
            return Ok(());
        }

        let mut segments_present = existing_segments.clone();
        let mut meta = match existing_meta.as_ref() {
            Some(existing)
                if !existing.instance_id.trim().is_empty()
                    && existing.instance_id == instance_id =>
            {
                existing.clone()
            }
            Some(existing) => {
                // 新建也不能销毁归属不明的旧归档。
                if verified_recreation && !existing.instance_id.trim().is_empty() {
                    self.remove_archive_dir_checked(
                        id,
                        &dir,
                        existing.instance_id.as_str(),
                        instance_id,
                    )?;
                } else {
                    self.quarantine_archive_dir(id, &dir)?;
                }
                segments_present.clear();
                let _ = existing;
                GroupArchiveMeta {
                    instance_id: instance_id.to_string(),
                    min_seq: 0,
                    room_version: target_version,
                }
            }
            None if !existing_segments.is_empty() => {
                // 缺失归属元数据却有分段：无法独立证明这些分段属于当前房间实例，
                // 普通更新不得把它们认领为新房间历史；整体隔离保留后可恢复。
                self.quarantine_archive_dir(id, &dir)?;
                segments_present.clear();
                GroupArchiveMeta {
                    instance_id: instance_id.to_string(),
                    min_seq: 0,
                    room_version: target_version,
                }
            }
            None => GroupArchiveMeta {
                instance_id: instance_id.to_string(),
                min_seq: 0,
                room_version: target_version,
            },
        };

        // 先持久化归属并把目标版本标为未提交：之后写任何分段时崩溃，读者都按当前
        // 房间边界隐藏尾部，后续保存也不会因“有分段没 meta”永久阻塞。
        meta.instance_id = instance_id.to_string();
        meta.room_version = target_version;
        let dir = self.ensure_archive_dir(id)?;
        self.write_archive_meta(id, &meta)?;

        // 已提交边界核对：当前热窗口仍包含的 seq（>= 已提交边界）不属于已提交归档。
        // 空热窗口时边界由 committed next_seq 推出；边界为 0 表示该房间没有已提交
        // 消息，所有残留分段行都属于未提交尾行，必须一律清掉（不能跳过核对）。
        let first_hot_segment = committed_boundary.saturating_sub(1) / ARCHIVE_SEGMENT_LINES;
        for num in segments_present
            .iter()
            .copied()
            .filter(|num| *num >= first_hot_segment)
        {
            let Some(mut lines) = self.read_archive_segment(id, num)? else {
                continue;
            };
            let before = lines.len();
            lines.retain(|line| line.seq < committed_boundary);
            if lines.len() != before {
                // 空段写入空数组，避免先判断再按路径删除。保留段供后续同序号重试。
                lines.sort_by_key(|line| line.seq);
                let body = serde_json::to_vec(&lines).map_err(StoreError::Json)?;
                atomic_write_group(&Self::segment_path(&dir, num), &body)?;
            }
        }
        let _ = current_version;

        let mut incoming_by_segment: std::collections::BTreeMap<u64, Vec<GroupLine>> =
            std::collections::BTreeMap::new();
        for line in dropped {
            let num = line.seq.saturating_sub(1) / ARCHIVE_SEGMENT_LINES;
            incoming_by_segment
                .entry(num)
                .or_default()
                .push(line.clone());
        }
        for (num, incoming) in incoming_by_segment {
            let existing = self.read_archive_segment(id, num)?.unwrap_or_default();
            // 以本次已提交房间快照的行覆盖同 seq 旧内容（失败保存可能已写过同 seq
            // 的未提交行，按 seq 去重会把正确内容丢掉）。
            let mut by_seq: std::collections::BTreeMap<u64, GroupLine> =
                existing.into_iter().map(|line| (line.seq, line)).collect();
            for line in incoming {
                by_seq.insert(line.seq, line);
            }
            let lines: Vec<GroupLine> = by_seq.into_values().collect();
            let body = serde_json::to_vec(&lines).map_err(StoreError::Json)?;
            atomic_write_group(&Self::segment_path(&dir, num), &body)?;
            if !segments_present.contains(&num) {
                segments_present.push(num);
            }
        }
        segments_present.sort_unstable();
        segments_present.dedup();
        let mut min_seq = 0u64;
        if let Some(first) = segments_present.first().copied() {
            if let Some(lines) = self.read_archive_segment(id, first)? {
                min_seq = lines.iter().map(|line| line.seq).min().unwrap_or(0);
            }
        }
        meta.min_seq = min_seq;
        meta.room_version = target_version;
        self.write_archive_meta(id, &meta)?;
        Ok(())
    }

    /// 读取某房间实例的归档旧行（instance_id 不匹配 → 空：同名重建不串旧实例）。
    pub fn archived_lines(&self, id: &str, instance_id: &str) -> Result<Vec<GroupLine>> {
        let _guard = GROUP_CRITICAL
            .lock()
            .map_err(|_| StoreError::Other("群聊存储锁已毒化".into()))?;
        Self::check_not_delete_blocked(self, id)?;
        let segments = self.archive_segment_numbers(id)?;
        let meta = self.read_archive_meta_checked(id, &segments)?;
        match meta {
            Some(meta) if meta.instance_id == instance_id => {}
            _ => return Ok(Vec::new()),
        }
        let mut all = Vec::new();
        for num in segments {
            if let Some(lines) = self.read_archive_segment(id, num)? {
                all.extend(lines);
            }
        }
        all.sort_by_key(|line| line.seq);
        all.dedup_by_key(|line| line.seq);
        Ok(all)
    }

    /// 某房间当前实例的 history 元信息：(has_older, retained_from)。
    pub fn history_meta(&self, room: &GroupRoom) -> Result<(bool, u64)> {
        let _guard = GROUP_CRITICAL
            .lock()
            .map_err(|_| StoreError::Other("群聊存储锁已毒化".into()))?;
        Self::check_not_delete_blocked(self, &room.id)?;
        let segments = self.archive_segment_numbers(&room.id)?;
        let room_hot_first = room.lines.first().map(|line| line.seq);
        // 空热窗口时已提交边界是 next_seq（而不是 u64::MAX）：失败保存写入的
        // 未来 seq 必须继续隐藏，不能因为窗口为空就全部暴露。
        let committed_boundary = room_hot_first.unwrap_or(room.next_seq);
        let mut uncommitted = false;
        let meta = match self.read_archive_meta_checked(&room.id, &segments)? {
            Some(meta)
                if meta.instance_id == room.instance_id && meta.room_version <= room.version =>
            {
                meta
            }
            Some(meta) if meta.instance_id == room.instance_id => {
                // 未提交版本尾部：只忽略落在当前房间热窗口内的未提交行，保留
                // 更早已提交的归档段（seq < 当前房间最早 seq）。
                uncommitted = true;
                meta
            }
            Some(_) => GroupArchiveMeta::default(),
            None => GroupArchiveMeta::default(),
        };
        // 保留边界必须来自实际存在且可见的归档分段：meta.min_seq 可能仍指向
        // 已缺失的首段，不能据此声称还有更早历史。
        let archived_min = if meta.instance_id.is_empty() || meta.instance_id != room.instance_id {
            0
        } else {
            let mut min = 0u64;
            for num in segments.iter().copied() {
                let Some(lines) = self.read_archive_segment(&room.id, num)? else {
                    continue;
                };
                let found = lines
                    .iter()
                    .filter(|line| !uncommitted || line.seq < committed_boundary)
                    .map(|line| line.seq)
                    .min();
                if let Some(found) = found {
                    if min == 0 || found < min {
                        min = found;
                    }
                    break;
                }
            }
            min
        };
        let room_oldest = room_hot_first;
        let has_older = archived_min > 0 && room_oldest.is_none_or(|first| archived_min < first);
        let retained_from = if archived_min > 0 {
            archived_min.min(room_oldest.unwrap_or(archived_min))
        } else if room_oldest.is_none() {
            0
        } else {
            room_oldest.unwrap_or(0)
        };
        Ok((has_older, retained_from))
    }

    /// 群聊历史向前翻页：合并同实例归档旧行 + 当前房间热窗口，取 `seq < before_seq`
    /// 的最近 `limit` 条（升序返回）；只读取需要的归档分段。
    pub fn history_page_before(
        &self,
        id: &str,
        instance_id: Option<&str>,
        before_seq: u64,
        limit: usize,
    ) -> Result<GroupHistoryPage> {
        let _guard = GROUP_CRITICAL
            .lock()
            .map_err(|_| StoreError::Other("群聊存储锁已毒化".into()))?;
        Self::check_not_delete_blocked(self, id)?;
        let room = self
            .read_room(id)?
            .ok_or_else(|| StoreError::Other(format!("群聊不存在: {id}")))?;
        if let Some(expected) = instance_id {
            if room.instance_id != expected {
                return Err(StoreError::Other(
                    "群聊已被删除重建（实例身份变化），旧历史响应已作废".into(),
                ));
            }
        }
        let all_segments = self.archive_segment_numbers(id)?;
        let room_hot_first = room.lines.first().map(|line| line.seq);
        let committed_boundary = room_hot_first.unwrap_or(room.next_seq);
        let mut uncommitted = false;
        let meta = match self.read_archive_meta_checked(id, &all_segments)? {
            Some(meta)
                if meta.instance_id == room.instance_id && meta.room_version <= room.version =>
            {
                meta
            }
            Some(meta) if meta.instance_id == room.instance_id => {
                uncommitted = true;
                meta
            }
            Some(_) => GroupArchiveMeta::default(),
            None => GroupArchiveMeta::default(),
        };
        let segment_nums = if meta.instance_id.is_empty() {
            Vec::new()
        } else {
            all_segments
        };
        let retained_archived = {
            let mut min = 0u64;
            for num in segment_nums.iter().copied() {
                let Some(lines) = self.read_archive_segment(id, num)? else {
                    continue;
                };
                let found = lines
                    .iter()
                    .filter(|line| !uncommitted || line.seq < committed_boundary)
                    .map(|line| line.seq)
                    .min();
                if let Some(found) = found {
                    if min == 0 || found < min {
                        min = found;
                    }
                    break;
                }
            }
            (min > 0).then_some(min)
        };
        let archived_visible_cap = if uncommitted {
            committed_boundary
        } else {
            u64::MAX
        };
        let limit = limit.max(1);
        let room_candidates: Vec<GroupLine> = room
            .lines
            .iter()
            .filter(|line| line.seq < before_seq)
            .cloned()
            .collect();
        let mut archived_desc: Vec<GroupLine> = Vec::new();
        let max_segment = before_seq.saturating_sub(1) / ARCHIVE_SEGMENT_LINES;
        for num in segment_nums
            .iter()
            .rev()
            .copied()
            .filter(|num| *num <= max_segment)
        {
            if room_candidates.len() + archived_desc.len() >= limit {
                break;
            }
            if let Some(lines) = self.read_archive_segment(id, num)? {
                let mut selected: Vec<GroupLine> = lines
                    .into_iter()
                    .filter(|line| line.seq < before_seq && line.seq < archived_visible_cap)
                    .collect();
                selected.sort_by_key(|line| std::cmp::Reverse(line.seq));
                archived_desc.extend(selected);
            }
        }
        let mut combined = room_candidates;
        combined.extend(archived_desc);
        combined.sort_by_key(|line| std::cmp::Reverse(line.seq));
        combined.truncate(limit);
        combined.sort_by_key(|line| line.seq);
        let oldest_seq = combined.first().map(|line| line.seq).unwrap_or(0);
        let retained_from = match retained_archived {
            Some(min) => min.min(room_hot_first.unwrap_or(min)),
            None if room_hot_first.is_none() => 0,
            None => room_hot_first.unwrap_or(0),
        };
        let has_older = oldest_seq > 0
            && ((retained_archived.is_some_and(|min| min < oldest_seq))
                || room.lines.first().is_some_and(|line| line.seq < oldest_seq));
        Ok(GroupHistoryPage {
            lines: combined,
            oldest_seq,
            has_older,
            retained_from,
        })
    }

    /// 列出全部房间（轻量摘要：不含日志与活动流全文）。
    pub fn list(&self) -> Vec<GroupRoom> {
        let mut out = Vec::new();
        let _guard = match GROUP_CRITICAL.lock() {
            Ok(guard) => guard,
            Err(_) => {
                tracing::warn!("群聊存储锁已毒化，列表按 fail-closed 返回空");
                return out;
            }
        };
        // 先恢复中断的删除事务（codex R9 #9）：恢复失败时 fail-closed 返回空列表
        // （codex R10 #20：不能把恢复失败当成空封锁集继续展示可能仍被暂存的房间）。
        let blocked = match self.recover_delete_transactions_locked() {
            Ok(blocked) => blocked,
            Err(error) => {
                tracing::warn!("群聊删除事务恢复失败，列表按 fail-closed 返回空: {error}");
                return out;
            }
        };
        let entries = match std::fs::read_dir(&self.groups_dir) {
            Ok(entries) => entries,
            Err(_) => return out,
        };
        for entry in entries {
            // codex R10 #20：目录枚举错误不丢弃（flatten）；任一条目读取失败按
            // fail-closed 中止本次列表，避免漏看暂存/封锁房间。
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!("群聊目录枚举失败，列表按 fail-closed 返回空: {error}");
                    return Vec::new();
                }
            };
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|id| is_valid_group_id(id))
            else {
                continue;
            };
            match self.read_room(id) {
                Ok(None) => continue,
                Ok(Some(mut room)) => {
                    // 直接核对本房间的删除事务清单（不只依赖目录枚举出来的 blocked 集）。
                    if let Err(error) = self.ensure_not_delete_blocked(&room.id, &blocked) {
                        tracing::warn!(
                            "群聊 {} 存在未恢复的删除事务，已从列表隐藏: {error}",
                            room.id
                        );
                        continue;
                    }
                    room.lines.clear();
                    room.activities.clear();
                    out.push(room);
                }
                Err(e) => tracing::warn!("跳过无法解析的群聊房间 {}: {e}", path.display()),
            }
        }
        out.sort_by_key(|r| r.created_ts);
        out
    }

    /// 读取完整房间。读取前先恢复中断的删除事务（codex R9 #9）：恢复失败时
    /// fail-closed 封锁该房间（其归档可能仍处于隐藏暂存名，展示会造成
    /// 「房间可见、历史不可达」的假象）。
    pub fn get(&self, id: &str) -> Result<GroupRoom> {
        self.sync_read(id)?
            .ok_or_else(|| StoreError::Other(format!("群聊不存在: {id}")))
    }

    /// 同步只有在确认房间文件不存在时才能发布删除。
    pub fn sync_read(&self, id: &str) -> Result<Option<GroupRoom>> {
        let _guard = GROUP_CRITICAL
            .lock()
            .map_err(|_| StoreError::Other("群聊存储锁已毒化".into()))?;
        let blocked = self.recover_delete_transactions_locked()?;
        self.ensure_not_delete_blocked(id, &blocked)?;
        self.read_room(id)
    }

    /// 新建房间：只在文件**明确不存在**时创建（`version` 必须为 0，写入 1）。
    /// 已存在 → 冲突；读取失败（非 NotFound）→ IO 错误，绝不当作「缺席新建」
    ///（R15 P1-06）。
    pub fn create(&self, room: &mut GroupRoom) -> Result<()> {
        self.write_cas(room, true)
    }

    /// 更新已存在的房间（调用方完成读-改-写）。**版本 CAS**（§4.4）：成功时把
    /// `room.version` 推进到刚写入的版本，同一对象可继续做下一次保存；陈旧快照
    /// （版本不等于磁盘）与「删除后旧快照复活」都返回错误，磁盘内容不变。
    /// 文件不存在（含 version 0 的旧快照）一律失败——新建必须走 [`Self::create`]。
    pub fn save(&self, room: &mut GroupRoom) -> Result<()> {
        self.write_cas(room, false)
    }

    fn write_cas(&self, room: &mut GroupRoom, allow_create: bool) -> Result<()> {
        let _guard = GROUP_CRITICAL
            .lock()
            .map_err(|_| StoreError::Other("群聊存储锁已毒化".into()))?;
        // 写入前先恢复中断的删除事务（codex R9 #9）：否则「归档已暂存、房间仍在」
        // 的中断状态会以原名新建归档，旧历史被永久搁置在隐藏名上。
        let blocked = self.recover_delete_transactions_locked()?;
        if let Err(error) = self.ensure_not_delete_blocked(&room.id, &blocked) {
            return Err(StoreError::Other(format!(
                "群聊 {} 存在未完成的删除事务且恢复失败，已暂时封锁写入，请检查磁盘后重试（{error}）",
                room.id
            )));
        }
        let path = self.room_path(&room.id)?;
        self.validate_or_create_chain(&["bots", "groups"], true)?;
        let current = self.read_room(&room.id)?;
        let next = match (current.as_ref(), allow_create) {
            // 新建：目标必须缺席，内存对象必须是未落盘的新房间。
            (None, true) if room.version == 0 => 1,
            (None, true) => {
                return Err(StoreError::Other(format!(
                    "群聊 {} 的新建对象带着已落盘版本 {}",
                    room.id, room.version
                )))
            }
            (Some(_), true) => {
                return Err(StoreError::Other(format!("群聊 {} 已存在", room.id)));
            }
            // 更新：文件必须在，且磁盘版本必须等于本对象读到的版本。
            (None, false) => {
                return Err(StoreError::Other(format!(
                    "群聊 {} 不存在或已被删除，旧快照不能再写回",
                    room.id
                )))
            }
            (Some(current), false) if current.version == room.version => {
                // 版本相同还要实例相同：删除重建后版本可重来，实例 ID 不会。
                if current.instance_id != room.instance_id {
                    return Err(StoreError::Other(format!(
                        "群聊 {} 的实例身份已变化（删除后重建），旧快照不能再写回",
                        room.id
                    )));
                }
                current.version + 1
            }
            (Some(current), false) => {
                return Err(StoreError::Other(format!(
                    "群聊 {} 已被其他操作修改（磁盘版本 {}，本次基于 {}），请刷新后重试",
                    room.id, current.version, room.version
                )))
            }
        };
        let mut stored = room.clone();
        stored.version = next;
        // 旧房间（无实例 ID）第一次成功更新时物化实例身份，之后删除重建不可复用。
        if stored.instance_id.is_empty() {
            stored.instance_id = new_room_instance_id();
        }
        // 热窗口滚动：将被本次保存移出房间的旧行先按 seq 幂等归档（同实例）。
        // 归档元数据绑定目标房间版本：房间替换失败/崩溃时旧房间看不到未提交归档，
        // 下次保存从旧房间重建；成功提交后归档才对当前版本可见。
        // 归档失败 → 返回错误、不提交房间替换（磁盘仍是裁剪前的完整窗口）。
        if allow_create {
            self.ensure_archived(&stored, 0, 0, &stored.pending_evicted, current.is_none())?;
        } else if let Some(current) = current.as_ref() {
            let room_seqs: std::collections::HashSet<u64> =
                stored.lines.iter().map(|line| line.seq).collect();
            let mut dropped: Vec<GroupLine> = current
                .lines
                .iter()
                .filter(|line| !room_seqs.contains(&line.seq))
                .cloned()
                .collect();
            for line in &stored.pending_evicted {
                if !room_seqs.contains(&line.seq)
                    && !dropped.iter().any(|existing| existing.seq == line.seq)
                {
                    dropped.push(line.clone());
                }
            }
            // 空热窗口没有 first seq 时，用已提交的 next_seq 作为边界（其后的 seq 都是
            // 失败保存写入的未提交尾行，必须清掉/隐藏；不能传 0 跳过核对）。
            let committed_boundary = current
                .lines
                .first()
                .map(|line| line.seq)
                .unwrap_or(current.next_seq);
            // 即使本次没有新行移出热窗口也要核对归档：元数据版本领先于当前
            // 房间（或残留热窗口内 seq）的失败保存尾部必须在这里清理。
            self.ensure_archived(
                &stored,
                current.version,
                committed_boundary,
                &dropped,
                false,
            )?;
        }
        let body = serde_json::to_vec(&stored).map_err(StoreError::Json)?;
        atomic_write_group(&path, &body)?;
        // 只有磁盘写成功才推进内存版本/实例：写失败时对象仍与磁盘一致，可原样重试。
        room.version = next;
        room.instance_id = stored.instance_id;
        if allow_create {
            room.pending_evicted.clear();
            // 仅在没有写入新实例归档时清理旧实例归档；新建时带 pending 已由
            // ensure_archived 重建为新实例归档，不能在这里删除。句柄相对删除
            // （codex R7 #5），失败不阻断保存（下次保存重试）。
            let _ = self.remove_legacy_archive_file(&stored.id);
        } else {
            room.pending_evicted.clear();
        }
        Ok(())
    }

    /// 删除房间（与保存共用临界区；删除后旧快照的保存会因版本不匹配被拒绝）。
    /// 对应归档一并删除。codex R8 #3/#4 修正两处：
    /// - 活房间 JSON 与旧实例归档一样走「逐级核验真实目录句柄 + 固定父句柄相对
    ///   操作」，不再 `std::fs::remove_file(&path)`（`bots/groups` 被换成链接/
    ///   junction 时不把删除引到别处，根/中间目录句柄均核对重解析属性）；
    /// - 删除可逆：先在同目录隐藏名**暂存**归档目录、旧归档与活房间 JSON（全部
    ///   句柄相对无覆盖 rename），任一步失败立即还原已暂存对象并报错——归档与
    ///   历史在逻辑删除提交前绝不被销毁；全部暂存完成才算提交。
    ///
    /// codex R9 #9/#10 修正：删除意图先持久化为事务清单（见
    /// [`GroupDeleteTxn`]），每推进一步都同步更新；任何房间读、写、删除入口先
    /// 按清单恢复中断的事务（staging=还原公共名，committed=核验身份后清理），
    /// 「归档已改名、活房间未改名」之间崩溃不再留下可见房间 + 不可达历史，写入
    /// 也不会以原名新建归档；不可逆清理前逐个核对暂存对象身份（staging 时记录
    /// dev:ino / volume:index），清单与现物不一致时保留对象不销毁。
    pub fn delete(&self, id: &str) -> Result<bool> {
        self.delete_checked(id, None)
    }

    /// 远端删除必须仍命中读到的实例和版本，并避开运行中的房间。
    pub fn delete_checked(&self, id: &str, expected: Option<(&str, u64)>) -> Result<bool> {
        let _guard = GROUP_CRITICAL
            .lock()
            .map_err(|_| StoreError::Other("群聊存储锁已毒化".into()))?;
        // 先恢复全部未完成事务（含本 id 可能存在的上一轮删除清单）。
        let blocked = self.recover_delete_transactions_locked()?;
        if let Err(error) = self.ensure_not_delete_blocked(id, &blocked) {
            return Err(StoreError::Other(format!(
                "群聊 {id} 存在未完成的删除事务且恢复失败，已暂时封锁该房间，请检查磁盘后重试（{error}）"
            )));
        }
        let _ = self.room_path(id)?;
        if let Some((instance, version)) = expected {
            let Some(room) = self.read_room(id)? else {
                return Ok(false);
            };
            if room.instance_id != instance || room.version != version || room.running {
                return Ok(false);
            }
        }
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        if self.read_delete_txn(id)?.is_some() {
            // 恢复后清单仍在（不可达）——防御性拒绝，避免叠加事务。
            return Err(StoreError::Other(format!(
                "群聊 {id} 的删除事务清单仍在，拒绝开启新一轮删除"
            )));
        }
        let mut txn = GroupDeleteTxn {
            id: id.to_string(),
            state: "staging".to_string(),
            archive: GroupDeleteTxnSlot::default(),
            legacy: GroupDeleteTxnSlot::default(),
            room: GroupDeleteTxnSlot::default(),
        };
        // 先落盘删除意图（staging 清单），再做任何改名（#9：崩溃可恢复）。
        self.write_delete_txn(&txn)?;
        if let Err(error) = self.stage_all_delete_slots_locked(&mut txn) {
            // 暂存中断：立即尝试还原已暂存对象（无覆盖改回公共名）。
            let failures = self.restore_delete_staging_locked(&mut txn)?;
            if failures.is_empty() {
                self.remove_delete_txn(id)?;
                return Err(StoreError::Other(format!(
                    "群聊 {id} 删除失败（对象已保持原样）: {error}"
                )));
            }
            return Err(StoreError::Other(format!(
                "群聊 {id} 删除失败（{error}）；部分已暂存对象未能立即还原，清单已保留，\
                 下次访问将自动还原: {}",
                failures.join("；")
            )));
        }
        // 提交点：state=committed 已落盘（三个公共名同时消失）。
        let existed = txn.room.staged.is_some();
        let all_cleared = self.cleanup_delete_staging_locked(&mut txn)?;
        if all_cleared {
            self.remove_delete_txn(id)?;
        } else {
            tracing::warn!(
                "群聊 {id} 已逻辑删除，但部分暂存对象未能清理（身份核对未过或删除失败），\
                 对象与清单已保留，下次访问自动重试"
            );
        }
        Ok(existed)
    }

    /// 删除事务清单路径：`<groups>/.rclaw-delete-txn-<id>.txn`（非 `.json` 后缀，
    /// [`GroupStore::list`] 与房间读取不会把它误当房间）。
    fn delete_txn_path(&self, id: &str) -> PathBuf {
        self.groups_dir.join(format!(".rclaw-delete-txn-{id}.txn"))
    }

    fn write_delete_txn(&self, txn: &GroupDeleteTxn) -> Result<()> {
        validate_delete_txn(&txn.id, txn)?;
        let body = serde_json::to_vec_pretty(txn).map_err(StoreError::Json)?;
        self.validate_or_create_chain(&["bots", "groups"], true)?;
        atomic_write_group(&self.delete_txn_path(&txn.id), &body)
    }

    fn remove_delete_txn(&self, id: &str) -> Result<()> {
        match std::fs::remove_file(self.delete_txn_path(id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StoreError::Io(error)),
        }
    }

    fn read_delete_txn(&self, id: &str) -> Result<Option<GroupDeleteTxn>> {
        let path = self.delete_txn_path(id);
        let Some(raw) = self.read_group_file(&path)? else {
            return Ok(None);
        };
        let txn: GroupDeleteTxn = serde_json::from_slice(&raw).map_err(|error| {
            StoreError::Other(format!(
                "群聊 {id} 的删除事务清单损坏（{error}），请人工处理 {}",
                path.display()
            ))
        })?;
        if txn.id != id {
            return Err(StoreError::Other(format!(
                "群聊 {id} 的删除事务清单 id 不匹配（清单记录 {}），请人工处理 {}",
                txn.id,
                path.display()
            )));
        }
        validate_delete_txn(id, &txn)?;
        Ok(Some(txn))
    }

    /// 生成新的隐藏暂存名（nonce 碰撞概率可忽略；AlreadyExists 由改名调用方换名重试）。
    fn fresh_delete_hidden_name(id: &str, slot: DeleteSlot) -> String {
        format!(
            ".rclaw-deleting-{id}.{:016x}.{}",
            rand::random::<u64>(),
            slot.hidden_suffix()
        )
    }

    /// 幂等推进单个对象的暂存：身份捕获 → 落盘 pending → 无覆盖改名 → 落盘
    /// staged。每一步都先把下一步要用的信息写进清单（崩溃后恢复可精确区分
    /// 「改名前/改名后」）。对象本就不存在时直接完成（槽保持空）。
    fn stage_delete_slot_locked(&self, txn: &mut GroupDeleteTxn, slot: DeleteSlot) -> Result<()> {
        if slot.slot(txn).staged.is_some() {
            return Ok(());
        }
        if slot.slot(txn).pending.is_some() {
            // 只会出现在恢复中断后未走恢复路径的调用序列里；拒绝叠加。
            return Err(StoreError::Other(format!(
                "群聊 {} 的{}存在未完成的暂存记录，先恢复后再试",
                txn.id,
                slot.label()
            )));
        }
        let public = slot.public_name(&txn.id);
        let public_path = join_fs_parts(&self.base, slot.dir_parts(), &public);
        let identity = match entry_object_identity(&public_path).map_err(StoreError::Io)? {
            None => return Ok(()),
            Some(identity) if identity.is_empty() => {
                return Err(StoreError::Other(format!(
                    "无法核对群聊 {} 的{}身份（可能是符号链接/重解析点），已取消删除",
                    txn.id,
                    slot.label()
                )));
            }
            Some(identity) => identity,
        };
        let mut hidden = Self::fresh_delete_hidden_name(&txn.id, slot);
        {
            let entry = slot.slot_mut(txn);
            entry.pending = Some(hidden.clone());
            entry.identity = Some(identity);
        }
        // 先记录「即将改名」再改名（#9：崩溃后恢复据此还原或补齐）。
        self.write_delete_txn(txn)?;
        for _ in 0..16 {
            match rename_in_dir_handle_relative(
                &self.base,
                slot.dir_parts(),
                &public,
                &hidden,
                slot.expect_dir(),
            ) {
                Ok(Some(moved)) => {
                    let expected = slot.slot(txn).identity.clone().unwrap_or_default();
                    // codex R9 #10：暂存过程中对象被换掉时不得接管它（更不能把清单
                    // 记录的身份改成替换对象的身份——否则后续清理会递归删掉无关
                    // 目录）。尽量无覆盖改回公共名恢复原状后失败退出；改不回则保留
                    // 清单（原身份不变）供恢复路径 fail-closed 封锁并人工处理。
                    if !moved.is_empty() && !expected.is_empty() && moved != expected {
                        // 只能尝试还原实际移走的 B，不能把后来占据隐藏名的 C 发布到公共名。
                        let mut parts = slot.dir_parts().to_vec();
                        parts.push(&hidden);
                        let restored = verify_entry_identity_handle_relative(
                            &self.base,
                            &parts,
                            &moved,
                            slot.expect_dir(),
                        )
                        .unwrap_or(false)
                            && matches!(
                                rename_in_dir_handle_relative(
                                    &self.base,
                                    slot.dir_parts(),
                                    &hidden,
                                    &public,
                                    slot.expect_dir(),
                                ),
                                Ok(Some(actual)) if actual == moved
                            );
                        if restored {
                            let entry = slot.slot_mut(txn);
                            entry.pending = None;
                            entry.staged = None;
                            entry.identity = None;
                        } else {
                            let entry = slot.slot_mut(txn);
                            entry.pending = None;
                            entry.staged = Some(hidden.clone());
                        }
                        let _ = self.write_delete_txn(txn);
                        return Err(StoreError::Other(format!(
                            "群聊 {} 的{}在暂存期间被替换（清单 {expected}，实际 {moved}），已取消删除",
                            txn.id,
                            slot.label()
                        )));
                    }
                    {
                        let entry = slot.slot_mut(txn);
                        entry.pending = None;
                        entry.staged = Some(hidden.clone());
                        // 身份始终保留暂存前核验的值（Windows 句柄身份与之一致时
                        // 才写回），绝不改成替换对象的身份。
                        if !moved.is_empty() {
                            entry.identity = Some(moved);
                        }
                    }
                    self.write_delete_txn(txn)?;
                    return Ok(());
                }
                Ok(None) => {
                    // codex R10 #18：记录期望身份后源对象消失 = 暂存失败（不是静默
                    // 「槽为空」）。清掉本槽记录并回传错误，由 delete() 回滚其它槽。
                    let entry = slot.slot_mut(txn);
                    entry.pending = None;
                    entry.staged = None;
                    entry.identity = None;
                    self.write_delete_txn(txn)?;
                    return Err(StoreError::Other(format!(
                        "群聊 {} 的{}在记录暂存意图后消失，已按暂存失败处理",
                        txn.id,
                        slot.label()
                    )));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    // 隐藏名碰撞（几乎不可能）：换名重试；清单同步更新 pending。
                    hidden = Self::fresh_delete_hidden_name(&txn.id, slot);
                    slot.slot_mut(txn).pending = Some(hidden.clone());
                    self.write_delete_txn(txn)?;
                }
                Err(error) => return Err(StoreError::Io(error)),
            }
        }
        Err(StoreError::Other(
            "无法为群聊删除生成唯一暂存名，已取消（对象保持原样）".into(),
        ))
    }

    fn stage_all_delete_slots_locked(&self, txn: &mut GroupDeleteTxn) -> Result<()> {
        self.stage_delete_slot_locked(txn, DeleteSlot::Archive)?;
        self.stage_delete_slot_locked(txn, DeleteSlot::Legacy)?;
        self.stage_delete_slot_locked(txn, DeleteSlot::Room)?;
        // codex R10 #18：提交点之前重新打开并核验每个已暂存目标仍是清单记录的精确
        // 对象——最后一次源 fstatat 之后的替换/消失不得逃过 staging 检查进入
        // committed 并销毁其它槽。任一目标消失/身份不符按暂存失败处理（delete()
        // 会回滚已暂存对象，清单保留 fail-closed）。
        for slot in [DeleteSlot::Archive, DeleteSlot::Legacy, DeleteSlot::Room] {
            let Some(hidden) = slot.slot(txn).staged.clone() else {
                continue;
            };
            let expected = slot.slot(txn).identity.clone().unwrap_or_default();
            if expected.trim().is_empty() {
                return Err(StoreError::Other(format!(
                    "群聊 {} 的{}缺少暂存对象身份，已按暂存失败处理",
                    txn.id,
                    slot.label()
                )));
            }
            let mut parts = slot.dir_parts().to_vec();
            parts.push(&hidden);
            match verify_entry_identity_handle_relative(
                &self.base,
                &parts,
                &expected,
                slot.expect_dir(),
            ) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(StoreError::Other(format!(
                        "群聊 {} 的{}暂存目标在提交前消失或身份不符，已按暂存失败处理",
                        txn.id,
                        slot.label()
                    )));
                }
                Err(error) => return Err(StoreError::Io(error)),
            }
        }
        // 提交写失败时回滚仍须以 staging 记录各槽的恢复进度。
        let mut committed = txn.clone();
        committed.state = "committed".to_string();
        self.write_delete_txn(&committed)?;
        *txn = committed;
        Ok(())
    }

    /// 还原（staging 恢复 / 暂存失败回滚）：把已暂存（或已选名未改名）的对象恢复
    /// 到公共名。全部成功返回空失败表并把槽清空（清单同步落盘）；任一失败保留
    /// 清单待下次恢复重试。codex R9 #10：还原同样走无覆盖改名；暂存源缺失按失败
    /// 上报；公共名已被占用时若与暂存对象是同一对象（linkat 退路的崩溃残留），
    /// 只移除我们自己的隐藏链接。
    fn restore_delete_staging_locked(&self, txn: &mut GroupDeleteTxn) -> Result<Vec<String>> {
        validate_delete_txn(&txn.id, txn)?;
        if txn.state != "staging" {
            return Err(StoreError::Other("拒绝回滚已提交的群聊删除事务".into()));
        }
        let mut failures: Vec<String> = Vec::new();
        for slot in [DeleteSlot::Room, DeleteSlot::Legacy, DeleteSlot::Archive] {
            let (hidden, expected) = {
                let entry = slot.slot(txn);
                (
                    (entry.staged.clone(), entry.pending.clone()),
                    entry.identity.clone(),
                )
            };
            let hidden = match hidden {
                (Some(staged), _) => Some(staged),
                (None, Some(pending)) => {
                    // 改名尚未确认完成：公共名仍在且身份就是清单对象 → 改名没发生，
                    // 清掉记录即可；公共名不在 → 改名已发生，按已暂存还原。公共名被
                    // 别的对象占据时不能盲信「改名没发生」而丢掉隐藏的暂存对象：
                    // 只有隐藏名确为清单对象才继续还原（随后无覆盖改名会报冲突并保留
                    // 清单），否则按恢复失败封锁待人工处理（codex R9 #10）。
                    let public_path =
                        join_fs_parts(&self.base, slot.dir_parts(), &slot.public_name(&txn.id));
                    let hidden_path = join_fs_parts(&self.base, slot.dir_parts(), &pending);
                    match entry_object_identity(&public_path) {
                        Ok(Some(public_identity)) => {
                            let public_matches_expected =
                                expected.as_deref().is_some_and(|expected| {
                                    !expected.is_empty() && public_identity == expected
                                });
                            if public_matches_expected {
                                // linkat 退路（其它 Unix/Android 文件槽）在「链接已建、
                                // 源目录项未删」之间崩溃时，公共名与隐藏名是同一对象的
                                // 两个名字——清槽前只移除我们自己的隐藏链接，避免恢复
                                // 后在 groups 目录里留下孤儿隐藏名（codex R9 #10）。
                                // codex R10 #21：清理失败/隐藏名被替换时绝不忽略失败后
                                // 清槽——保留清单条目待重试/人工处理。
                                let mut cleanup_ok = true;
                                match entry_object_identity(&hidden_path) {
                                    Ok(None) => {
                                        // 上次重复链接清理若已把隐藏链接移入确定性清理目录后
                                        // 崩溃，这里继续完成清理（codex R10 #19/#21）。
                                        #[cfg(unix)]
                                        if !slot.expect_dir()
                                            && !expected.as_deref().unwrap_or_default().is_empty()
                                        {
                                            if let Err(error) = unix_remove_staged_entry(
                                                &self.base,
                                                slot.dir_parts(),
                                                &pending,
                                                expected.as_deref().unwrap_or_default(),
                                                false,
                                            ) {
                                                failures.push(format!(
                                                    "{}恢复失败：无法完成重复隐藏链接 {pending} 的清理: {error}",
                                                    slot.label()
                                                ));
                                                cleanup_ok = false;
                                            }
                                        }
                                    }
                                    Ok(Some(hidden_identity))
                                        if !hidden_identity.is_empty()
                                            && hidden_identity == public_identity =>
                                    {
                                        if slot.expect_dir() {
                                            failures.push(format!(
                                                "{}恢复失败：公共名与隐藏目录 {pending} 同时指向清单对象，保留清单待人工处理",
                                                slot.label()
                                            ));
                                            cleanup_ok = false;
                                        } else {
                                            let mut parts = slot.dir_parts().to_vec();
                                            parts.push(&pending);
                                            if let Err(error) = remove_file_handle_relative(
                                                &self.base,
                                                &parts,
                                                Some(hidden_identity.as_str()),
                                            ) {
                                                failures.push(format!(
                                                    "{}恢复失败：无法移除重复隐藏链接 {pending}: {error}",
                                                    slot.label()
                                                ));
                                                cleanup_ok = false;
                                            }
                                        }
                                    }
                                    Ok(Some(_)) => {
                                        failures.push(format!(
                                            "{}恢复失败：公共名已是清单对象但隐藏名 {pending} 指向其它对象，保留清单待人工处理",
                                            slot.label()
                                        ));
                                        cleanup_ok = false;
                                    }
                                    Err(error) => {
                                        failures.push(format!(
                                            "{}恢复失败（无法核对隐藏名 {pending}）: {error}",
                                            slot.label()
                                        ));
                                        cleanup_ok = false;
                                    }
                                }
                                if cleanup_ok {
                                    let entry = slot.slot_mut(txn);
                                    entry.pending = None;
                                    entry.identity = None;
                                    self.write_delete_txn(txn)?;
                                }
                                None
                            } else {
                                match entry_object_identity(&hidden_path) {
                                    Ok(Some(hidden_identity))
                                        if !hidden_identity.is_empty()
                                            && expected.as_deref()
                                                == Some(hidden_identity.as_str()) =>
                                    {
                                        Some(pending)
                                    }
                                    Ok(_) => {
                                        failures.push(format!(
                                            "{}恢复失败：公共名被其它对象占用且暂存对象 {pending} \
                                             身份无法确认，保留清单待人工处理",
                                            slot.label()
                                        ));
                                        None
                                    }
                                    Err(error) => {
                                        failures.push(format!(
                                            "{}恢复失败（无法核对暂存 {pending}）: {error}",
                                            slot.label()
                                        ));
                                        None
                                    }
                                }
                            }
                        }
                        Ok(None) => Some(pending),
                        Err(error) => {
                            failures.push(format!(
                                "{}恢复失败（无法核对公共名，保留在 {pending}）: {error}",
                                slot.label()
                            ));
                            None
                        }
                    }
                }
                (None, None) => None,
            };
            let Some(hidden) = hidden else { continue };
            let public = slot.public_name(&txn.id);
            let public_path = join_fs_parts(&self.base, slot.dir_parts(), &public);
            // codex R9 #10：还原前同样核对暂存对象身份——隐藏名被替换时绝不把
            // 无关对象改回公共名。清单缺失身份按无法核验处理（fail closed）。
            let hidden_path = join_fs_parts(&self.base, slot.dir_parts(), &hidden);
            let expected = match expected {
                Some(identity) if !identity.is_empty() => identity,
                _ => {
                    failures.push(format!(
                        "{}还原失败：清单缺少暂存对象身份（保留在 {hidden}）",
                        slot.label()
                    ));
                    continue;
                }
            };
            match entry_object_identity(&hidden_path) {
                Ok(Some(current)) if !current.is_empty() && current == expected => {}
                Ok(Some(current)) => {
                    failures.push(format!(
                        "{}还原失败：暂存对象身份与清单不一致（清单 {expected}，现 {current}），\
                         保留在 {hidden}",
                        slot.label()
                    ));
                    continue;
                }
                Ok(None) => {
                    // codex R10 #19：隐藏名缺失可能是「还原改名已成功、清单尚未更新」
                    // 的崩溃残留——公共名恰是清单记录的精确对象时接受为已完成还原并
                    // 清槽，不再永久阻塞房间。
                    match entry_object_identity(&public_path) {
                        Ok(Some(public_identity))
                            if !public_identity.is_empty() && public_identity == expected =>
                        {
                            // 若崩溃发生在确定性清理目录内（重复链接清理），继续完成
                            // 清理目录里已核验对象的删除；失败则保留清单 fail-closed。
                            #[cfg(unix)]
                            if let Err(error) = unix_remove_staged_entry(
                                &self.base,
                                slot.dir_parts(),
                                &hidden,
                                &expected,
                                slot.expect_dir(),
                            ) {
                                failures.push(format!(
                                    "{}还原失败：接受已完成还原时无法清理残留清理目录（{hidden}）: {error}",
                                    slot.label()
                                ));
                                continue;
                            }
                            let entry = slot.slot_mut(txn);
                            entry.pending = None;
                            entry.staged = None;
                            entry.identity = None;
                            self.write_delete_txn(txn)?;
                            continue;
                        }
                        _ => {}
                    }
                    failures.push(format!(
                        "{}还原失败：暂存对象 {hidden} 已消失，无法还原",
                        slot.label()
                    ));
                    continue;
                }
                Err(error) => {
                    failures.push(format!(
                        "{}还原失败（无法核对暂存对象身份，保留在 {hidden}）: {error}",
                        slot.label()
                    ));
                    continue;
                }
            }
            match rename_in_dir_handle_relative(
                &self.base,
                slot.dir_parts(),
                &hidden,
                &public,
                slot.expect_dir(),
            ) {
                Ok(Some(moved_identity)) if moved_identity == expected => {
                    // 还原成功：清槽并落盘。
                    let entry = slot.slot_mut(txn);
                    entry.pending = None;
                    entry.staged = None;
                    entry.identity = None;
                    self.write_delete_txn(txn)?;
                }
                Ok(Some(moved_identity)) => {
                    failures.push(format!(
                        "{}还原失败：改名期间对象身份变化（清单 {expected}，实际 {moved_identity}），\
                         保留在 {hidden}",
                        slot.label()
                    ));
                }
                Ok(None) => {
                    // codex R10 #19：改名已成功后、清单更新前崩溃 → 隐藏名缺失但公共
                    // 名已是清单记录的精确对象：协调两个名字并接受已完成还原。
                    match entry_object_identity(&public_path) {
                        Ok(Some(public_identity))
                            if !public_identity.is_empty() && public_identity == expected =>
                        {
                            #[cfg(unix)]
                            if let Err(error) = unix_remove_staged_entry(
                                &self.base,
                                slot.dir_parts(),
                                &hidden,
                                &expected,
                                slot.expect_dir(),
                            ) {
                                failures.push(format!(
                                    "{}还原失败：接受已完成还原时无法清理残留清理目录（{hidden}）: {error}",
                                    slot.label()
                                ));
                                continue;
                            }
                            let entry = slot.slot_mut(txn);
                            entry.pending = None;
                            entry.staged = None;
                            entry.identity = None;
                            self.write_delete_txn(txn)?;
                        }
                        _ => failures.push(format!(
                            "{}还原失败：暂存对象 {hidden} 已消失，无法还原",
                            slot.label()
                        )),
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    // 公共名被占用：可能是 linkat 退路「链接已建、源未删」的崩溃
                    // 残留——公共名与隐藏名是同一对象时只需移除隐藏链接。
                    if !slot.expect_dir()
                        && self.restore_slot_duplicate_link(txn, slot, &hidden, &public_path)
                    {
                        continue;
                    }
                    failures.push(format!(
                        "{}还原失败：公共名已被其它对象占用（保留暂存 {hidden}）",
                        slot.label()
                    ));
                }
                Err(error) => {
                    failures.push(format!(
                        "{}还原失败（保留暂存 {hidden}）: {error}",
                        slot.label()
                    ));
                }
            }
        }
        Ok(failures)
    }

    /// 还原时发现公共名已被占用：核对「公共名对象 == 隐藏名对象 == 清单身份」，
    /// 三者一致（linkat 退路崩溃残留：链接已建、源目录项未删）时只移除我们自己的
    /// 隐藏链接并清槽；返回是否处理成功。
    fn restore_slot_duplicate_link(
        &self,
        txn: &mut GroupDeleteTxn,
        slot: DeleteSlot,
        hidden: &str,
        public_path: &Path,
    ) -> bool {
        let expected = slot.slot(txn).identity.clone();
        let hidden_path = join_fs_parts(&self.base, slot.dir_parts(), hidden);
        let (Ok(Some(public_identity)), Ok(Some(hidden_identity))) = (
            entry_object_identity(public_path),
            entry_object_identity(&hidden_path),
        ) else {
            return false;
        };
        if public_identity.is_empty()
            || hidden_identity.is_empty()
            || hidden_identity != public_identity
            || expected.as_deref() != Some(hidden_identity.as_str())
        {
            return false;
        }
        let mut parts = slot.dir_parts().to_vec();
        parts.push(hidden);
        if remove_file_handle_relative(&self.base, &parts, Some(hidden_identity.as_str())).is_err()
        {
            return false;
        }
        let entry = slot.slot_mut(txn);
        entry.pending = None;
        entry.staged = None;
        entry.identity = None;
        self.write_delete_txn(txn).is_ok()
    }

    /// 不可逆清理（committed 恢复 / 提交后清理）：逐槽核对暂存对象当前身份与清单
    /// 记录一致后才销毁（codex R9 #10）；对象已消失视为已清理；身份不一致或不可
    /// 核对一律保留（fail closed）。返回是否全部清理完成。
    fn cleanup_delete_staging_locked(&self, txn: &mut GroupDeleteTxn) -> Result<bool> {
        validate_delete_txn(&txn.id, txn)?;
        if txn.state != "committed" {
            return Err(StoreError::Other("拒绝清理未提交的群聊删除事务".into()));
        }
        let mut all_cleared = true;
        for slot in [DeleteSlot::Archive, DeleteSlot::Legacy, DeleteSlot::Room] {
            let Some(hidden) = slot.slot(txn).staged.clone() else {
                continue;
            };
            let expected = slot.slot(txn).identity.clone().unwrap_or_default();
            if expected.trim().is_empty() {
                tracing::warn!(
                    "群聊 {} 的暂存{}缺少清单身份，拒绝销毁（保留在 {hidden}）",
                    txn.id,
                    slot.label()
                );
                all_cleared = false;
                continue;
            }
            #[cfg(unix)]
            let removal = unix_remove_staged_entry(
                &self.base,
                slot.dir_parts(),
                &hidden,
                &expected,
                slot.expect_dir(),
            );
            #[cfg(not(unix))]
            let removal = {
                let hidden_path = join_fs_parts(&self.base, slot.dir_parts(), &hidden);
                match entry_object_identity(&hidden_path) {
                    Ok(None) => Ok(()),
                    Ok(Some(current)) if !current.is_empty() && current == expected => {
                        let mut parts = slot.dir_parts().to_vec();
                        parts.push(&hidden);
                        if slot.expect_dir() {
                            remove_tree_handle_relative(
                                &self.base,
                                &parts,
                                Some(expected.as_str()),
                            )
                        } else {
                            remove_file_handle_relative(
                                &self.base,
                                &parts,
                                Some(expected.as_str()),
                            )
                        }
                    }
                    Ok(Some(current)) => Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "暂存对象身份与清单不一致（清单 {expected}，实际 {current}），已拒绝删除"
                        ),
                    )),
                    Err(error) => Err(error),
                }
            };
            match removal {
                Ok(()) => {
                    let entry = slot.slot_mut(txn);
                    entry.staged = None;
                    entry.identity = None;
                    self.write_delete_txn(txn)?;
                }
                Err(error) => {
                    tracing::warn!(
                        "群聊 {} 已逻辑删除，但清理暂存{}失败（保留清单与对象）: {error}",
                        txn.id,
                        slot.label()
                    );
                    all_cleared = false;
                }
            }
        }
        Ok(all_cleared)
    }

    /// 恢复所有未完成删除事务（须持 [`GROUP_CRITICAL`]）：staging → 还原公共名；
    /// committed → 核验身份后清理。返回恢复失败、需要 fail-closed 封锁的房间 id。
    fn recover_delete_transactions_locked(&self) -> Result<std::collections::HashSet<String>> {
        let mut blocked = std::collections::HashSet::new();
        if !self.validate_or_create_chain(&["bots", "groups"], false)? {
            return Ok(blocked);
        }
        let entries = match std::fs::read_dir(&self.groups_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(blocked),
            Err(error) => return Err(StoreError::Io(error)),
        };
        let mut ids: Vec<String> = Vec::new();
        for entry in entries {
            // codex R10 #20：枚举错误必须传播，不能 flatten 丢掉某个事务清单后把
            // 仍处于暂存态的房间当正常房间放行。
            let entry = entry.map_err(StoreError::Io)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(id) = name
                .strip_prefix(".rclaw-delete-txn-")
                .and_then(|rest| rest.strip_suffix(".txn"))
            {
                // codex R10 #4：清单文件名里的 id 也必须是合法群聊 id，非法名字不参与
                // 任何文件系统操作。
                if is_valid_group_id(id) {
                    ids.push(id.to_string());
                } else {
                    tracing::warn!("忽略非法群聊删除事务清单文件名: {name}");
                }
            }
        }
        for id in ids {
            match self.step_delete_txn_locked(&id) {
                Ok(true) => {}
                Ok(false) => {
                    blocked.insert(id);
                }
                Err(error) => {
                    tracing::warn!(
                        "群聊 {id} 的删除事务恢复失败（保留清单，暂封锁该房间）: {error}"
                    );
                    blocked.insert(id);
                }
            }
        }
        Ok(blocked)
    }

    /// 恢复单个 id 的删除事务（幂等，可反复调用）。Ok(true) = 清单已终结；
    /// Ok(false) = 恢复未完成（清单保留，房间封锁待重试）。
    fn step_delete_txn_locked(&self, id: &str) -> Result<bool> {
        // codex R10 #4：任何文件系统操作之前先校验 id；非法 id 不拼路径。
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        let Some(mut txn) = self.read_delete_txn(id)? else {
            return Ok(true);
        };
        match txn.state.as_str() {
            "staging" => {
                let failures = self.restore_delete_staging_locked(&mut txn)?;
                if failures.is_empty() {
                    self.remove_delete_txn(id)?;
                    Ok(true)
                } else {
                    tracing::warn!(
                        "群聊 {id} 的删除事务还原未完成，清单保留待重试: {}",
                        failures.join("；")
                    );
                    Ok(false)
                }
            }
            "committed" => {
                let all_cleared = self.cleanup_delete_staging_locked(&mut txn)?;
                if all_cleared {
                    self.remove_delete_txn(id)?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            other => Err(StoreError::Other(format!(
                "群聊 {id} 的删除事务清单状态未知（{other:?}），请人工处理"
            ))),
        }
    }

    /// 已持锁调用方使用的封锁检查：恢复事务并拒绝访问恢复失败的房间。
    fn check_not_delete_blocked(store: &GroupStore, id: &str) -> Result<()> {
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        let blocked = store.recover_delete_transactions_locked()?;
        store.ensure_not_delete_blocked(id, &blocked)
    }

    /// 允许访问/写/删某房间前再直接核对该 id 的删除事务清单（codex R10 #20）：
    /// 即使目录枚举漏掉/并发出现该清单，manifest 仍在就尝试推进恢复，失败或仍
    /// 存在则按封锁处理。
    fn ensure_not_delete_blocked(
        &self,
        id: &str,
        blocked: &std::collections::HashSet<String>,
    ) -> Result<()> {
        let blocked_error = || {
            StoreError::Other(format!(
                "群聊 {id} 存在未完成的删除事务且恢复失败，已暂时封锁访问，请检查磁盘后重试"
            ))
        };
        if blocked.contains(id) {
            return Err(blocked_error());
        }
        if !is_valid_group_id(id) {
            return Ok(());
        }
        match std::fs::symlink_metadata(self.delete_txn_path(id)) {
            Ok(_) => match self.step_delete_txn_locked(id) {
                Ok(true) => Ok(()),
                Ok(false) => Err(blocked_error()),
                Err(error) => {
                    tracing::warn!(
                        "群聊 {id} 的删除事务清单直接核对失败（保留清单，暂封锁该房间）: {error}"
                    );
                    Err(blocked_error())
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StoreError::Io(error)),
        }
    }

    /// 句柄相对删除旧实例归档文件 `<archive>/<id>.json`（codex R7 #5）：不按
    /// 完整路径解析（`groups` / `.archive` 被换成链接时不得把删除引到别处）。
    /// 文件不存在按成功处理；删除失败仅在 `delete`（必须清干净）里返回错误。
    fn remove_legacy_archive_file(&self, id: &str) -> Result<()> {
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        let leaf = format!("{id}.json");
        let path = join_fs_parts(&self.base, &["bots", "groups", ".archive"], &leaf);
        let identity = match entry_object_identity(&path).map_err(StoreError::Io)? {
            None => return Ok(()),
            Some(identity) if identity.trim().is_empty() => {
                return Err(StoreError::Other(
                    "旧实例归档文件身份不可核对（可能是符号链接/重解析点），已拒绝删除".into(),
                ));
            }
            Some(identity) => identity,
        };
        remove_file_handle_relative(
            &self.base,
            &["bots", "groups", ".archive", &leaf],
            Some(identity.as_str()),
        )
        .map_err(StoreError::Io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def() -> BotDef {
        BotDef {
            title: "研究员".into(),
            description: "负责检索与取证".into(),
            persona: "你是一名严谨的研究员。".into(),
            provider: None,
            model: None,
            effort: None,
            denied_tools: vec![],
        }
    }

    #[test]
    fn bot_model_and_effort_round_trip_without_changing_legacy_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        let mut bot = def();
        store.save("analyst", bot.clone()).unwrap();
        let legacy = store.get("analyst").unwrap();
        assert!(legacy.model.is_none() && legacy.effort.is_none());
        bot.model = Some("glm-5.4".into());
        bot.effort = Some("high".into());
        assert!(store.save("analyst", bot.clone()).is_err());
        bot.provider = Some("zhipu".into());
        store.save("analyst", bot).unwrap();
        let loaded = store.get("analyst").unwrap();
        assert_eq!(loaded.model.as_deref(), Some("glm-5.4"));
        assert_eq!(loaded.effort.as_deref(), Some("high"));
    }

    #[test]
    fn bot_name_validation() {
        assert!(is_valid_bot_name("a"));
        assert!(is_valid_bot_name("research-2_x"));
        assert!(!is_valid_bot_name("A")); // 大写
        assert!(!is_valid_bot_name("-x")); // 非法开头
        assert!(!is_valid_bot_name("x!")); // 非法字符
        assert!(!is_valid_bot_name("")); // 空
        assert!(!is_valid_bot_name(&"x".repeat(33))); // 超长
                                                      // 保留名拒绝（@user 升级 / 主 persona 身份 / 全量指称不得被劫持）。
        for reserved in RESERVED_BOT_NAMES {
            assert!(!is_valid_bot_name(reserved), "{reserved} 是保留名");
        }
        assert!(is_valid_bot_name("userbot")); // 前缀撞保留名但整体不同 → 允许
    }

    #[test]
    fn berkshire_bots_install_with_independent_memory() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.seed_berkshire_bots().unwrap();

        assert_eq!(store.list().len(), 4);
        for (name, title, focus) in [
            ("duan", "段永平", "护城河"),
            ("buffett", "巴菲特", "安全边际"),
            ("munger", "芒格", "竞争"),
            ("lilu", "李录", "永久性资本损失"),
        ] {
            let bot = store.get(name).unwrap();
            assert_eq!(bot.title, title);
            assert!(bot.description.contains(focus));
            assert!(bot.persona.contains(focus));
            assert!(bot.provider.is_none());
            assert!(store.bots_dir.join(name).join("memory").is_dir());
        }
    }

    #[test]
    fn berkshire_bots_preserve_existing_definitions_edits_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("duan", def()).unwrap();
        store.seed_berkshire_bots().unwrap();
        assert_eq!(store.get("duan").unwrap().title, "研究员");
        assert_eq!(store.list().len(), 4);

        store.save("munger", def()).unwrap();
        assert!(store.delete("buffett").unwrap());
        store.seed_berkshire_bots().unwrap();
        assert_eq!(store.get("munger").unwrap().title, "研究员");
        assert!(store.get("buffett").is_err());
        assert_eq!(store.list().len(), 3);
    }

    #[test]
    fn restore_builtin_keeps_memory_and_distinguishes_user_bots() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("duan", def()).unwrap();
        store.seed_berkshire_bots().unwrap();
        let templates = store.builtin_templates().unwrap();
        assert_eq!(templates.len(), 3);
        assert!(!templates.contains_key("duan"));
        assert!(store.restore_builtin("duan", false).is_err());
        assert!(store.restore_builtin("duan", true).is_err());
        assert!(store.restore_builtin("../other", true).is_err());
        assert_eq!(store.get("duan").unwrap().title, "研究员");

        let note = store.bots_dir.join("buffett/memory/MEMORY.md");
        std::fs::write(&note, "保留").unwrap();
        let mut changed = def();
        changed.provider = Some("custom".into());
        changed.denied_tools.push("shell".into());
        store.save("buffett", changed).unwrap();
        store.restore_builtin("buffett", false).unwrap();
        let restored = store.get("buffett").unwrap();
        assert_eq!(restored.title, "巴菲特");
        assert!(restored.provider.is_none() && restored.denied_tools.is_empty());
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "保留");

        store.delete("buffett").unwrap();
        assert!(store.restore_builtin("buffett", false).is_err());
        assert_eq!(store.builtin_templates().unwrap()["buffett"], "巴菲特");
        store.restore_builtin("buffett", true).unwrap();
        assert_eq!(store.get("buffett").unwrap().persona, restored.persona);
        assert!(!note.exists());
        store.delete("buffett").unwrap();
        store.save("buffett", def()).unwrap();
        assert!(store.restore_builtin("buffett", false).is_err());
    }

    #[test]
    fn builtin_markers_heal_for_synced_templates_and_clear_for_custom_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.seed_berkshire_bots().unwrap();
        // 模拟另一台设备同步来内置定义，但本机没有 .builtin（升级/删除重加后）。
        let template_def = store.get("buffett").unwrap();
        std::fs::remove_dir_all(store.bots_dir.join("buffett")).unwrap();
        std::fs::write(
            store.bots_dir.join("buffett.toml"),
            toml::to_string_pretty(&template_def).unwrap(),
        )
        .unwrap();
        assert!(store.builtin_templates().unwrap().contains_key("buffett"));
        store.restore_builtin("buffett", false).unwrap();
        assert!(store.builtin_marker("buffett").is_file());

        // 新建同名自定义 bot（定义文件不存在、仅残留旧 .builtin）清掉旧标记。
        std::fs::remove_file(store.bots_dir.join("buffett.toml")).unwrap();
        store.save("buffett", def()).unwrap();
        assert!(!store.builtin_marker("buffett").is_file());
        assert!(!store.builtin_templates().unwrap().contains_key("buffett"));
        assert!(store.restore_builtin("buffett", false).is_err());

        // 保存与模板一致的定义时补记内置来源（同步落地路径）。
        let template = builtin_template_def("buffett").unwrap();
        store.save("buffett", template).unwrap();
        assert!(store.builtin_marker("buffett").is_file());
        assert!(store.builtin_templates().unwrap().contains_key("buffett"));
    }

    #[test]
    fn restore_builtin_recreate_repairs_corrupt_definition_and_clears_residual_memory() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.seed_berkshire_bots().unwrap();
        // 损坏定义（仍有 .builtin 标记）：列为可恢复；修复保留记忆，不删数据目录。
        let kept_note = store.bots_dir.join("buffett/memory/MEMORY.md");
        std::fs::write(&kept_note, "# Memory\n- 修复时保留\n").unwrap();
        std::fs::write(store.bots_dir.join("buffett.toml"), "not = [toml").unwrap();
        assert!(store.builtin_templates().unwrap().contains_key("buffett"));
        store.restore_builtin("buffett", true).unwrap();
        assert_eq!(store.get("buffett").unwrap().title, "巴菲特");
        assert_eq!(
            std::fs::read_to_string(&kept_note).unwrap(),
            "# Memory\n- 修复时保留\n"
        );

        // 定义缺失（删除后重新添加）时残留数据目录与旧记忆一并清理。
        let old_note = store.bots_dir.join("duan/memory/MEMORY.md");
        std::fs::write(&old_note, "# Memory\n- 旧记忆\n").unwrap();
        std::fs::remove_file(store.bots_dir.join("duan.toml")).unwrap();
        store.restore_builtin("duan", true).unwrap();
        assert!(!old_note.exists());
        assert!(store.bots_dir.join("duan/memory").is_dir());
        assert!(store.builtin_marker("duan").is_file());

        // 残留目录本身是坏布局（memory 成了普通文件）也能被重建清理。
        std::fs::remove_file(store.bots_dir.join("lilu.toml")).unwrap();
        std::fs::remove_dir_all(store.bots_dir.join("lilu/memory")).unwrap();
        std::fs::write(store.bots_dir.join("lilu/memory"), "坏").unwrap();
        store.restore_builtin("lilu", true).unwrap();
        assert!(store.bots_dir.join("lilu/memory").is_dir());
        assert_eq!(store.get("lilu").unwrap().title, "李录");
    }

    #[test]
    fn save_synced_clears_marker_for_custom_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.seed_berkshire_bots().unwrap();
        assert!(store.builtin_marker("buffett").is_file());
        // 远端自定义定义覆盖本机内置角色：清内置来源标记，按自定义处理。
        store.save_synced("buffett", def(), Some(false)).unwrap();
        assert!(!store.builtin_marker("buffett").is_file());
        assert_eq!(store.get("buffett").unwrap().title, "研究员");
        assert!(!store.builtin_templates().unwrap().contains_key("buffett"));
        // 显式自定义后旧端 None 模板同步回来：保留显式自定义来源，不翻成内置。
        let template = builtin_template_def("buffett").unwrap();
        store
            .save_synced("buffett", template.clone(), None)
            .unwrap();
        assert!(!store.builtin_marker("buffett").is_file());
        assert!(store.custom_marker("buffett").is_file());
        assert!(!store.is_builtin_role("buffett"));
        // 用户编辑过的内置定义带显式来源同步回来：即使内容不再等于模板也保留来源标记。
        let mut edited = template;
        edited.title = "巴菲特（改）".into();
        store.save_synced("buffett", edited, Some(true)).unwrap();
        assert!(store.builtin_marker("buffett").is_file());
        assert!(store.is_builtin_role("buffett"));
        assert!(store.builtin_templates().unwrap().contains_key("buffett"));
        assert_eq!(store.get("buffett").unwrap().title, "巴菲特（改）");
        store.restore_builtin("buffett", false).unwrap();
        assert_eq!(store.get("buffett").unwrap().title, "巴菲特");
        // 远端把它当自定义角色同步（Some(false)）：明确清掉来源标记。
        store.save_synced("buffett", def(), Some(false)).unwrap();
        assert!(!store.builtin_marker("buffett").is_file());
        assert!(!store.is_builtin_role("buffett"));
        // 显式自定义定义即使内容恰好等于模板，也按来源优先保持自定义。
        let template = builtin_template_def("buffett").unwrap();
        store.save_synced("buffett", template, Some(false)).unwrap();
        assert!(!store.builtin_marker("buffett").is_file());
        assert!(store.custom_marker("buffett").is_file());
        assert!(!store.is_builtin_role("buffett"));
        assert!(!store.builtin_templates().unwrap().contains_key("buffett"));
        assert!(store.check_restore_builtin("buffett").is_err());
        assert!(store.restore_builtin("buffett", false).is_err());
    }

    #[test]
    fn save_synced_none_keeps_legacy_compatibility() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        // 旧发送方（无来源字段）：自定义定义不补标记。
        store.save_synced("researcher", def(), None).unwrap();
        assert!(!store.builtin_marker("researcher").is_file());
        assert!(!store.is_builtin_role("researcher"));
        // 旧发送方的模板定义：补记来源标记。
        let template = builtin_template_def("buffett").unwrap();
        store
            .save_synced("buffett", template.clone(), None)
            .unwrap();
        assert!(store.builtin_marker("buffett").is_file());
        // 旧发送方的非模板定义不会清掉本机已有来源标记（旧版兼容行为）。
        let mut edited = template;
        edited.persona = "旧端改过的内容".into();
        store.save_synced("buffett", edited, None).unwrap();
        assert!(store.builtin_marker("buffett").is_file());
    }

    #[test]
    fn save_synced_rolls_back_definition_when_marker_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        let marker = store.builtin_marker("researcher");
        // .builtin 路径被目录占住：定义先写成功，随后写 marker 失败并触发回滚。
        std::fs::create_dir_all(&marker).unwrap();
        let mut updated = def();
        updated.persona = "新版本人设".into();
        let result = store.save_synced("researcher", updated, Some(true));
        assert!(result.is_err(), "marker 路径是目录时写 marker 应失败");
        assert_eq!(
            store.get("researcher").unwrap().persona,
            "你是一名严谨的研究员。",
            "失败后定义必须回滚到旧内容"
        );
        std::fs::remove_dir(&marker).unwrap();
    }

    #[test]
    fn save_synced_rolls_back_definition_when_marker_remove_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        // .builtin 路径是目录：Some(false) 的 remove_file 失败（定义已先写入），必须回滚。
        let marker = store.builtin_marker("researcher");
        std::fs::create_dir_all(&marker).unwrap();
        let mut updated = def();
        updated.persona = "新版本人设".into();
        let result = store.save_synced("researcher", updated, Some(false));
        assert!(result.is_err(), "marker 路径是目录时删除 marker 应失败");
        assert_eq!(
            store.get("researcher").unwrap().persona,
            "你是一名严谨的研究员。",
            "失败后定义必须回滚到旧内容"
        );
        std::fs::remove_dir(&marker).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn save_synced_validation_failure_does_not_rewrite_definition() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        let path = store.bots_dir.join("researcher.toml");
        let before = std::fs::metadata(&path).unwrap();
        let mut invalid = def();
        invalid.title = "   ".into();
        let error = store
            .save_synced("researcher", invalid, Some(false))
            .unwrap_err();
        assert_eq!(error.to_string(), "其它: bot 显示名不能为空");
        assert!(matches!(error, StoreError::Definition(_)));
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(before.ino(), after.ino(), "校验失败不得重写定义文件");
        assert_eq!(
            store.get("researcher").unwrap().persona,
            "你是一名严谨的研究员。"
        );
    }

    #[test]
    fn save_synced_none_does_not_flip_explicit_custom_or_restore_over_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        let template = builtin_template_def("buffett").unwrap();
        store
            .save_synced("buffett", template.clone(), Some(false))
            .unwrap();
        assert!(store.custom_marker("buffett").is_file());
        // 假想残留 .builtin：旧端模板定义（None）同步回来时应保留显式自定义并清掉残留标记。
        std::fs::write(store.builtin_marker("buffett"), "").unwrap();
        store
            .save_synced("buffett", template.clone(), None)
            .unwrap();
        assert!(store.custom_marker("buffett").is_file());
        assert!(!store.builtin_marker("buffett").is_file());
        assert!(!store.is_builtin_role("buffett"));
        assert!(!store.builtin_templates().unwrap().contains_key("buffett"));

        // 显式自定义 + 残留 .builtin：restore_builtin(true) 仍拒绝覆盖。
        std::fs::write(store.builtin_marker("buffett"), "").unwrap();
        assert!(store.restore_builtin("buffett", true).is_err());
        assert!(store.custom_marker("buffett").is_file());
        assert_eq!(store.get("buffett").unwrap().title, "巴菲特");

        // 定义缺失但显式自定义数据仍在：重建也必须拒绝（不能清掉自定义残留）。
        std::fs::remove_file(store.bots_dir.join("buffett.toml")).unwrap();
        assert!(store.restore_builtin("buffett", true).is_err());
        assert!(store.custom_marker("buffett").is_file());
        assert!(
            !store.builtin_templates().unwrap().contains_key("buffett"),
            "显式自定义残留不提供恢复入口"
        );
    }

    #[test]
    fn seed_skips_explicit_custom_residual_without_aborting_other_builtins() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(store.bots_dir.join("buffett")).unwrap();
        std::fs::write(store.custom_marker("buffett"), "").unwrap();
        store.seed_berkshire_bots().unwrap();
        assert!(store.get("duan").is_ok());
        assert!(store.get("munger").is_ok());
        assert!(store.get("lilu").is_ok());
        assert!(
            store.get("buffett").is_err(),
            "显式自定义残留不被自动重建覆盖"
        );
        assert!(store.custom_marker("buffett").is_file());
        assert!(!store.builtin_templates().unwrap().contains_key("buffett"));
        assert!(store.bots_dir.join(".ai-berkshire-seeded").exists());
        assert!(store.seed_pending_marker("buffett").exists());
        // 用户删掉 duan 后，存在待重试角色也不得复活已删除的其他内置角色。
        std::fs::remove_file(store.bots_dir.join("duan.toml")).unwrap();
        store.seed_berkshire_bots().unwrap();
        assert!(store.get("duan").is_err(), "不得重建用户删除的其他内置角色");
        assert!(store.seed_pending_marker("buffett").exists());
        // 残留展示为可清理孤儿，清理后下次 seed 补装 buffett。
        assert!(store
            .orphan_custom_builtins()
            .unwrap()
            .contains_key("buffett"));
        assert!(store.cleanup_orphan_custom("buffett").unwrap());
        assert!(!store.custom_marker("buffett").is_file());
        assert!(
            store.seed_pending_marker("buffett").exists(),
            "清理孤儿保留 pending，下次 seed 才补装"
        );
        assert!(store.builtin_templates().unwrap().contains_key("buffett"));
        store.seed_berkshire_bots().unwrap();
        assert!(store.get("buffett").is_ok(), "清理残留后下次 seed 应补装");
        assert!(!store.seed_pending_marker("buffett").exists());
        assert!(store.get("duan").is_err(), "已删除角色仍不被重建");
    }

    #[cfg(unix)]
    #[test]
    fn orphan_cleanup_handles_dangling_definition_symlink() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(store.bots_dir.join("buffett")).unwrap();
        std::fs::write(store.custom_marker("buffett"), "").unwrap();
        symlink(
            dir.path().join("missing.toml"),
            store.bots_dir.join("buffett.toml"),
        )
        .unwrap();
        assert!(store
            .orphan_custom_builtins()
            .unwrap()
            .contains_key("buffett"));
        assert!(store.cleanup_orphan_custom("buffett").unwrap());
        assert!(!store.custom_marker("buffett").is_file());
        assert!(store.builtin_templates().unwrap().contains_key("buffett"));
        store.restore_builtin("buffett", true).unwrap();
        assert_eq!(store.get("buffett").unwrap().title, "巴菲特");
    }

    #[cfg(unix)]
    #[test]
    fn orphan_cleanup_handles_directory_symlink_definition() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(store.bots_dir.join("buffett")).unwrap();
        std::fs::write(store.custom_marker("buffett"), "").unwrap();
        symlink(outside.path(), store.bots_dir.join("buffett.toml")).unwrap();
        assert!(store
            .orphan_custom_builtins()
            .unwrap()
            .contains_key("buffett"));
        assert!(store.cleanup_orphan_custom("buffett").unwrap());
        assert!(!store.custom_marker("buffett").is_file());
        assert!(outside.path().exists(), "不得触碰链接目标目录");
        assert!(
            std::fs::symlink_metadata(store.bots_dir.join("buffett.toml")).is_err(),
            "清理后移除不可用定义链接，恢复入口立即可用"
        );
        assert!(store.builtin_templates().unwrap().contains_key("buffett"));
        store.restore_builtin("buffett", true).unwrap();
        assert_eq!(store.get("buffett").unwrap().title, "巴菲特");
        assert!(outside.path().exists());
    }

    #[test]
    fn restore_recreate_repairs_invalid_field_definition() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(store.bots_dir.join("buffett/memory")).unwrap();
        std::fs::write(store.bots_dir.join("buffett/memory/MEMORY.md"), "keep").unwrap();
        // 可解析但 title/persona 为空的无效定义：视为可修复而非有效自定义。
        std::fs::write(
            store.bots_dir.join("buffett.toml"),
            "title = \"\"
description = \"\"
persona = \"\"
denied_tools = []
",
        )
        .unwrap();
        assert!(store.list().is_empty(), "字段不合规定义不进花名册");
        assert!(store.builtin_templates().unwrap().contains_key("buffett"));
        assert!(store.check_restore_builtin("buffett").is_ok());
        store.restore_builtin("buffett", true).unwrap();
        assert_eq!(store.get("buffett").unwrap().title, "巴菲特");
        assert_eq!(
            std::fs::read_to_string(store.bots_dir.join("buffett/memory/MEMORY.md")).unwrap(),
            "keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn orphan_cleanup_refuses_symlinked_bots_dir() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(outside.path().join("buffett")).unwrap();
        std::fs::write(outside.path().join("buffett/.custom"), "").unwrap();
        std::fs::write(outside.path().join("buffett.toml"), "keep").unwrap();
        symlink(outside.path(), root.path().join("bots")).unwrap();
        let store = BotStore::new(root.path());
        assert!(store.cleanup_orphan_custom("buffett").is_err());
        assert!(outside.path().join("buffett/.custom").is_file());
        assert!(outside.path().join("buffett.toml").is_file());
    }

    #[test]
    fn orphan_cleanup_keeps_corrupt_definition_restorable() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(store.bots_dir.join("buffett")).unwrap();
        std::fs::write(store.custom_marker("buffett"), "").unwrap();
        std::fs::write(store.bots_dir.join("buffett.toml"), "not = [toml").unwrap();
        assert!(store
            .orphan_custom_builtins()
            .unwrap()
            .contains_key("buffett"));
        assert!(store.cleanup_orphan_custom("buffett").unwrap());
        assert!(!store.custom_marker("buffett").is_file());
        assert!(
            store.builtin_templates().unwrap().contains_key("buffett"),
            "损坏定义保留修复入口"
        );
        store.restore_builtin("buffett", false).unwrap();
        assert_eq!(store.get("buffett").unwrap().title, "巴菲特");
    }

    #[test]
    fn seed_cleans_stale_orphan_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(&store.bots_dir).unwrap();
        let stale = store.bots_dir.join(".rclaw-orphan-buffett.1.2.3");
        std::fs::write(&stale, "old").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();
        // 新近的临时路径不得在启动时被清理。
        let fresh = store.bots_dir.join(".rclaw-orphan-munger.1.2.4");
        std::fs::write(&fresh, "new").unwrap();
        std::fs::write(store.bots_dir.join(".ai-berkshire-seeded"), "").unwrap();
        store.seed_berkshire_bots().unwrap();
        assert!(!stale.exists());
        assert!(fresh.exists());
    }

    #[cfg(unix)]
    #[test]
    fn seed_cleans_stale_orphan_temp_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        let orphan = store.bots_dir.join(".rclaw-orphan-buffett.1.2.3");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("file"), "old").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::open(&orphan)
            .unwrap()
            .set_modified(old)
            .unwrap();
        std::fs::write(store.bots_dir.join(".ai-berkshire-seeded"), "").unwrap();
        store.seed_berkshire_bots().unwrap();
        assert!(!orphan.exists());
    }

    #[test]
    fn seed_continues_other_pending_roles_when_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(&store.bots_dir).unwrap();
        std::fs::write(store.bots_dir.join(".ai-berkshire-seeded"), "").unwrap();
        std::fs::write(store.seed_pending_marker("munger"), "").unwrap();
        std::fs::write(store.seed_pending_marker("lilu"), "").unwrap();
        // munger 的 bot 数据路径是普通文件（坏布局）：该角色失败但不得阻断 lilu。
        std::fs::write(store.bots_dir.join("munger"), "bad").unwrap();
        let result = store.seed_berkshire_bots();
        assert!(result.is_err());
        assert!(store.get("lilu").is_ok(), "其他 pending 角色必须继续处理");
        assert!(!store.seed_pending_marker("lilu").exists());
        assert!(store.get("munger").is_err());
        assert!(store.seed_pending_marker("munger").exists());
        assert!(store.get("duan").is_err(), "无 pending 的已删角色不被重建");
    }

    #[cfg(unix)]
    #[test]
    fn save_rolls_back_definition_when_marker_write_fails() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("SKIP save_rolls_back_definition_when_marker_write_fails: root 忽略目录权限");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("buffett", def()).unwrap();
        let template = builtin_template_def("buffett").unwrap();
        let bot_dir = store.bots_dir.join("buffett");
        std::fs::set_permissions(&bot_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = store.save("buffett", template);
        std::fs::set_permissions(&bot_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err(), "目录只读时写 .builtin 应失败");
        assert_eq!(
            store.get("buffett").unwrap().title,
            "研究员",
            "marker 写失败必须回滚定义"
        );
        assert!(!store.builtin_marker("buffett").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn save_rejects_symlinked_builtin_marker() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("marker.txt");
        std::fs::write(&target, "keep").unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(store.bots_dir.join("buffett")).unwrap();
        symlink(&target, store.builtin_marker("buffett")).unwrap();
        let template = builtin_template_def("buffett").unwrap();
        assert!(store.save("buffett", template).is_err());
        assert!(store.get("buffett").is_err(), "失败时不得写入定义");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }

    #[test]
    fn save_new_custom_marker_cleanup_failure_leaves_definition_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        // 新同名自定义：陈旧的 .builtin 路径是目录，清标记失败必须在写定义之前返回错误。
        let marker = store.builtin_marker("researcher");
        std::fs::create_dir_all(&marker).unwrap();
        assert!(store.save("researcher", def()).is_err());
        assert!(store.get("researcher").is_err(), "失败时不得写入定义");
        std::fs::remove_dir(&marker).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_builtin_definition_is_repairable() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.seed_berkshire_bots().unwrap();
        std::fs::remove_file(store.bots_dir.join("buffett.toml")).unwrap();
        symlink(
            dir.path().join("missing-target.toml"),
            store.bots_dir.join("buffett.toml"),
        )
        .unwrap();
        assert!(store.builtin_templates().unwrap().contains_key("buffett"));
        store.restore_builtin("buffett", true).unwrap();
        assert_eq!(store.get("buffett").unwrap().title, "巴菲特");
        assert!(!store.bots_dir.join("buffett.toml").is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn delete_refuses_linked_data_tree_and_keeps_definition() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.txt"), "keep").unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        let data = store.bots_dir.join("researcher");
        symlink(outside.path(), data.join("link")).unwrap();
        assert!(store.delete("researcher").is_err());
        assert!(store.get("researcher").is_ok(), "失败时定义必须保留");
        assert!(
            outside.path().join("keep.txt").exists(),
            "不得越界删除链接目标"
        );
        std::fs::remove_file(data.join("link")).unwrap();
        assert!(store.delete("researcher").unwrap());
        assert!(!data.exists());
    }

    #[cfg(unix)]
    #[test]
    fn delete_cleans_dangling_definition_symlink_and_orphan_data() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        let def_path = store.bots_dir.join("researcher.toml");
        let data = store.bots_dir.join("researcher");
        std::fs::remove_file(&def_path).unwrap();
        symlink(dir.path().join("missing.toml"), &def_path).unwrap();
        assert!(store.delete("researcher").unwrap());
        assert!(std::fs::symlink_metadata(&def_path).is_err());
        assert!(!data.exists());
        // 只剩孤儿数据目录（定义已手工删掉）也能清理。
        store.save("orphanbot", def()).unwrap();
        std::fs::remove_file(store.bots_dir.join("orphanbot.toml")).unwrap();
        assert!(store.delete("orphanbot").unwrap());
        assert!(!store.bots_dir.join("orphanbot").exists());
        assert!(!store.delete("orphanbot").unwrap());
    }

    #[test]
    fn delete_cleanup_respects_name_boundary_and_reports_cleaned() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(&store.bots_dir).unwrap();
        let other = store.bots_dir.join(".rclaw-deleting-a-b.1.2.3");
        let own = store.bots_dir.join(".rclaw-deleting-a.1.2.3");
        std::fs::write(&other, "other-bot-def").unwrap();
        std::fs::write(&own, "own-bot-def").unwrap();
        assert!(store.delete("a").unwrap(), "清理残留 trash 应视为已删除");
        assert!(other.exists(), "不得误删名字更长的 bot 的备份");
        assert!(!own.exists());
        assert!(!store.delete("a").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn delete_cleanup_removes_symlink_trash_without_touching_target() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("definition.toml");
        std::fs::write(&target, "keep").unwrap();
        let store = BotStore::new(dir.path());
        std::fs::create_dir_all(&store.bots_dir).unwrap();
        let stale = store.bots_dir.join(".rclaw-deleting-a.1.2.3");
        symlink(&target, &stale).unwrap();
        assert!(store.delete("a").unwrap());
        assert!(std::fs::symlink_metadata(&stale).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn delete_refuses_symlinked_bots_dir_and_directory_symlink_definition() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::write(target.path().join("researcher.toml"), "x").unwrap();
        std::fs::create_dir_all(target.path().join("researcher/memory")).unwrap();
        symlink(target.path(), root.path().join("bots")).unwrap();
        let store = BotStore::new(root.path());
        assert!(store.delete("researcher").is_err());
        assert!(
            target.path().join("researcher.toml").exists(),
            "bots_dir 是链接时不得触碰目标目录"
        );

        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        let def_path = store.bots_dir.join("researcher.toml");
        let data = store.bots_dir.join("researcher");
        let target_dir = tempfile::tempdir().unwrap();
        std::fs::remove_file(&def_path).unwrap();
        symlink(target_dir.path(), &def_path).unwrap();
        assert!(store.delete("researcher").is_err());
        assert!(data.join("memory").is_dir(), "拒绝删除前不得清掉数据目录");
        assert!(target_dir.path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn delete_removes_definition_symlink_without_touching_target() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("external.toml");
        std::fs::write(&target, "external").unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        let def_path = store.bots_dir.join("researcher.toml");
        std::fs::remove_file(&def_path).unwrap();
        symlink(&target, &def_path).unwrap();
        assert!(store.delete("researcher").unwrap());
        assert!(std::fs::symlink_metadata(&def_path).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "external");
    }

    #[cfg(unix)]
    #[test]
    fn delete_restores_definition_when_data_removal_fails() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("SKIP delete_restores_definition_when_data_removal_fails: root 忽略目录权限");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        let memory = store.bots_dir.join("researcher/memory");
        std::fs::write(memory.join("locked.txt"), "x").unwrap();
        std::fs::set_permissions(&memory, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = store.delete("researcher");
        std::fs::set_permissions(&memory, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err(), "数据目录不可删时应报错");
        assert!(
            store.get("researcher").is_ok(),
            "数据删除失败后定义必须恢复"
        );
        assert!(
            !std::fs::read_dir(&store.bots_dir)
                .unwrap()
                .flatten()
                .any(|e| e
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".rclaw-deleting-")),
            "回滚后不得残留定义临时文件"
        );
        assert!(store.delete("researcher").unwrap());
        assert!(store.get("researcher").is_err());
    }

    #[test]
    fn delete_rejects_directory_definition_and_bad_data_without_partial_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        let def_path = store.bots_dir.join("researcher.toml");
        let data = store.bots_dir.join("researcher");
        std::fs::remove_file(&def_path).unwrap();
        std::fs::create_dir(&def_path).unwrap();
        assert!(store.delete("researcher").is_err());
        assert!(data.join("memory").is_dir(), "拒绝删除前不得清掉数据目录");
        std::fs::remove_dir(&def_path).unwrap();
        assert!(store.delete("researcher").unwrap());

        // 数据路径是普通文件（坏布局）：拒绝并保留定义，修复后可删除。
        store.save("bad", def()).unwrap();
        let bad_data = store.bots_dir.join("bad");
        std::fs::remove_dir_all(&bad_data).unwrap();
        std::fs::write(&bad_data, "x").unwrap();
        assert!(store.delete("bad").is_err());
        assert!(store.get("bad").is_ok());
        std::fs::remove_file(&bad_data).unwrap();
        assert!(store.delete("bad").unwrap());
        assert!(store.get("bad").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn delete_refuses_junction_data_tree_and_keeps_definition() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.txt"), "keep").unwrap();
        let store = BotStore::new(dir.path());
        store.save("researcher", def()).unwrap();
        let data = store.bots_dir.join("researcher");
        let link = data.join("link");
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(outside.path())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!(
                "SKIP delete_refuses_junction_data_tree_and_keeps_definition: 当前环境无法用 mklink /J 创建目录联接"
            );
            return;
        }
        assert!(store.delete("researcher").is_err());
        assert!(store.get("researcher").is_ok(), "失败时定义必须保留");
        assert!(
            outside.path().join("keep.txt").exists(),
            "不得越界删除联接目标"
        );
        let _ = std::fs::remove_dir(&link);
        assert!(store.delete("researcher").unwrap());
        assert!(!data.exists());
    }

    #[test]
    fn check_memory_paths_rejects_bad_memory_layout() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());
        store.seed_berkshire_bots().unwrap();
        let memory_dir = store.bots_dir.join("duan/memory");
        std::fs::remove_dir_all(&memory_dir).unwrap();
        std::fs::write(&memory_dir, "x").unwrap();
        assert!(store.check_memory_paths("duan").is_err());
        std::fs::remove_file(&memory_dir).unwrap();
        std::fs::create_dir_all(&memory_dir).unwrap();
        assert!(store.check_memory_paths("duan").is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = tempfile::tempdir().unwrap();
            symlink(outside.path(), store.bots_dir.join("duan/memory/daily")).unwrap();
            assert!(store.check_memory_paths("duan").is_err());
        }
    }

    #[test]
    fn bot_store_roundtrip_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::new(dir.path());

        store.save("researcher", def()).unwrap();
        assert_eq!(store.get("researcher").unwrap().title, "研究员");
        assert!(dir
            .path()
            .join("bots")
            .join("researcher")
            .join("memory")
            .is_dir());

        // 空标题 / 空 persona 拒绝。
        let mut bad = def();
        bad.title = "  ".into();
        assert!(store.save("x", bad.clone()).is_err());
        let mut bad2 = def();
        bad2.persona = "".into();
        assert!(store.save("x", bad2).is_err());

        // 非法名字直接拒绝，不落盘。
        assert!(store.save("Bad Name", def()).is_err());
        assert!(store.get("Bad Name").is_err());

        // list 按名排序；覆盖保存后读取到新值。
        store.save("alpha", def()).unwrap();
        let names: Vec<String> = store.list().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["alpha".to_string(), "researcher".to_string()]);

        let mut updated = def();
        updated.description = "更新后的职责".into();
        store.save("researcher", updated).unwrap();
        assert_eq!(store.get("researcher").unwrap().description, "更新后的职责");

        // 删除：定义与数据目录一起消失。
        assert!(store.delete("researcher").unwrap());
        assert!(store.get("researcher").is_err());
        assert!(!dir.path().join("bots").join("researcher").exists());
        assert!(!store.delete("researcher").unwrap());
    }

    #[test]
    fn group_room_construction_and_watermarks() {
        // 成员数与重复校验。
        assert!(GroupRoom::new("abcd1234", "投研组", vec!["a".into()], 0).is_err());
        assert!(GroupRoom::new(
            "abcd1234",
            "投研组",
            (0..7).map(|i| format!("b{i}")).collect(),
            0
        )
        .is_err());
        assert!(GroupRoom::new("abcd1234", "投研组", vec!["a".into(), "a".into()], 0).is_err());
        assert!(GroupRoom::new("ZZZZ9999", "x", vec!["a".into(), "b".into()], 0).is_err());

        let mut room = GroupRoom::new(
            "abcd1234",
            " 投研组 ",
            vec!["researcher".into(), "critic".into()],
            42,
        )
        .unwrap();
        assert_eq!(room.name, "投研组");

        // 增量：水位线之后的消息；push 后推进。
        room.push_line("user", "任务", 1);
        room.push_line("bot:researcher", "结论", 2);
        assert_eq!(room.lines_after("researcher").len(), 2);
        room.advance_watermark("researcher");
        room.push_line("bot:critic", "质疑", 3);
        assert_eq!(room.lines_after("researcher").len(), 1);
        assert_eq!(room.lines_after("researcher")[0].who, "bot:critic");
        assert_eq!(room.lines_after("critic").len(), 3);
    }

    #[test]
    fn group_room_bounds_log_and_activity() {
        let mut room = GroupRoom::new("abcd1234", "g", vec!["a".into(), "b".into()], 0).unwrap();
        for i in 0..(GROUP_LOG_MAX_LINES + 50) as u64 {
            room.push_line("user", &format!("m{i}"), i as i64);
        }
        assert_eq!(room.lines.len(), GROUP_LOG_MAX_LINES);
        // seq 单调不减（裁剪只删最旧）。
        assert!(room.lines.windows(2).all(|w| w[0].seq < w[1].seq));

        for i in 0..(GROUP_ACTIVITY_MAX + 10) as i64 {
            room.push_activity("passed", "a", None, i);
        }
        assert_eq!(room.activities.len(), GROUP_ACTIVITY_MAX);
    }

    #[test]
    fn group_store_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = GroupStore::new(dir.path());

        let mut room = GroupRoom::new("abcd1234", "组", vec!["a".into(), "b".into()], 7).unwrap();
        room.push_line("user", "hi", 1);
        room.push_activity("settled", "", None, 2);
        store.create(&mut room).unwrap();

        let loaded = store.get("abcd1234").unwrap();
        assert_eq!(loaded.name, "组");
        assert_eq!(loaded.lines.len(), 1);
        assert_eq!(loaded.activities.len(), 1);

        // list 摘要不带日志全文，但保留成员与 running。
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].members, vec!["a".to_string(), "b".to_string()]);
        assert!(listed[0].lines.is_empty());

        assert!(store.delete("abcd1234").unwrap());
        assert!(!store.delete("abcd1234").unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn group_rename_rejects_late_name_collisions() {
        for is_dir in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let create = |path: &Path| {
                if is_dir {
                    std::fs::create_dir(path).unwrap();
                } else {
                    std::fs::write(path, b"data").unwrap();
                }
                let id = entry_object_identity(path).unwrap().unwrap();
                assert!(!id.is_empty());
                id
            };
            let src = dir.path().join("staged");
            let dst = dir.path().join("public");
            let src_id = create(&src);
            let parent =
                nt::open_dir_for_rename(0, &nt::wide_nt_path(dir.path()).unwrap()).unwrap();
            let source = nt::open_relative_any(
                parent,
                &"staged".encode_utf16().collect::<Vec<_>>(),
                nt::DELETE_ACCESS | nt::FILE_READ_ATTRIBUTES | nt::SYNCHRONIZE,
            )
            .unwrap();

            // 模拟还原前被抢占公共名，直接验证内核操作，不让上层存在性探测代为拦截。
            let dst_id = create(&dst);
            let name: Vec<u16> = "public".encode_utf16().collect();
            let result = nt::rename_noreplace(source, parent, &name);
            unsafe {
                nt::CloseHandle(source);
                nt::CloseHandle(parent);
            }
            assert_eq!(
                result.unwrap_err().kind(),
                std::io::ErrorKind::AlreadyExists
            );
            assert_eq!(entry_object_identity(&src).unwrap(), Some(src_id));
            assert_eq!(entry_object_identity(&dst).unwrap(), Some(dst_id));
        }
    }

    #[cfg(windows)]
    #[test]
    fn group_delete_cleans_archive_legacy_and_room() {
        let dir = tempfile::tempdir().unwrap();
        let store = GroupStore::new(dir.path());
        let id = "abcd1234";
        let mut room = GroupRoom::new(id, "组", vec!["a".into(), "b".into()], 7).unwrap();
        store.create(&mut room).unwrap();
        let archive = store.ensure_archive_dir(id).unwrap();
        std::fs::write(archive.join("seg-1.json"), b"[]").unwrap();
        let legacy = archive.with_extension("json");
        std::fs::write(&legacy, b"[]").unwrap();

        assert!(store.delete(id).unwrap());
        assert!(!store.room_path(id).unwrap().exists());
        assert!(!archive.exists() && !legacy.exists());
        assert!(!store.delete_txn_path(id).exists());
        for parent in [&store.groups_dir, archive.parent().unwrap()] {
            for entry in std::fs::read_dir(parent).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(!name.to_string_lossy().starts_with(".rclaw-deleting-"));
            }
        }
    }
}
