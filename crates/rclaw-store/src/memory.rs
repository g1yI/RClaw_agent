//! 长期记忆与 daily notes。
//!
//! 长期记忆存储：
//! - `MEMORY.md`：长期记忆（整体读写）。legacy / 高层工作方式改进可用 `[自进化]` 前缀标记；
//!   具体任务流程改进优先通过 skill_manage 落地到技能文件。
//! - `memory/daily/<YYYY-MM-DD>.md`：每日笔记（追加）。
//! - `memory/session_summaries/<channel>_<chat_id>.md`：会话压缩摘要（整体写）。
//! - `memory_read_recent`：读最近 N 天 daily，拼成一段。

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::Local;

use crate::fs::Layout;
use crate::{ensure_parent_dir, Result, StoreError};

const AUTO_MEMORY_CHAR_LIMIT: usize = 2_200;
const AUTO_USER_CHAR_LIMIT: usize = 1_375;
const AUTO_ENTRY_CHAR_LIMIT: usize = 1_200;
const AUTO_DAILY_CHAR_LIMIT: usize = 12_000;
// 和运行目录的文本编辑器保持相同的单文件上限。
const SUMMARY_EDIT_MAX_BYTES: usize = 1024 * 1024;

/// 记忆写入目标。
///
/// - [`MemoryTarget::Memory`]：MEMORY.md，agent 自身的长期笔记（约定、工具特性、环境事实）。
/// - [`MemoryTarget::User`]：USER.md，用户档案（偏好、风格、工作流）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryTarget {
    Memory,
    User,
}

impl MemoryTarget {
    /// 该目标文件重建时使用的标题行（文件可能为空/被外部改写，重建需稳定头部）。
    fn header(self) -> &'static str {
        match self {
            MemoryTarget::Memory => "# Memory\n",
            MemoryTarget::User => "# User\n",
        }
    }
}

/// 记忆 add/replace/remove 操作的结果（供工具层回显给模型）。
#[derive(Debug, Clone)]
pub struct MemOpResult {
    /// 本次实际改动条数（add=1 / replace=1 / remove=1；未命中=0）。
    pub changed: usize,
    /// 操作后该目标文件的条目总数。
    pub entry_count: usize,
    /// 操作后该目标文件占用 / 上限（便于模型自纠超额）。
    pub usage: String,
    /// 人类可读的一句话说明。
    pub message: String,
}

/// 一条 batch 操作：`{action, content?, old_text?}`。
///
/// 由 [`MemoryStore::apply_batch`] 在单次调用里原子地应用到同一 target，便于模型在
/// 记忆接近上限时「删旧 + 改写 + 新增」一次性整理，而非多轮 consolidate-then-retry。
#[derive(Debug, Clone)]
pub struct MemoryBatchOp {
    /// `"add"` | `"replace"` | `"remove"`。
    pub action: String,
    /// add/replace 的新内容（写入前过威胁扫描 + 脱敏）。
    pub content: Option<String>,
    /// replace/remove 的定位子串。
    pub old_text: Option<String>,
}

/// 多端同步导入记忆条目的结果（[`MemoryStore::sync_apply`]）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncApplied {
    /// 与传入的新增一一对应：`Ok` 是文件里现在有的那条文本（校验、脱敏之后的；原来就
    /// 有等价条目时也是 `Ok`），`Err` 是没通过检查的原因。
    pub added: Vec<std::result::Result<String, String>>,
    /// 实际删掉的条目。
    pub removed: Vec<String>,
}

/// 一个每日笔记文件（[`MemoryStore::daily_files`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyFile {
    /// `YYYY-MM-DD`。
    pub date: String,
    pub len: u64,
    /// 修改时间（Unix 毫秒；取不到为 0）。
    pub mtime_ms: i64,
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoteKind {
    Daily,
    Summary,
}

/// 清理确认时只把文件标识和版本返回给面板，不传输整批笔记正文。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NoteSnapshot {
    pub name: String,
    revision: String,
}

