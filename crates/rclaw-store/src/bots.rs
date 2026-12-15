//! Bot Mode 的持久化：bot 定义（`agent/bots/<name>.toml`）与群聊房间
//! （`agent/bots/groups/<id>.json`）。
//!
//! 本模块只负责「数据形状 + 读写」，编排逻辑（交接、轮转）在 runtime / 桌面层。
//! 每 bot 的独立数据目录 `agent/bots/<name>/memory/` 也在创建时一并建立。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fs::{atomic_create_private, atomic_write, ensure_dir};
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
    pub fn seed_berkshire_bots(&self) -> Result<()> {
        let marker = self.bots_dir.join(".ai-berkshire-seeded");
        if marker.try_exists()? {
            return Ok(());
        }
        for (name, _) in BUILTIN_BOTS {
            let path = self.def_path(name)?;
            if path.try_exists()? || path.is_symlink() {
                continue;
            }
            self.restore_builtin(name, true)?;
        }
        // 全部成功后再写标记，中断后下次启动只补尚未创建的定义。
        atomic_write(marker, b"")
    }

    // 来源标记跟随 bot 数据目录一起删除，避免把同名自建 bot 当作内置角色。
    fn builtin_marker(&self, name: &str) -> PathBuf {
        self.bots_dir.join(name).join(".builtin")
    }

    /// 记忆面板不能经链接读写另一位 bot 或主控的数据。允许尚未生成的目录和文件。
    pub fn check_memory_paths(&self, name: &str) -> Result<()> {
        self.def_path(name)?;
        let bot = self.bots_dir.join(name);
        for path in [
            self.bots_dir.clone(),
            bot.clone(),
            bot.join("config"),
            bot.join("config/USER.md"),
            bot.join("memory"),
            bot.join("memory/MEMORY.md"),
            bot.join("memory/daily"),
        ] {
            crate::memory::check_memory_path(&path)?;
        }
        Ok(())
    }

    /// 仅列出可重置的内置角色和可重新添加的空位。
    pub fn builtin_templates(&self) -> Result<BTreeMap<String, String>> {
        let mut templates = BTreeMap::new();
        for (name, source) in BUILTIN_BOTS {
            if self.def_path(name)?.try_exists()? && !self.builtin_marker(name).is_file() {
                continue;
            }
            let def: BotDef =
                toml::from_str(source).map_err(|e| StoreError::Other(e.to_string()))?;
            templates.insert(name.to_string(), def.title);
        }
        Ok(templates)
    }

    /// 重建必须独占创建；重置只替换已安装的内置定义，不碰记忆和会话。
    pub fn restore_builtin(&self, name: &str, recreate: bool) -> Result<()> {
        let (_, source) = BUILTIN_BOTS
            .iter()
            .find(|(id, _)| *id == name)
            .ok_or_else(|| StoreError::Other("没有对应的内置模板".into()))?;
        let path = self.def_path(name)?;
        let marker = self.builtin_marker(name);
        if recreate {
            self.check_memory_paths(name)?;
            ensure_dir(self.bots_dir.join(name).join("memory"))?;
            atomic_create_private(path, source.as_bytes())?;
            atomic_write(marker, b"")
        } else {
            if !marker.is_file() || !path.is_file() {
                return Err(StoreError::Other("只能恢复已安装的内置智能体".into()));
            }
            atomic_write(path, source.as_bytes())
        }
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
                Ok(def) => out.push((stem.to_string(), def)),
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
            return Err(StoreError::Other("bot 显示名不能为空".into()));
        }
        if def.title.chars().count() > 32 {
            return Err(StoreError::Other("bot 显示名超过 32 字符".into()));
        }
        if def.description.chars().count() > 120 {
            return Err(StoreError::Other("bot 职责描述超过 120 字符".into()));
        }
        if def.persona.is_empty() {
            return Err(StoreError::Other("bot persona 不能为空".into()));
        }
        def.denied_tools.sort();
        def.denied_tools.dedup();

        let path = self.def_path(name)?;
        ensure_dir(&self.bots_dir)?;
        ensure_dir(self.bots_dir.join(name).join("memory"))?;
        // 校验 provider 名非空字符串（存在性由装配层对配置校验）。
        if let Some(p) = def.provider.as_deref() {
            if p.trim().is_empty() {
                def.provider = None;
            }
        }
        let body = toml::to_string_pretty(&def)
            .map_err(|e| StoreError::Other(format!("bot 定义序列化失败: {e}")))?;
        atomic_write(&path, body.as_bytes())
    }

    /// 删除 bot 定义与其数据目录。返回是否真的删除了（不存在 = false）。
    pub fn delete(&self, name: &str) -> Result<bool> {
        let path = self.def_path(name)?;
        if !path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(&path).map_err(StoreError::Io)?;
        let data_dir = self.bots_dir.join(name);
        if data_dir.is_dir() {
            if let Err(e) = std::fs::remove_dir_all(&data_dir) {
                tracing::warn!("删除 bot 数据目录失败（定义已删除）: {e}");
            }
        }
        Ok(true)
    }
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