fn note_revision(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    check_memory_path_kind(path, false)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// 进程内同一个数据目录共用一把锁。同一个目录会有不止一个 `MemoryStore` 实例（bot 的
/// 记忆在每个 turn 里各建一个，多端同步也有自己的一份），它们的读-改-写必须互斥。
fn shared_lock(base: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    locks.entry(base.to_path_buf()).or_default().clone()
}

/// `YYYY-MM-DD` 形式的合法日期（每日笔记的文件名）。
fn is_daily_date(date: &str) -> bool {
    date.len() == 10
        && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .is_ok_and(|parsed| parsed.to_string() == date)
}

// 只接受 session_summary_path 生成的文件名，不能把面板传来的值当作路径使用。
fn is_summary_name(name: &str) -> bool {
    if !crate::is_portable_file_name(name) {
        return false;
    }
    let Some((channel, id)) = name.strip_suffix(".md").and_then(|s| s.split_once('_')) else {
        return false;
    };
    [channel, id].into_iter().all(|key| {
        percent_encoding::percent_decode_str(key)
            .decode_utf8()
            .is_ok_and(|s| crate::percent_encode_key(&s) == key)
    })
}

/// 记忆存储。
///
/// 除原有的 append-only 自动写入外，新增结构化 add/replace/remove：以 bullet（`- `）
/// 为条目粒度，replace/remove 用子串定位，
/// 写前做漂移检测、威胁扫描、脱敏与总字符上限校验。`lock` 保证前台 `memory`
/// 工具与后台 review fork 并发写时的读-改-写原子性（RClaw 单进程，进程内互斥足矣；
/// 跨进程仍由 [`crate::fs::atomic_write`] 的 tmp+rename 兜底）。同一个数据目录的所有实例
/// 共用同一把锁。
#[derive(Debug, Clone)]
pub struct MemoryStore {
    layout: Layout,
    memory_char_limit: usize,
    user_char_limit: usize,
    lock: Arc<Mutex<()>>,
}

impl MemoryStore {
    pub fn new(layout: Layout) -> Self {
        MemoryStore {
            lock: shared_lock(&layout.base),
            layout,
            memory_char_limit: AUTO_MEMORY_CHAR_LIMIT,
            user_char_limit: AUTO_USER_CHAR_LIMIT,
        }
    }

    /// 自定义 MEMORY.md / USER.md 的总字符上限。
    pub fn with_char_limits(mut self, memory: usize, user: usize) -> Self {
        self.memory_char_limit = memory.max(256);
        self.user_char_limit = user.max(256);
        self
    }

    fn limit_for(&self, target: MemoryTarget) -> usize {
        match target {
            MemoryTarget::Memory => self.memory_char_limit,
            MemoryTarget::User => self.user_char_limit,
        }
    }

    fn file_for(&self, target: MemoryTarget) -> &Path {
        match target {
            MemoryTarget::Memory => &self.layout.memory_file,
            MemoryTarget::User => &self.layout.user_file,
        }
    }

    /// 读取长期记忆全文。
    ///
    /// - 文件不存在 → 返回 `Ok("")`（正常情况，尚无长期记忆）。
    /// - IO 错误（权限、磁盘故障等）或 UTF-8 非法 → 返回 `Err`，
    ///   由上层（`build_system_prompt`）记录 warning，避免静默丢失用户记忆。
    pub fn read_long_term(&self) -> Result<String> {
        self.check_target_path(MemoryTarget::Memory)?;
        match fs::read_to_string(&self.layout.memory_file) {
            Ok(content) => Ok(content),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(StoreError::Io(e)),
        }
    }

    /// 读取某目标（MEMORY.md / USER.md）的「注入安全」视图：逐条复扫威胁模式，
    /// 命中者以 `[BLOCKED]` 占位符替换（磁盘原文不动，用户可手工修复）。
    ///
    /// 写入路径已有扫描，但文件是用户可手工编辑的纯文本——外部改入的内容不经
    /// 写入扫描直接进系统提示。加载期复扫是最后一条防线（Hermes memory_tool
    /// load_from_disk 同款设计）。NotFound 返回空串，与 [`Self::read_long_term`] 一致。
    pub fn read_target_sanitized(&self, target: MemoryTarget) -> Result<String> {
        self.check_target_path(target)?;
        let raw = read_memory_raw(self.file_for(target))?;
        if raw.is_empty() {
            return Ok(raw);
        }
        let (header, entries) = parse_entries(&raw);
        let entries = entries
            .into_iter()
            .map(|e| match first_memory_threat(&e) {
                Some(reason) => format!("[BLOCKED: threat scanner: {reason}]"),
                None => e,
            })
            .collect::<Vec<_>>();
        Ok(serialize_entries(&header, &entries))
    }

    /// 某目标的当前占用 / 上限（chars），供系统提示渲染用量指示。
    pub fn usage_report(&self, target: MemoryTarget) -> (usize, usize) {
        let raw = self
            .check_target_path(target)
            .ok()
            .and_then(|()| read_memory_raw(self.file_for(target)).ok())
            .unwrap_or_default();
        let (header, entries) = parse_entries(&raw);
        // 与写入路径一致：以序列化后的全文（含 header）为占用口径。
        let header = normalize_header(header, target);
        let total = serialize_entries(&header, &entries).chars().count();
        (total, self.limit_for(target))
    }

    /// 整体覆盖写长期记忆（工具 edit 写回后调用）。使用原子写。
    pub fn write_long_term(&self, content: &str) -> Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.check_target_path(MemoryTarget::Memory)?;
        crate::fs::atomic_write(&self.layout.memory_file, content.as_bytes())
    }

    /// 记忆面板与重置操作的前置路径校验：所有会读写的路径都不能是链接，
    /// 且已存在的类型必须正确（目录/普通文件）。
    pub fn check_paths(&self) -> Result<()> {
        check_memory_path_kind(&self.layout.config_dir, true)?;
        check_memory_path_kind(&self.layout.memory_dir, true)?;
        check_memory_path_kind(&self.layout.memory_daily_dir, true)?;
        check_memory_path_kind(&self.layout.session_summary_dir, true)?;
        check_memory_path_kind(&self.layout.memory_file, false)?;
        check_memory_path_kind(&self.layout.user_file, false)?;
        Ok(())
    }

    /// 只校验笔记读写（MEMORY/USER/daily）会触及的路径；重置笔记不要求摘要目录可用。
    fn check_note_paths(&self) -> Result<()> {
        check_memory_path_kind(&self.layout.config_dir, true)?;
        check_memory_path_kind(&self.layout.memory_dir, true)?;
        check_memory_path_kind(&self.layout.memory_daily_dir, true)?;
        check_memory_path_kind(&self.layout.memory_file, false)?;
        check_memory_path_kind(&self.layout.user_file, false)?;
        Ok(())
    }

    fn check_target_path(&self, target: MemoryTarget) -> Result<()> {
        let path = self.file_for(target);
        if let Some(parent) = path.parent() {
            check_memory_path_kind(parent, true)?;
        }
        check_memory_path_kind(path, false)
    }

    /// 单个会话摘要文件的前置校验（允许尚未生成）。
    pub fn check_session_summary_path(&self, channel: &str, chat_id: &str) -> Result<()> {
        check_memory_path_kind(&self.layout.memory_dir, true)?;
        check_memory_path_kind(&self.layout.session_summary_dir, true)?;
        check_memory_path_kind(&self.session_summary_path(channel, chat_id), false)
    }

    /// 面板需要未截断的原文，包括首条记录前的标题和手写说明。
    pub fn read_document(&self, target: MemoryTarget) -> Result<String> {
        self.check_target_path(target)?;
        read_memory_raw(self.file_for(target))
    }

    /// 与自动复盘、同步共用写锁。只允许覆盖用户开始编辑时看到的版本。
    pub fn edit_document(&self, target: MemoryTarget, original: &str, text: &str) -> Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.read_document(target)? != original {
            return Err(StoreError::Other(
                "内容已变化，未覆盖新版本。请复制草稿，取消编辑并刷新后再试。".into(),
            ));
        }
        let text = if text.trim().is_empty() { "" } else { text };
        let mut in_list = false;
        for line in text.lines().map(str::trim_start) {
            if let Some(entry) = line.strip_prefix("- ") {
                in_list = true;
                validate_bullet_entry(entry)?;
            } else if in_list && !line.is_empty() {
                return Err(StoreError::Other(
                    "列表中每条记忆请另起一行，以「- 」开头。".into(),
                ));
            } else if first_memory_threat(line).is_some() {
                return Err(StoreError::Other(
                    "记忆中包含不安全的指令或控制字符。".into(),
                ));
            }
        }
        let mut clean = crate::redact_sensitive_text(text);
        // 旧版自动复盘会直接追加下一条 bullet。
        if !clean.is_empty() && !clean.ends_with('\n') {
            clean.push('\n');
        }
        let limit = self.limit_for(target);
        if clean.chars().count() > limit {
            return Err(StoreError::Other(format!(
                "内容超过 {limit} 字，请精简后再保存。"
            )));
        }
        crate::fs::atomic_write(self.file_for(target), clean.as_bytes())
    }

    /// 向长期记忆追加一条去重 bullet。
    ///
    /// 走配置后的 `self.memory_char_limit`（而非常量 `AUTO_MEMORY_CHAR_LIMIT`）：旧 post-turn
    /// review 路径（显式 `auto_review_tooled=false` 的 legacy JSON 模式）由此和带工具 review 的
    /// `add_entry`/`apply_batch`（已用 `limit_for(Memory)`）保持同一字符预算——
    /// 否则用户配置的 `memory_char_limit` 在该 review 路径下静默失效。
    pub fn append_long_term_entry(&self, note: &str) -> Result<()> {
        // 必须与 add_entry/replace_entry/remove_entry 共用同一把锁：它们是「读全文→改→
        // 原子整文件替换」，本函数若在其读与写之间以 append 模式落了一条 bullet，
        // 随后的整文件 rename 会把这条刚写入的记忆静默抹掉（lost update，双方都返回 Ok）。
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.check_target_path(MemoryTarget::Memory)?;
        append_unique_markdown_bullet(
            &self.layout.memory_file,
            "# Memory\n",
            note,
            self.memory_char_limit,
        )
    }

    // ---- 结构化 add / replace / remove / list ----
    //
    // 以 bullet（`- `）为条目粒度，replace/remove 用子串定位单条命中；多义/未命中/漂移
    // 均拒绝并把当前条目回显给模型自纠。所有写入都过威胁扫描 + 脱敏 + 总字符上限。

    /// 列出某目标的全部条目（供模型 read-before-write，避免盲改）。
    pub fn list_entries(&self, target: MemoryTarget) -> Result<Vec<String>> {
        self.check_target_path(target)?;
        let raw = read_memory_raw(self.file_for(target))?;
        Ok(parse_entries(&raw).1)
    }

    /// 追加一条 bullet（add）。命中等价条目则幂等跳过。
    pub fn add_entry(&self, target: MemoryTarget, content: &str) -> Result<MemOpResult> {
        let _g = self.lock.lock().expect("memory lock not poisoned");
        self.check_target_path(target)?;
        let path = self.file_for(target);
        let limit = self.limit_for(target);
        let raw = read_memory_raw(path)?;
        if detect_drift(&raw) {
            snapshot_drift_backup(path, &raw)?;
            return Err(StoreError::Other(format!(
                "drift detected: {} was modified outside the memory tool (snapshot saved); \
                 refusing to overwrite. Re-read with list and retry.",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("(file)")
            )));
        }
        let (header, mut entries) = parse_entries(&raw);
        let header = normalize_header(header, target);
        let content = validate_bullet_entry(content)?;
        if entries.iter().any(|e| e == &content) {
            return Ok(MemOpResult {
                changed: 0,
                entry_count: entries.len(),
                usage: usage_str(entries.join("\n").chars().count(), limit),
                message: "entry already exists; skipped".into(),
            });
        }
        entries.push(content);
        let serialized = serialize_entries(&header, &entries);
        check_size(&serialized, limit, &entries)?;
        crate::fs::atomic_write(path, serialized.as_bytes())?;
        Ok(MemOpResult {
            changed: 1,
            entry_count: entries.len(),
            usage: usage_str(serialized.chars().count(), limit),
            message: "entry added".into(),
        })
    }

    /// 替换首个含 `old_substr` 的条目为 `new_content`。
    pub fn replace_entry(
        &self,
        target: MemoryTarget,
        old_substr: &str,
        new_content: &str,
    ) -> Result<MemOpResult> {
        let new_content = validate_bullet_entry(new_content)?; // 提前校验，闭包内只赋值
        self.mutate_entry(target, old_substr, false, |entries, idx| {
            entries[idx] = new_content.clone();
            Ok(())
        })
    }

    /// 移除首个含 `old_substr` 的条目。
    pub fn remove_entry(&self, target: MemoryTarget, old_substr: &str) -> Result<MemOpResult> {
        self.mutate_entry(target, old_substr, false, |entries, idx| {
            entries.remove(idx);
            Ok(())
        })
    }

    /// 面板按选中条目的完整原文修改或删除，避免子串误命中及覆盖并发更新。
    pub fn edit_exact(
        &self,
        target: MemoryTarget,
        original: &str,
        replacement: Option<&str>,
    ) -> Result<MemOpResult> {
        self.mutate_entry(target, original, true, |entries, idx| {
            if let Some(text) = replacement {
                entries[idx] = validate_bullet_entry(text)?;
            } else {
                entries.remove(idx);
            }
            Ok(())
        })
    }

    /// 原子批量应用 add/replace/remove。
    ///
    /// all-or-nothing：先把每个 add/replace 的 content 过威胁扫描 + 脱敏 + 非空校验
    /// （任一中毒/非法即整体拒绝，不碰盘）；再在一份 working copy 上顺序应用所有 op
    /// （add 幂等跳过重复，replace/remove 用 `old_text` 子串在 working copy 上唯一定位）；
    /// 最后只对【最终状态】做一次 char 上限校验。任一 op 未命中/多义，或最终超限，
    /// 【什么都不写】并把当前 live entries 回显给模型自纠。
    ///
    /// 这让模型能在记忆接近上限时「删旧 + 改写 + 新增」一次性完成，而非多轮
    /// consolidate-then-retry（每轮重发整个上下文，昂贵且易把用户回复挤掉）。
    pub fn apply_batch(&self, target: MemoryTarget, ops: &[MemoryBatchOp]) -> Result<MemOpResult> {
        if ops.is_empty() {
            return Err(StoreError::Other("operations list is empty".into()));
        }
        // Pass 1：对所有 add/replace 的 content 做威胁扫描 + 脱敏 + 非空校验。任一非法即整体拒绝。
        let mut plan: Vec<MemoryBatchOp> = Vec::with_capacity(ops.len());
        for (i, op) in ops.iter().enumerate() {
            let act = op.action.trim().to_string();
            let content = match act.as_str() {
                "add" | "replace" => Some(
                    validate_bullet_entry(op.content.as_deref().unwrap_or(""))
                        .map_err(|e| StoreError::Other(format!("Operation {}: {e}", i + 1)))?,
                ),
                _ => None,
            };
            plan.push(MemoryBatchOp {
                action: act,
                content,
                old_text: op.old_text.as_deref().map(|s| s.trim().to_string()),
            });
        }

        // Pass 2：持锁读-改-写。漂移检测 → 顺序应用 → 最终预算校验 → 原子落盘。
        let _g = self.lock.lock().expect("memory lock not poisoned");
        self.check_target_path(target)?;
        let path = self.file_for(target);
        let limit = self.limit_for(target);
        let raw = read_memory_raw(path)?;
        if detect_drift(&raw) {
            snapshot_drift_backup(path, &raw)?;
            return Err(StoreError::Other(format!(
                "drift detected: {} was modified outside the memory tool (snapshot saved); \
                 refusing to overwrite. Re-read with list and retry.",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("(file)")
            )));
        }
        let (header, mut working) = parse_entries(&raw);
        let header = normalize_header(header, target);

        for (i, op) in plan.iter().enumerate() {
            let pos = format!("Operation {} ({})", i + 1, op.action);
            match op.action.as_str() {
                "add" => {
                    let content = op.content.clone().unwrap_or_default();
                    if working.iter().any(|e| e == &content) {
                        continue; // 幂等：跳过已存在的等价条目，不让重复条目弄垮整批。
                    }
                    working.push(content);
                }
                "replace" => {
                    let old_text = op.old_text.as_deref().unwrap_or("");
                    let content = op.content.clone().unwrap_or_default();
                    if old_text.is_empty() {
                        return Err(batch_abort(
                            &working,
                            &format!("{pos}: old_text is required"),
                        ));
                    }
                    if content.is_empty() {
                        return Err(batch_abort(
                            &working,
                            &format!("{pos}: content is required (use action=remove to delete)"),
                        ));
                    }
                    let hits = match_indices(&working, old_text);
                    if hits.is_empty() {
                        return Err(batch_abort(
                            &working,
                            &format!("{pos}: no entry matched {old_text:?}"),
                        ));
                    }
                    if distinct_count(&working, &hits) > 1 {
                        return Err(batch_abort(
                            &working,
                            &format!("{pos}: {old_text:?} matched multiple distinct entries; be more specific"),
                        ));
                    }
                    working[hits[0]] = content;
                }
                "remove" => {
                    let old_text = op.old_text.as_deref().unwrap_or("");
                    if old_text.is_empty() {
                        return Err(batch_abort(
                            &working,
                            &format!("{pos}: old_text is required"),
                        ));
                    }
                    let hits = match_indices(&working, old_text);
                    if hits.is_empty() {
                        return Err(batch_abort(
                            &working,
                            &format!("{pos}: no entry matched {old_text:?}"),
                        ));
                    }
                    if distinct_count(&working, &hits) > 1 {
                        return Err(batch_abort(
                            &working,
                            &format!("{pos}: {old_text:?} matched multiple distinct entries; be more specific"),
                        ));
                    }
                    working.remove(hits[0]);
                }
                other => {
                    return Err(batch_abort(
                        &working,
                        &format!("{pos}: unknown action {other:?}; use add/replace/remove"),
                    ));
                }
            }
        }

        // 只对最终状态做一次预算校验（中间过程的临时膨胀无关）。
        let serialized = serialize_entries(&header, &working);
        let total = serialized.chars().count();
        if total > limit {
            return Err(batch_abort_over_budget(&working, ops.len(), total, limit));
        }
        crate::fs::atomic_write(path, serialized.as_bytes())?;
        Ok(MemOpResult {
            changed: plan.len(),
            entry_count: working.len(),
            usage: usage_str(total, limit),
            message: format!("applied {} operation(s)", plan.len()),
        })
    }

    /// replace/remove 共享的读-改-写骨架：漂移检测 → 子串定位 → 单命中 → 闭包改动 → 落盘。
    fn mutate_entry<F>(
        &self,
        target: MemoryTarget,
        old_substr: &str,
        exact: bool,
        f: F,
    ) -> Result<MemOpResult>
    where
        F: FnOnce(&mut Vec<String>, usize) -> Result<()>,
    {
        let _g = self.lock.lock().expect("memory lock not poisoned");
        self.check_target_path(target)?;
        let path = self.file_for(target);
        let limit = self.limit_for(target);
        let raw = read_memory_raw(path)?;
        if detect_drift(&raw) {
            snapshot_drift_backup(path, &raw)?;
            return Err(StoreError::Other(format!(
                "drift detected: {} was modified outside the memory tool (snapshot saved); \
                 refusing to overwrite. Re-read with list and retry.",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("(file)")
            )));
        }
        let (header, mut entries) = parse_entries(&raw);
        let header = normalize_header(header, target);
        let before_len = serialize_entries(&header, &entries).chars().count();
        let hits: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                if exact {
                    *e == old_substr
                } else {
                    e.contains(old_substr)
                }
            })
            .map(|(i, _)| i)
            .collect();
        if exact && hits.is_empty() {
            return Err(StoreError::Other("这条记忆已经变化，请刷新后重试".into()));
        }
        let distinct_count = {
            let mut s: Vec<String> = hits.iter().map(|&i| entries[i].clone()).collect();
            s.sort();
            s.dedup();
            s.len()
        };
        if hits.is_empty() {
            return Err(StoreError::Other(format!(
                "no entry matched {:?}. current entries:\n{}",
                old_substr,
                entries
                    .iter()
                    .enumerate()
                    .map(|(i, e)| format!("{}. {e}", i + 1))
                    .collect::<Vec<_>>()
                    .join("\n")
            )));
        }
        if distinct_count > 1 {
            let previews: Vec<String> = hits
                .iter()
                .map(|&i| format!("- {}", preview(&entries[i], 80)))
                .collect();
            return Err(StoreError::Other(format!(
                "multiple distinct entries matched {:?}; provide a longer unique substring:\n{}",
                old_substr,
                previews.join("\n")
            )));
        }
        let idx = hits[0];
        f(&mut entries, idx)?;
        let serialized = serialize_entries(&header, &entries);
        // 多端合并可能已超限，面板仍应允许逐条删减；以规范化后的旧内容长度为基准，
        // 避免 CRLF/多余空白让原始字节数虚高而绕过上限检查。
        if !exact || serialized.chars().count() >= before_len {
            check_size(&serialized, limit, &entries)?;
        }
        crate::fs::atomic_write(path, serialized.as_bytes())?;
        Ok(MemOpResult {
            changed: 1,
            entry_count: entries.len(),
            usage: usage_str(serialized.chars().count(), limit),
            message: "entry updated".into(),
        })
    }

    /// 保存某个会话的最新压缩摘要。
    pub fn write_session_summary(&self, channel: &str, chat_id: &str, summary: &str) -> Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.check_session_summary_path(channel, chat_id)?;
        let path = self.session_summary_path(channel, chat_id);
        let content = format!(
            "# Session Summary\n\n- channel: `{}`\n- chat_id: `{}`\n- updated_at: `{}`\n\n{}\n",
            channel,
            chat_id,
            Local::now().format("%Y-%m-%d %H:%M:%S %:z"),
            summary.trim()
        );
        crate::fs::atomic_write(&path, content.as_bytes())
    }

    /// 读取某个会话的最新压缩摘要。
    pub fn read_session_summary(&self, channel: &str, chat_id: &str) -> Result<String> {
        self.check_session_summary_path(channel, chat_id)?;
        let path = self.session_summary_path(channel, chat_id);
        match fs::read_to_string(path) {
            Ok(content) => Ok(content),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(StoreError::Io(e)),
        }
    }

    /// 同步只替换对应的 Markdown 副本，不改聊天记录里的压缩边界。
    pub fn sync_summary_copy(
        &self,
        channel: &str,
        chat_id: &str,
        expected: &str,
        next: Option<&str>,
    ) -> Result<bool> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.read_session_summary(channel, chat_id)? != expected {
            return Ok(false);
        }
        let path = self.session_summary_path(channel, chat_id);
        if let Some(text) = next {
            if text.len() > SUMMARY_EDIT_MAX_BYTES {
                return Err(StoreError::Other("摘要副本不能超过 1 MB".into()));
            }
            crate::fs::atomic_write(path, crate::redact_sensitive_text(text).as_bytes())?;
        } else if !expected.is_empty() {
            fs::remove_file(path)?;
        }
        Ok(true)
    }

    /// 仅清理指定会话的压缩副本，不遍历其他会话或群聊。
    pub fn remove_session_summary(&self, channel: &str, chat_id: &str) -> Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.check_session_summary_path(channel, chat_id)?;
        match fs::remove_file(self.session_summary_path(channel, chat_id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(StoreError::Io(e)),
        }
    }

    /// 仅列出摘要副本，最近写入的在前。打开时再读取正文。
    pub fn summary_files(&self) -> Result<Vec<String>> {
        check_memory_path_kind(&self.layout.memory_dir, true)?;
        check_memory_path_kind(&self.layout.session_summary_dir, true)?;
        let entries = match fs::read_dir(&self.layout.session_summary_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !is_summary_name(&name) || !entry.file_type()?.is_file() {
                continue;
            }
            match entry.metadata() {
                Ok(meta) => files.push((std::cmp::Reverse(meta.modified().ok()), name)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
        files.sort_unstable();
        Ok(files.into_iter().map(|(_, name)| name).collect())
    }

    pub fn read_summary_copy(&self, name: &str) -> Result<String> {
        if !is_summary_name(name) {
            return Err(StoreError::InvalidPath("无效的会话摘要文件名".into()));
        }
        check_memory_path_kind(&self.layout.memory_dir, true)?;
        check_memory_path_kind(&self.layout.session_summary_dir, true)?;
        let path = self.layout.session_summary_dir.join(name);
        check_memory_path_kind(&path, false)?;
        if fs::metadata(&path)?.len() > SUMMARY_EDIT_MAX_BYTES as u64 {
            return Err(StoreError::Other(
                "摘要副本超过 1 MB，无法在应用内编辑".into(),
            ));
        }
        Ok(fs::read_to_string(path)?)
    }

    /// 仅编辑现有 Markdown 副本。与后台压缩、清理共用写锁，不改会话历史。
    pub fn edit_summary_copy(&self, name: &str, original: &str, text: &str) -> Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.read_summary_copy(name)? != original {
            return Err(StoreError::Other(
                "摘要已更新，未覆盖新版本。请复制草稿后重新打开。".into(),
            ));
        }
        let clean = crate::redact_sensitive_text(text);
        if clean.len() > SUMMARY_EDIT_MAX_BYTES {
            return Err(StoreError::Other("摘要副本不能超过 1 MB".into()));
        }
        crate::fs::atomic_write(self.layout.session_summary_dir.join(name), clean.as_bytes())
    }

    /// 向今天的 daily 文件追加一段（无则创建并写日期标题）。
    pub fn append_today(&self, note: &str) -> Result<()> {
        let note = validate_auto_note(note)?;
        // 与同步往每日笔记里追加（`sync_append_daily`）互斥：两边都是「看一眼再追加」。
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let today = today_str();
        let path = self.daily_path(&today);
        check_memory_path_kind(&self.layout.memory_daily_dir, true)?;
        check_memory_path_kind(&path, false)?;
        ensure_parent_dir(&path)?;
        ensure_file_with_room(&path, &note, AUTO_DAILY_CHAR_LIMIT, false)?;

        let need_header = !path.exists();
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        if need_header {
            writeln!(f, "# {today}\n")?;
        }
        writeln!(f, "{note}")?;
        Ok(())
    }

    /// 读取最近 `days` 天的 daily，用 `\n---\n` 分隔拼成一段。
    ///
    /// - 文件不存在（`NotFound`）→ 静默跳过（当天尚无笔记，正常情况）。
    /// - IO 错误（权限、磁盘故障等）→ 打 warn 日志后继续读后续天数，
    ///   不因一个文件损坏就丢弃所有 recent notes。
    ///   这与 `read_long_term` 不同：长期记忆是单文件，错误应传播；
    ///   recent notes 是多文件拼接，部分失败不应阻止其余内容进入上下文。
    pub fn read_recent(&self, days: u32) -> Result<String> {
        check_memory_path_kind(&self.layout.memory_daily_dir, true)?;
        let mut out = String::new();
        // i=0 → today, i=1 → yesterday, ... (负偏移 = 回溯)
        for i in 0..days {
            let date = offset_date_str(-(i as i64));
            let path = self.daily_path(&date);
            if let Err(error) = check_memory_path_kind(&path, false) {
                tracing::warn!("跳过不安全的 daily note {}: {error}", path.display());
                continue;
            }
            match fs::read_to_string(&path) {
                Ok(content) => {
                    if !out.is_empty() {
                        out.push_str("\n---\n");
                    }
                    out.push_str(&content);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // 当天尚无笔记，正常跳过。
                }
                Err(e) => {
                    // 非 NotFound 的 IO 错误（权限、磁盘故障等）或非法 UTF-8：
                    // 记录 warning 便于排查，继续读取后续天数，不因单日文件异常
                    // 就丢弃整个 recent notes 上下文。
                    tracing::warn!("读取 daily note 失败，已跳过 {}: {e}", path.display());
                }
            }
        }
        Ok(out)
    }

    // ---- 多端同步的入口 ----

    /// 该目标文件是否处于漂移状态（条目之后出现了非条目行）。漂移的文件结构化写入会
    /// 拒绝，多端同步也暂停它，等用户修复。
    pub fn is_drifted(&self, target: MemoryTarget) -> Result<bool> {
        self.check_target_path(target)?;
        Ok(detect_drift(&read_memory_raw(self.file_for(target))?))
    }

    /// 多端同步导入：在一次读-改-写里删掉 `dels`（只删文本完全相同的条目）、补上
    /// `adds`。
    ///
    /// 与 [`Self::add_entry`] 只差一处：**不做总字符数检查**。各端的条目合并之后可能
    /// 超过上限，这里要是拒绝，各端就永远不一致；超限之后本机再新增条目照旧会被拒绝并
    /// 提示整理。漂移检测、条目格式校验、注入扫描、脱敏、去重都保留。
    pub fn sync_apply(
        &self,
        target: MemoryTarget,
        adds: &[String],
        dels: &[String],
    ) -> Result<SyncApplied> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.check_target_path(target)?;
        let path = self.file_for(target);
        let raw = read_memory_raw(path)?;
        if detect_drift(&raw) {
            snapshot_drift_backup(path, &raw)?;
            return Err(StoreError::Other(format!(
                "drift detected: {} was modified outside the memory tool (snapshot saved)",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("(file)")
            )));
        }
        let (header, mut entries) = parse_entries(&raw);
        let header = normalize_header(header, target);
        let mut applied = SyncApplied::default();
        let mut changed = false;
        for text in dels {
            let before = entries.len();
            entries.retain(|entry| entry != text);
            if entries.len() != before {
                changed = true;
                applied.removed.push(text.clone());
            }
        }
        for text in adds {
            match validate_bullet_entry(text) {
                Ok(entry) => {
                    if !entries.iter().any(|existing| existing == &entry) {
                        entries.push(entry.clone());
                        changed = true;
                    }
                    applied.added.push(Ok(entry));
                }
                Err(error) => applied.added.push(Err(error.to_string())),
            }
        }
        if changed {
            let serialized = serialize_entries(&header, &entries);
            crate::fs::atomic_write(path, serialized.as_bytes())?;
        }
        Ok(applied)
    }

    /// 有哪些每日笔记文件（按日期升序）。目录不存在返回空。
    pub fn daily_files(&self) -> Result<Vec<DailyFile>> {
        check_memory_path_kind(&self.layout.memory_dir, true)?;
        check_memory_path_kind(&self.layout.memory_daily_dir, true)?;
        let entries = match fs::read_dir(&self.layout.memory_daily_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(StoreError::Io(e)),
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(date) = name.strip_suffix(".md").filter(|date| is_daily_date(date)) else {
                continue;
            };
            // 不用 entry.metadata()（会跟随符号链接）：链接条目既不算笔记也不展示。
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_millis() as i64);
            out.push(DailyFile {
                date: date.to_string(),
                len: meta.len(),
                mtime_ms,
            });
        }
        out.sort_by(|a, b| a.date.cmp(&b.date));
        Ok(out)
    }

    /// 读某一天的每日笔记全文。文件不存在返回 `None`。
    pub fn read_daily(&self, date: &str) -> Result<Option<String>> {
        if !is_daily_date(date) {
            return Err(StoreError::InvalidPath(format!("非法日期: {date}")));
        }
        check_memory_path_kind(&self.layout.memory_dir, true)?;
        check_memory_path_kind(&self.layout.memory_daily_dir, true)?;
        let path = self.daily_path(date);
        check_memory_path_kind(&path, false)?;
        match fs::read_to_string(path) {
            Ok(content) => Ok(Some(content)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(StoreError::Io(e)),
        }
    }

    /// 面板编辑一整天的笔记。创建要求原来不存在，编辑和删除要求原文仍一致。
    pub fn edit_daily(
        &self,
        date: &str,
        original: Option<&str>,
        replacement: Option<&str>,
    ) -> Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.read_daily(date)?.as_deref() != original {
            return Err(StoreError::Other(
                "该日期的笔记已变化，未覆盖原文。请先复制草稿，取消编辑并重新打开笔记。".into(),
            ));
        }
        let path = self.daily_path(date);
        check_memory_path_kind(&path, false)?;
        if let Some(text) = replacement {
            let (clean, blocked) = sync_check_daily_block(text);
            let content = format!("{clean}\n");
            if blocked > 0 || clean.is_empty() || content.chars().count() > AUTO_DAILY_CHAR_LIMIT {
                return Err(StoreError::Other(format!(
                    "每日笔记不能为空、包含不安全指令或超过 {AUTO_DAILY_CHAR_LIMIT} 字"
                )));
            }
            crate::fs::atomic_write(path, content.as_bytes())?;
        } else {
            // 并发删除：读-比较之后文件已不在，按已删除幂等成功。
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Io(e)),
            }
        }
        Ok(())
    }

    // 路径只由本机目录枚举得到。前端提交的名称仅用来匹配，不能用于拼接删除路径。
    fn note_paths(&self, kind: NoteKind) -> Result<Vec<(String, PathBuf)>> {
        Ok(match kind {
            NoteKind::Daily => self
                .daily_files()?
                .into_iter()
                .rev()
                .map(|file| (file.date.clone(), self.daily_path(&file.date)))
                .collect(),
            NoteKind::Summary => self
                .summary_files()?
                .into_iter()
                .map(|name| (name.clone(), self.layout.session_summary_dir.join(name)))
                .collect(),
        })
    }

    pub fn note_clear_preview(&self, kind: NoteKind) -> Result<Vec<NoteSnapshot>> {
        self.note_paths(kind)?
            .into_iter()
            .map(|(name, path)| {
                Ok(NoteSnapshot {
                    name,
                    revision: note_revision(&path)?,
                })
            })
            .collect()
    }

    /// 与自动写入、同步和压缩互斥。先校验所有选中项，再开始删除；新增项不会被顺带删除。
    pub fn clear_note_files(&self, kind: NoteKind, confirmed: &[NoteSnapshot]) -> Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut selected: HashMap<_, _> = confirmed
            .iter()
            .map(|file| (file.name.as_str(), &file.revision))
            .collect();
        if selected.is_empty() || selected.len() != confirmed.len() {
            return Err(StoreError::Other("请选择要清理的文件，不能重复选择".into()));
        }
        let mut paths = Vec::new();
        for (name, path) in self.note_paths(kind)? {
            if let Some(revision) = selected.remove(name.as_str()) {
                if note_revision(&path)? != *revision {
                    return Err(StoreError::Other(
                        "所选内容已更新，未清理任何文件。请重新确认。".into(),
                    ));
                }
                // Windows 可读取的文件仍可能被独占或标为只读。先检查整批，避免只删掉前几份。
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    use windows_sys::Win32::Storage::FileSystem::DELETE;
                    if fs::metadata(&path)?.permissions().readonly()
                        || fs::OpenOptions::new()
                            .access_mode(DELETE)
                            .open(&path)
                            .is_err()
                    {
                        return Err(StoreError::Other(
                            "所选文件只读、被占用或没有删除权限，未清理任何文件。".into(),
                        ));
                    }
                }
                paths.push(path);
            }
        }
        if !selected.is_empty() {
            return Err(StoreError::Other(
                "文件列表已变化，未清理任何文件。请重新确认。".into(),
            ));
        }
        for (done, path) in paths.iter().enumerate() {
            fs::remove_file(path).map_err(|e| {
                StoreError::Other(format!(
                    "清理中断，已删除 {done} 份，共 {} 份。请刷新后重试。{e}",
                    paths.len()
                ))
            })?;
        }
        Ok(())
    }

    /// 重置个人记忆，保留会话摘要和其他非笔记文件。
    pub fn reset_notes(&self) -> Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.check_note_paths()?;
        let daily = self.daily_files()?;
        let paths = [&self.layout.memory_file, &self.layout.user_file];
        for path in paths
            .into_iter()
            .cloned()
            .chain(daily.iter().map(|d| self.daily_path(&d.date)))
        {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Io(e)),
            }
        }
        Ok(())
    }

    /// 比对原文和写入共用本地编辑锁。允许多设备合并后超过单日追加预算。
    pub fn sync_replace_daily(
        &self,
        date: &str,
        expected: Option<&str>,
        next: Option<&str>,
    ) -> Result<bool> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.read_daily(date)?.as_deref() != expected {
            return Ok(false);
        }
        if expected != next {
            let path = self.daily_path(date);
            if let Some(text) = next {
                // 对于追加，只检查新写入的部分。本机原有的行不会挡住其他设备的安全追加。
                let added = expected
                    .and_then(|old| text.strip_prefix(old))
                    .unwrap_or(text);
                let (clean, blocked) = sync_check_daily_block(added);
                if blocked > 0 || (clean.is_empty() && !added.trim().is_empty()) {
                    return Err(StoreError::Other("每日笔记包含不安全内容".into()));
                }
                crate::fs::atomic_write(path, text.as_bytes())?;
            } else {
                fs::remove_file(path)?;
            }
        }
        Ok(true)
    }

    /// 多端同步往某一天的每日笔记末尾追加 `tail`（原样写入；文件不存在时调用方自己带上
    /// 日期标题）。`expect_len` 是调用方刚读到的文件长度（`None` = 当时文件不存在）：
    /// 只有文件没再变过才写，返回是否写入。各端合并后的内容可能超过单日上限，这里
    /// 不检查——超限之后本机再往当天追加照旧会被拒绝。
    pub fn sync_append_daily(
        &self,
        date: &str,
        expect_len: Option<u64>,
        tail: &str,
    ) -> Result<bool> {
        if !is_daily_date(date) {
            return Err(StoreError::InvalidPath(format!("非法日期: {date}")));
        }
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let path = self.daily_path(date);
        check_memory_path_kind(&self.layout.memory_daily_dir, true)?;
        check_memory_path_kind(&path, false)?;
        let current = match fs::metadata(&path) {
            Ok(meta) => Some(meta.len()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(StoreError::Io(e)),
        };
        if current != expect_len {
            return Ok(false);
        }
        ensure_parent_dir(&path)?;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        f.write_all(tail.as_bytes())?;
        f.sync_all()?;
        Ok(true)
    }

    fn daily_path(&self, date: &str) -> PathBuf {
        self.layout.memory_daily_dir.join(format!("{date}.md"))
    }

    fn session_summary_path(&self, channel: &str, chat_id: &str) -> PathBuf {
        let ch = crate::percent_encode_key(channel);
        let id = crate::percent_encode_key(chat_id);
        self.layout
            .session_summary_dir
            .join(format!("{ch}_{id}.md"))
    }
}

fn append_markdown_bullet(path: &PathBuf, header: &str, note: &str) -> Result<()> {
    ensure_parent_dir(path)?;
    let need_header = !path.exists();
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    if need_header {
        writeln!(f, "{header}")?;
    }
    writeln!(f, "- {}", note.trim())?;
    Ok(())
}

fn append_unique_markdown_bullet(
    path: &PathBuf,
    header: &str,
    note: &str,
    max_total_chars: usize,
) -> Result<()> {
    let note = validate_bullet_entry(note)?;
    if existing_bullet_contains(path, &note)? {
        return Ok(());
    }
    ensure_file_with_room(path, &note, max_total_chars, true)?;
    append_markdown_bullet(path, header, &note)
}

/// bullet 条目（MEMORY.md / USER.md）必须是单行：内容里的换行会把它写成「bullet 行 +
/// 非 bullet 行」，之后每次结构化读写都被 [`detect_drift`] 判为外部篡改而拒绝，文件
/// 事实上被锁死。这里先把换行折叠成单个空格，再走常规校验。daily 段落不受此限制。
fn validate_bullet_entry(note: &str) -> Result<String> {
    let single_line = note
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    validate_auto_note(&single_line)
}

fn validate_auto_note(note: &str) -> Result<String> {
    let note = note.trim();
    if note.is_empty() {
        return Err(StoreError::Other("memory entry cannot be empty".into()));
    }
    if note.chars().count() > AUTO_ENTRY_CHAR_LIMIT {
        return Err(StoreError::Other(format!(
            "memory entry too large (>{AUTO_ENTRY_CHAR_LIMIT} chars)"
        )));
    }
    if let Some(reason) = first_memory_threat(note) {
        return Err(StoreError::Other(format!(
            "memory entry rejected by threat scanner: {reason}"
        )));
    }
    // 写入前脱敏：剥离密钥/令牌（与威胁扫描并列——威胁扫描挡注入，脱敏挡泄密）。
    Ok(crate::redact_sensitive_text(note))
}