/// 群聊免费网页模型成员（§20.4 / §21.4）。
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
    /// 免费网页模型成员（新字段；不做旧房间升级）。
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
        })
    }

    /// 创建含免费模型成员的房间（bot + web 合计 2..=6；member_id/label 房内唯一）。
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
            self.lines.drain(..drop);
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
    groups_dir: PathBuf,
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

impl GroupStore {
    /// `base` 为 agent 存储根。
    pub fn new(base: impl AsRef<Path>) -> Self {
        GroupStore {
            groups_dir: base.as_ref().join("bots").join("groups"),
        }
    }

    fn room_path(&self, id: &str) -> Result<PathBuf> {
        if !is_valid_group_id(id) {
            return Err(StoreError::InvalidPath(format!("非法群聊 id: {id}")));
        }
        Ok(self.groups_dir.join(format!("{id}.json")))
    }

    /// 列出全部房间（轻量摘要：不含日志与活动流全文）。
    pub fn list(&self) -> Vec<GroupRoom> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.groups_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match std::fs::read(&path)
                .map_err(StoreError::Io)
                .and_then(|b| serde_json::from_slice::<GroupRoom>(&b).map_err(StoreError::Json))
            {
                Ok(mut room) => {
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

    /// 读取完整房间。
    pub fn get(&self, id: &str) -> Result<GroupRoom> {
        let path = self.room_path(id)?;
        let raw = std::fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => StoreError::Other(format!("群聊不存在: {id}")),
            _ => StoreError::Io(e),
        })?;
        serde_json::from_slice(&raw).map_err(StoreError::Json)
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
        let path = self.room_path(&room.id)?;
        ensure_dir(&self.groups_dir)?;
        let current = match std::fs::read(&path) {
            Ok(raw) => Some(serde_json::from_slice::<GroupRoom>(&raw).map_err(StoreError::Json)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(StoreError::Io(error)),
        };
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
        let body = serde_json::to_vec(&stored).map_err(StoreError::Json)?;
        atomic_write(&path, &body)?;
        // 只有磁盘写成功才推进内存版本/实例：写失败时对象仍与磁盘一致，可原样重试。
        room.version = next;
        room.instance_id = stored.instance_id;
        Ok(())
    }

    /// 删除房间（与保存共用临界区；删除后旧快照的保存会因版本不匹配被拒绝）。
    pub fn delete(&self, id: &str) -> Result<bool> {
        let _guard = GROUP_CRITICAL
            .lock()
            .map_err(|_| StoreError::Other("群聊存储锁已毒化".into()))?;
        let path = self.room_path(id)?;
        if !path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(&path).map_err(StoreError::Io)?;
        Ok(true)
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
            denied_tools: vec![],
        }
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
}