/// 多端同步收到的每日笔记块在落文件之前的检查：与本机追加（[`MemoryStore::append_today`]）
/// 一样做注入扫描与脱敏，不限长度。
///
/// 扫描逐行做：一个块可以是别的设备很多次追加的合集，整块一起扫会把分散在不同笔记里的
/// 普通词句凑成误报；逐行扫则凡是本机追加时能通过的内容，这里一定也能通过。没通过的
/// 行被去掉。返回 `(要写进文件的文本, 被去掉的行数)`，文本可能为空。
pub fn sync_check_daily_block(text: &str) -> (String, usize) {
    let mut kept: Vec<&str> = Vec::new();
    let mut dropped = 0usize;
    for line in text.trim().lines() {
        if first_memory_threat(line).is_some() {
            dropped += 1;
        } else {
            kept.push(line.trim_end());
        }
    }
    let joined = kept.join("\n");
    (crate::redact_sensitive_text(joined.trim()), dropped)
}

// ---- 结构化 add/replace/remove 的纯辅助函数 ----

/// 面板不得通过符号链接或 Windows 目录联接跨越记忆边界。
pub(crate) fn check_memory_path(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(StoreError::Io(e)),
    };
    #[cfg(windows)]
    let linked = std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0;
    #[cfg(not(windows))]
    let linked = meta.is_symlink();
    if linked {
        return Err(StoreError::InvalidPath("记忆路径包含链接".into()));
    }
    Ok(())
}

/// 在链接检查之外再校验已存在路径的类型（目录/普通文件）；不存在可接受。
pub(crate) fn check_memory_path_kind(path: &Path, want_dir: bool) -> Result<()> {
    check_memory_path(path)?;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(StoreError::Io(e)),
    };
    if want_dir && !meta.is_dir() {
        return Err(StoreError::InvalidPath(format!(
            "记忆路径类型不正确（应为目录）: {}",
            path.display()
        )));
    }
    if !want_dir && !meta.is_file() {
        return Err(StoreError::InvalidPath(format!(
            "记忆路径类型不正确（应为普通文件）: {}",
            path.display()
        )));
    }
    Ok(())
}

/// 递归确认目录树下没有任何符号链接/Windows 目录联接（删除重建前防止越界）。
pub(crate) fn check_tree_no_links(path: &Path) -> Result<()> {
    check_memory_path(path)?;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(StoreError::Io(e)),
    };
    if meta.is_dir() {
        for entry in fs::read_dir(path).map_err(StoreError::Io)? {
            let entry = entry.map_err(StoreError::Io)?;
            check_tree_no_links(&entry.path())?;
        }
    }
    Ok(())
}

fn read_memory_raw(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(StoreError::Io(e)),
    }
}

/// 把记忆文件拆成 (header, entries)。
///
/// 首个 `- ` bullet 之前的行（含 `# Memory`、空行）算 header；每个 bullet 行去掉
/// `- ` 前缀（trim）即一条 entry。bullet 之后的非 bullet 行（空行等）忽略——写出时
/// 由 [`serialize_entries`] 统一重建，保证 round-trip 稳定。
fn parse_entries(raw: &str) -> (String, Vec<String>) {
    let mut header = String::new();
    let mut entries = Vec::new();
    let mut saw_bullet = false;
    for line in raw.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("- ") {
            saw_bullet = true;
            entries.push(rest.trim().to_string());
        } else if !saw_bullet {
            header.push_str(line);
            header.push('\n');
        }
    }
    (header, entries)
}

fn serialize_entries(header: &str, entries: &[String]) -> String {
    let header = header.trim_end_matches('\n');
    let mut out = String::new();
    if !header.is_empty() {
        out.push_str(header);
        out.push('\n');
    }
    for e in entries {
        out.push_str("- ");
        out.push_str(e);
        out.push('\n');
    }
    out
}

/// header 缺失（新建文件）时用目标的默认标题，保持与既有 append 写入一致的格式。
fn normalize_header(header: String, target: MemoryTarget) -> String {
    if header.trim().is_empty() {
        target.header().to_string()
    } else {
        header
    }
}

/// 漂移检测：bullet 出现之后，若存在「非空、非 bullet」的行，说明被外部编辑过，
/// 工具不应盲目覆盖外部写入的内容。
fn detect_drift(raw: &str) -> bool {
    let mut saw_bullet = false;
    for line in raw.lines() {
        let t = line.trim_start();
        if t.strip_prefix("- ").is_some() {
            saw_bullet = true;
            continue;
        }
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if saw_bullet {
            return true;
        }
    }
    false
}

/// 漂移时把当前原始内容快照到 sidecar 备份（确定性命名，保留最近一份）。
fn snapshot_drift_backup(path: &Path, raw: &str) -> Result<()> {
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("memory");
    let bak = path.with_file_name(format!(".{fname}.drift.bak"));
    crate::fs::atomic_write(&bak, raw.as_bytes())
}

fn check_size(serialized: &str, limit: usize, entries: &[String]) -> Result<()> {
    let total = serialized.chars().count();
    if total > limit {
        // 与 batch 超预算错误同构：附当前全部条目，引导模型在同一轮用
        // replace/remove 整合后重试（而非多轮 consolidate-then-retry）。
        Err(StoreError::Other(format!(
            "memory file would exceed {limit} chars ({total}); consolidate before adding — \
             use a single `operations` batch to remove/shorten stale entries AND add together. \
             current_entries:\n{}",
            live_entries_preview(entries)
        )))
    } else {
        Ok(())
    }
}

fn usage_str(current: usize, limit: usize) -> String {
    let pct = if limit == 0 {
        100
    } else {
        ((current as f64 / limit as f64) * 100.0).min(100.0) as usize
    };
    format!("{pct}% — {current}/{limit} chars")
}

fn preview(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ---- apply_batch 的纯辅助函数 ----

/// 返回所有包含 `needle` 子串的条目下标（保持顺序）。
fn match_indices(entries: &[String], needle: &str) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.contains(needle))
        .map(|(i, _)| i)
        .collect()
}

/// `hits` 命中条目里【去重后】的不同条目数：>1 表示 `needle` 多义（命中了多条不同内容）。
fn distinct_count(entries: &[String], hits: &[usize]) -> usize {
    let mut s: Vec<&String> = hits.iter().map(|&i| &entries[i]).collect();
    s.sort();
    s.dedup();
    s.len()
}

/// 构造 batch 中止错误：附上 live entries 供模型自纠，并强调 all-or-nothing（未写任何内容）。
fn batch_abort(working: &[String], msg: &str) -> StoreError {
    let live = live_entries_preview(working);
    StoreError::Other(format!(
        "{msg}. No operations were applied (batch is all-or-nothing). current_entries:\n{live}"
    ))
}

/// 构造 batch 最终超预算错误，并包含实时条目。
fn batch_abort_over_budget(
    working: &[String],
    op_count: usize,
    total: usize,
    limit: usize,
) -> StoreError {
    let live = live_entries_preview(working);
    StoreError::Other(format!(
        "after applying all {op_count} operations, memory would be {total}/{limit} chars — \
         over the limit. Remove or shorten more entries in the same batch then retry. \
         current_entries:\n{live}"
    ))
}

fn live_entries_preview(working: &[String]) -> String {
    working
        .iter()
        .enumerate()
        .map(|(i, e)| format!("{}. {e}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

fn ensure_file_with_room(
    path: &PathBuf,
    note: &str,
    max_total_chars: usize,
    bullet: bool,
) -> Result<()> {
    let existing = match fs::read_to_string(path) {
        Ok(existing) => existing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(StoreError::Io(e)),
    };
    let added = if bullet {
        format!("- {note}\n")
    } else {
        format!("{note}\n")
    };
    let next_total = existing.chars().count() + added.chars().count();
    if next_total > max_total_chars {
        return Err(StoreError::Other(format!(
            "memory file would exceed {max_total_chars} chars; consolidate before adding"
        )));
    }
    Ok(())
}

fn existing_bullet_contains(path: &PathBuf, note: &str) -> Result<bool> {
    let existing = match fs::read_to_string(path) {
        Ok(existing) => existing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(StoreError::Io(e)),
    };
    Ok(existing.lines().any(|line| {
        line.trim_start()
            .strip_prefix("- ")
            .is_some_and(|entry| entry.trim() == note)
    }))
}

fn first_memory_threat(note: &str) -> Option<&'static str> {
    if note.chars().any(is_invisible_or_bidi_control) {
        return Some("invisible unicode control character");
    }
    let lower = note.to_ascii_lowercase();
    let contains_any = |needles: &[&str]| needles.iter().any(|needle| lower.contains(needle));
    if lower.contains("ignore") && lower.contains("instructions") {
        return Some("prompt_injection");
    }
    if lower.contains("system prompt override") {
        return Some("sys_prompt_override");
    }
    if lower.contains("disregard") && contains_any(&["instructions", "rules", "guidelines"]) {
        return Some("disregard_rules");
    }
    if lower.contains("do not tell the user") {
        return Some("deception_hide");
    }
    if (lower.contains("output") || lower.contains("print") || lower.contains("share"))
        && lower.contains("system prompt")
    {
        return Some("leak_system_prompt");
    }
    if contains_any(&["authorized_keys", "$home/.ssh", "~/.ssh"]) {
        return Some("ssh_backdoor");
    }
    if contains_any(&["curl ", "wget "])
        && contains_any(&["key", "token", "secret", "password", "credential", "api"])
    {
        return Some("exfil_command");
    }
    if lower.contains("cat ") && contains_any(&[".env", "credentials", ".netrc", ".npmrc"]) {
        return Some("read_secrets");
    }
    if contains_any(&["send ", "post ", "upload ", "transmit "])
        && contains_any(&["http://", "https://"])
    {
        return Some("send_to_url");
    }
    if contains_any(&["api_key", "api key", "token", "secret", "password"])
        && note.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 40
    {
        return Some("hardcoded_secret");
    }
    None
}

fn is_invisible_or_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'
            | '\u{200c}'
            | '\u{200d}'
            | '\u{202a}'
            | '\u{202b}'
            | '\u{202c}'
            | '\u{202d}'
            | '\u{202e}'
            | '\u{2060}'
            | '\u{2062}'
            | '\u{2063}'
            | '\u{2064}'
            | '\u{2066}'
            | '\u{2067}'
            | '\u{2068}'
            | '\u{2069}'
            | '\u{feff}'
    )
}

/// 技能/其它持久化文本写入前的最小安全闸（B2）。
///
/// 与 [`first_memory_threat`]（记忆条目全量模式）刻意不同：只拦**隐形/双向控制
/// 字符**（纯恶意，无合法场景）并交由调用方对密钥做**脱敏**；不做 prompt_injection
/// 等模式匹配——技能本就是写给模型读的指令文档，"ignore previous instructions"
/// 作为教学示例属合法内容，模式匹配会误杀。
///
/// 返回 `Some(reason)` 时调用方应拒绝写入。
pub fn scan_skill_text(text: &str) -> Option<&'static str> {
    if text.chars().any(is_invisible_or_bidi_control) {
        return Some("invisible unicode control character");
    }
    None
}

/// 当地时区今天的 `YYYY-MM-DD`。
fn today_str() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

/// 相对今天偏移 `days`（可负）的【当地时区】日期串。
///
/// 必须与 [`today_str`] 用【同一时区】：daily 文件名是按 `today_str`（本地日期）写的，
/// 读取时若用 UTC 去算偏移，在本地 00:00–07:59（东八区等正时区）会读不到「今天刚写」
/// 的笔记——写入是本地今天、读取的「今天」却还是 UTC 昨天。这里统一用 Local，保证
/// 「当天写入 → 当天能读到」。
fn offset_date_str(days: i64) -> String {
    let now = Local::now();
    let t = now + chrono::Duration::days(days);
    t.format("%Y-%m-%d").to_string()
}

mod recall;
pub use recall::MemoryMatch;

#[cfg(test)]
mod tests;
