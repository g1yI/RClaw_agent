//! 文件类内置工具：read / write / edit / list / grep。
//!
//! 安全约束：
//! - Sandboxed 权限下路径默认必须位于 `base`（agent/）内，且不含 `..`（防目录穿越）；
//!   工作区之外的路径只有宿主注册了确认钩子（桌面版弹窗）且用户逐个放行时才可访问
//!   （见 [`crate::access::ensure_path_allowed`]；CLI 等无钩子环境一律拒绝）。Unrestricted
//!   权限可访问任意路径。Sandboxed 的符号链接逃逸由 [`rclaw_store::validate_agent_path`]
//!   的解析层兜底。盘符相对路径（`C:foo`）任何权限下都拒绝；
//! - 任何权限下都不经文件工具读写工作区根下的运行时数据库 `state.sqlite`（及伴生文件），
//!   不删工作区根 / 文件系统根 / 挂载点；
//! - 任何权限下都不碰宿主登记的禁区目录（[`crate::access::protect_dir`]：多端同步的
//!   `<数据根>/sync/`，里面是密钥与存储凭据）——不读写、不列、不搜、不删；
//! - `read` 分页流式读取（offset/limit），不再以 32KB 整篇上限硬拒大文件，改为按
//!   「每次调用」的行数/字节预算保护上下文；
//! - `edit` 需要完整原文才能安全替换，保留 128MB 整篇载入上限；
//! - `grep` 进程内正则搜索（regex + walkdir，不调用外部 rg），目录递归不跟随符号链接。

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, Read as IoRead};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};

use async_trait::async_trait;
use base64::Engine;
use rclaw_core::{ContentBlock, MediaKind};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use rclaw_store::StoreError;

use crate::access::PathOp;
use crate::{Tool, ToolResult};

/// `edit` 整篇载入的最大字节数（edit 需要完整原文才能安全替换）。
///
/// 此值为【峰值内存】界限而非上下文预算：`edit` 会把整个文件 `read_to_end` 进
/// 内存、替换后再整篇写回，故单次编辑的峰值内存约为该值的 1–2 倍（128MB 文件 ≈ 256MB
/// 峰值）。调大可编辑更大的文件，但请在目标设备（如 Termux/手机）的可用内存内取舍。
const MAX_FILE_SIZE: usize = 128 * 1024 * 1024;

/// 完整读取观察者：宿主（rclaw-runtime）注册，用于技能门等「读完整文件才算数」的登记。
/// 只在 `read` 从 0 起、读到末尾、未触扫描上限时调用。
type FullReadObserver = dyn Fn(&Path, &str) + Send + Sync;

static FULL_READ_OBSERVER: OnceLock<StdMutex<Option<Arc<FullReadObserver>>>> = OnceLock::new();

/// 注册完整读取观察者（重复注册以最后一次为准）。
pub fn set_full_read_observer(observer: Arc<FullReadObserver>) {
    let slot = FULL_READ_OBSERVER.get_or_init(|| StdMutex::new(None));
    *slot.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(observer);
}

fn notify_full_read(path: &Path, content: &str) {
    let Some(slot) = FULL_READ_OBSERVER.get() else {
        return;
    };
    let observer = slot
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    if let Some(observer) = observer {
        observer(path, content);
    }
}

/// `list` 递归深度上限：防御 symlink 环 / 异常深的目录结构导致栈溢出或超长耗时。
const MAX_WALK_DEPTH: usize = 32;
/// `list` 输出条目上限：避免把海量小文件的清单灌进上下文。
const MAX_WALK_ENTRIES: usize = 4096;

/// `read` 默认每次返回的行数。
const READ_DEFAULT_LIMIT: usize = 2000;
/// `read` 单次输出的最大字节数（流式读取，仅此缓冲进内存；与上下文预算解耦）。
const READ_MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// `read` 单次扫描（含跳过的 offset 行）的最大字节数——纯时间阀，兜底「亿万空行」等病态文件。
const READ_MAX_SCAN_BYTES: usize = 64 * 1024 * 1024;
/// 单次附加到多模态请求的本地媒体最大字节数。
const MAX_MEDIA_FILE_SIZE: u64 = 20 * 1024 * 1024;

/// `grep` 默认最多返回的匹配数。
const MAX_GREP_RESULTS: usize = 1000;
/// `grep` 单次输出的最大字节数。
const MAX_GREP_OUTPUT_BYTES: usize = 256 * 1024;
/// `grep` 目录递归的最大深度（与 `list` 的 [`MAX_WALK_DEPTH`] 同源）。
const MAX_GREP_DEPTH: usize = 32;
/// `grep` 单文件扫描的最大字节数——纯时间阀，大文件只搜前缀。
const MAX_GREP_FILE_SCAN: usize = 64 * 1024 * 1024;
/// `grep` 单行输出的最大字节数，超出截断。
const MAX_GREP_LINE_BYTES: usize = 2048;

pub(crate) mod helpers;
use helpers::*;
pub use helpers::{is_dos_device_name, open_regular_file};

/// 按「规范路径」取工作区文件变更锁（与 write/edit 工具同一把锁）。
///
/// 内置文档阅读器保存（rclaw-desktop 的 media_doc_write / Android 任务窗 JNI 保存）
/// 用它把「重读→哈希校验→原子替换」整个临界区与 agent 的写工具串行化：两边共享
/// 同一把 per-path 锁后，相同旧哈希的并发写至多一个成功，不会互相静默覆盖
/// （codex 方案评审 P0-2）。
pub fn workspace_file_mutation_lock(path: &str) -> Arc<tokio::sync::Mutex<()>> {
    file_mutation_lock(path)
}

mod pdf;
pub mod trusted_dir;
// ===========================================================================
// read
// ===========================================================================

// 当前 turn 的会话作用域（task-local，由 runtime 的 turn 外壳注入）。
// 附件读取授权以持久记录为准（R19-01）：副本只有在发送被接受并落库后，才属于
// 该会话的「已确认发送」。没有会话作用域的读取一律拒绝（fail-closed）。
tokio::task_local! {
    static ATTACHMENT_SCOPE: AttachmentScope
}

/// 附件读取作用域：会话键 + 可撤销令牌（子代理 detach 时由父轮置位）。
#[derive(Clone)]
pub struct AttachmentScope {
    pub channel: String,
    pub chat_id: String,
    /// 撤销后本作用域不再提供读取（detach/任务结束）。
    pub revoked: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl AttachmentScope {
    pub fn revoked(&self) -> bool {
        self.revoked
            .as_ref()
            .map(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or(false)
    }
}

/// 在给定会话作用域内执行 future（turn 外壳注入；子代理前台内联自然继承）。
pub fn scope_attachment_chat<F>(
    channel: String,
    chat_id: String,
    fut: F,
) -> impl std::future::Future<Output = F::Output>
where
    F: std::future::Future,
{
    ATTACHMENT_SCOPE.scope(
        AttachmentScope {
            channel,
            chat_id,
            revoked: None,
        },
        fut,
    )
}

/// 在给定作用域（含撤销令牌）内执行 future（子代理继承用）。
pub fn scope_attachment_shared<F>(
    scope: AttachmentScope,
    fut: F,
) -> impl std::future::Future<Output = F::Output>
where
    F: std::future::Future,
{
    ATTACHMENT_SCOPE.scope(scope, fut)
}

/// 当前 task 的附件作用域（无作用域返回 None）。
pub fn current_attachment_scope() -> Option<AttachmentScope> {
    ATTACHMENT_SCOPE.try_with(|scope| scope.clone()).ok()
}

/// 持久记录中的附件副本身份（回查结果）。
#[derive(Clone, Debug)]
pub struct PersistedAttachment {
    pub file_name: String,
    pub sha256: String,
    pub size: u64,
}

/// 持久附件查找钩子：`(channel, chat_id, send_id, index) -> 副本身份`。
///
/// 由宿主（rclaw-runtime）注册，实现必须只在该会话自己的已落库行里查找——
/// 这样发送被拒/取消不留许可，重启与淘汰后历史仍可读，删除会话即撤销。
pub type AttachmentLookupHook =
    dyn Fn(&str, &str, &str, usize) -> Option<PersistedAttachment> + Send + Sync;

static ATTACHMENT_LOOKUP_HOOK: OnceLock<StdMutex<Option<Arc<AttachmentLookupHook>>>> =
    OnceLock::new();

/// 注册持久附件查找钩子（重复注册以最后一次为准）。
pub fn set_attachment_lookup_hook(hook: Arc<AttachmentLookupHook>) {
    let slot = ATTACHMENT_LOOKUP_HOOK.get_or_init(|| StdMutex::new(None));
    *slot.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(hook);
}

fn lookup_persisted_attachment(
    channel: &str,
    chat_id: &str,
    send_id: &str,
    index: usize,
) -> Option<PersistedAttachment> {
    let slot = ATTACHMENT_LOOKUP_HOOK.get()?;
    let hook = slot
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()?;
    hook(channel, chat_id, send_id, index)
}

/// `read` 的受信附件分支：按登记条目经受信目录链打开**同一副本**，读全部字节后
/// 核对 sha256/size，再按媒体/文本返回（媒体走 data URI，与路径读取同一编码）。
fn read_verified_attachment(base: &Path, input: &Value) -> ToolResult {
    let Some(send_id) = input.get("send_id").and_then(|v| v.as_str()) else {
        return ToolResult::err("attachment.send_id 缺失");
    };
    let Some(index) = input.get("index").and_then(|v| v.as_u64()) else {
        return ToolResult::err("attachment.index 缺失");
    };
    // 授权以持久记录为准（R19-01）：读取必须发生在发送它的会话轮次内，
    // 且该发送已被接受落库（未确认/被拒/已删除的发送查不到）。
    let Some(scope) = ATTACHMENT_SCOPE.try_with(|scope| scope.clone()).ok() else {
        return ToolResult::err("附件读取缺少会话上下文（仅发送该附件后的对话轮内可读）");
    };
    if scope.revoked() {
        return ToolResult::err("附件读取上下文已失效（子任务已转后台或结束），请让用户重新发送");
    }
    let Some(entry) =
        lookup_persisted_attachment(&scope.channel, &scope.chat_id, send_id, index as usize)
    else {
        return ToolResult::err("该附件不属于当前会话的已确认发送（或已被清理），请让用户重新发送");
    };
    let chain = crate::files::trusted_dir::DirChain::open(
        base,
        Path::new(".attachments")
            .join(format!("{}/{}", send_id, index))
            .as_path(),
    );
    let Ok(chain) = chain else {
        return ToolResult::err("附件副本目录不可用");
    };
    let Ok(file) = chain.open_read(&entry.file_name) else {
        return ToolResult::err("附件副本不可读");
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_MEDIA_FILE_SIZE + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return ToolResult::err("附件副本读取失败");
    }
    if bytes.len() as u64 != entry.size {
        return ToolResult::err("附件副本与发送时不一致（大小），请让用户重新发送");
    }
    let digest = Sha256::digest(&bytes);
    let sha256: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    if sha256 != entry.sha256 {
        return ToolResult::err("附件副本与发送时不一致（摘要），请让用户重新发送");
    }
    match media_type_from_name(&entry.file_name) {
        Some((kind, mime)) => media_data_uri_from_bytes(bytes, &entry.file_name, kind, mime),
        None => {
            // 文本副本：按字节预算截断输出（副本通常 ≤ 数 MB；预算法与 read 相同）。
            let mut text = String::from_utf8_lossy(&bytes).into_owned();
            let truncated = text.len() > READ_MAX_OUTPUT_BYTES;
            if truncated {
                let mut cut = READ_MAX_OUTPUT_BYTES;
                while !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                text.truncate(cut);
                text.push_str(
                    "
…（已截断，完整内容请让用户重新发送后分段读取）",
                );
            }
            ToolResult::ok(format!(
                "[read-metadata: sha256={sha256} bytes={}]
{}",
                entry.size, text
            ))
        }
    }
}

pub struct Read {
    base: PathBuf,
}

impl Read {
    pub fn new(base: PathBuf) -> Self {
        Read { base }
    }
}

#[async_trait]
impl Tool for Read {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> &str {
        "Read text files or attach image/video/file media. Paths outside agent storage require unrestricted access. Remote media may use url=http(s)://... For PDFs, local detection routes text-based PDFs to extracted text (paginated) and scanned/mixed ones to native media attachment."
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type":"object",
            "properties":{
                "path":{"type":"string","description":format!("Absolute local path, or path relative to {}/ (outside it requires unrestricted access)", base_str(&self.base))},
                "attachment":{"type":"object","description":"受信附件引用（发送副本）：{\"send_id\":string,\"index\":number}。优先于 path。"},
                "url":{"type":"string","description":"Optional http(s) media URL to attach directly"},
                "offset":{"type":"integer","minimum":0,"description":"起始行号（0 基，默认 0），用于大文件分页读取"},
                "limit":{"type":"integer","minimum":1,"description":format!("最多返回的行数（默认 {READ_DEFAULT_LIMIT}）")},
                "include_metadata":{"type":"boolean","description":"为文本读取附加 sha256/bytes 版本元数据，供后续 write/edit 的 expected_sha256 使用"}
            }
        })
    }
    async fn execute(&self, input: Value) -> ToolResult {
        if let Some(url) = get_str(&input, "url") {
            return attach_remote_media(url);
        }
        // 受信附件引用（A03/C3）：send_id + index 经登记副本读取，不走路径。
        if let Some(att) = input.get("attachment") {
            return read_verified_attachment(&self.base, att);
        }
        let path = match get_str(&input, "path") {
            Some(p) => p,
            None => return ToolResult::err("缺少 'path' 或 'url' 字段"),
        };
        let path = match resolve_path(&self.base, path, PathOp::Read).await {
            Ok(path) => path,
            Err(error) => return error,
        };
        // §17.4/§18.4：`.attachments/` 是发送时冻结的不可变副本，只能经受信附件通道
        // 读取。普通 read 工具再按路径重读会把「已偏离确认摘要」的内容送进上下文，
        // 因此这里一律拒绝（A03）。
        if path.starts_with(self.base.join(".attachments")) {
            return ToolResult::err(
                "附件副本不能直接读取：请通过附件通道发送，或先把文件复制到工作区其他位置",
            );
        }
        let path = path.to_string_lossy().into_owned();
        // offset/limit 解析前移到媒体分支之前：PDF 文本路径需要它们做行分页。
        // 副作用（既定设计决策，ADR-0003）：无效 offset/limit 在媒体路径上现在会先报
        // 参数错误（此前被媒体分支忽略）。
        let offset = match parse_nonnegative_usize(&input, "offset") {
            Ok(Some(n)) => n,
            Ok(None) => 0,
            Err(e) => return e,
        };
        let limit = match parse_positive_usize(&input, "limit") {
            Ok(Some(n)) => n,
            Ok(None) => READ_DEFAULT_LIMIT,
            Err(e) => return e,
        };
        if let Some((kind, mime)) = media_type_from_name(&path) {
            // PDF 按扩展名透明路由（ADR-0003）：文本型 → 本地提取文本（行分页），
            // 扫描/图像/混合/损坏 → 既有附件路径（降级）。其余媒体维持原样。
            if Path::new(&path)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
            {
                return pdf::read_pdf(&path, kind, mime, offset, limit);
            }
            return read_media_as_data_uri(&path, kind, mime);
        }
        let include_metadata = match parse_optional_bool(&input, "include_metadata") {
            Ok(value) => value,
            Err(error) => return error,
        };
        let path_lock = include_metadata.then(|| file_mutation_lock(&path));
        let _guard = match path_lock.as_ref() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let metadata = if include_metadata {
            match file_sha256(&path) {
                Ok((sha256, bytes)) => {
                    Some(format!("[read-metadata: sha256={sha256} bytes={bytes}]"))
                }
                Err(error) => return error,
            }
        } else {
            None
        };
        let win = match read_lines_window(&path, offset, limit) {
            Ok(w) => w,
            Err(e) => return e,
        };
        // 整文件（从 0 起、读到末尾、未触扫描上限）→ 原样返回，与旧行为一致。
        if offset == 0 && win.reached_end && !win.scan_truncated {
            notify_full_read(Path::new(&path), &win.content);
            return ToolResult::ok(match metadata {
                Some(metadata) => format!("{metadata}\n{}", win.content),
                None => win.content,
            });
        }
        // 否则附翻页提示，便于 agent 决定下一步 offset。先借 win 算提示，再 move 内容。
        let note = read_window_note(&win);
        let mut content = win.content;
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(&note);
        if let Some(metadata) = metadata {
            content = format!("{metadata}\n{content}");
        }
        ToolResult::ok(content)
    }
}

// ===========================================================================
// write
// ===========================================================================

/// 当前工作区根下的相对路径（正斜杠）：Project 态相对项目目录、Storage 态相对存储根；
/// 不在根内或工作区不可用时返回 None（codex R8 #27）。效果元数据同时携带解析后的
/// 绝对 `path` 与这个 `workspace_path`，让运行时把目标文本里的相对 token
/// （`output/note`）与工具捕获的绝对路径归一成同一比较身份。
fn workspace_relative_path(base: &Path, path: &Path) -> Option<String> {
    let root = match crate::access::current_turn_workspace() {
        crate::access::TurnWorkspace::Project(cwd) => cwd,
        crate::access::TurnWorkspace::Storage => base.to_path_buf(),
        crate::access::TurnWorkspace::Unavailable(_) => return None,
    };
    let rel = path.strip_prefix(&root).ok()?;
    let text = rel.to_string_lossy().replace('\\', "/");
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

fn file_write_effect_metadata(
    base: &Path,
    path: &str,
    version: &str,
    before_identity: &str,
    identity: &str,
) -> Option<Value> {
    let full = Path::new(path);
    let meta = fs::metadata(full).ok()?;
    if identity.is_empty() || rclaw_store::document::file_object_identity(full) != identity {
        return None;
    }
    let modified_at = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let mut metadata = serde_json::json!({
        "path": path,
        "version": version,
        "size": meta.len(),
        "modified_at": modified_at,
        "identity": identity,
        "before_identity": before_identity,
    });
    if let Some(rel) = workspace_relative_path(base, full) {
        metadata["workspace_path"] = Value::String(rel);
    }
    Some(metadata)
}

pub struct WriteFile {
    base: PathBuf,
}

impl WriteFile {
    pub fn new(base: PathBuf) -> Self {
        WriteFile { base }
    }
}

#[async_trait]
impl Tool for WriteFile {
    fn name(&self) -> &str {
        "write"
    }
    fn description(&self) -> &str {
        "Write or overwrite a file. Pass expected_sha256 from read metadata to reject stale concurrent writes; use \"missing\" for create-only. Paths outside agent storage require unrestricted access."
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type":"object",
            "properties":{
                "path":{"type":"string","description":format!("Absolute path, or path relative to {}/ (outside it requires unrestricted access)", base_str(&self.base))},
                "content":{"type":"string","description":"File content to write"},
                "expected_sha256":{"type":"string","description":"Optional optimistic-concurrency version: 64-hex SHA-256 of current file, or \"missing\" to require nonexistence"}
            },
            "required":["path","content"]
        })
    }
    async fn execute(&self, input: Value) -> ToolResult {
        let path = match get_str(&input, "path") {
            Some(p) => p,
            None => return ToolResult::err("缺少 'path' 字段"),
        };
        let content = match get_str(&input, "content") {
            Some(c) => c,
            None => return ToolResult::err("缺少 'content' 字段"),
        };
        // 与 edit 的整篇载入上限同源：超限内容直接拒绝，避免把异常巨大的
        // 单次输出整篇写盘（读侧校验与哈希同样要全量过一遍）。
        if content.len() > MAX_FILE_SIZE {
            return ToolResult::err(format!(
                "content 超过单次写入上限（{} MB）",
                MAX_FILE_SIZE / 1024 / 1024
            ));
        }
        let path = match resolve_path(&self.base, path, PathOp::Write).await {
            Ok(path) => path,
            Err(error) => return error,
        };
        // §17.4：附件副本是不可变身份，任何写工具都不得改写/重建它。
        if path.starts_with(self.base.join(".attachments")) {
            return ToolResult::err("附件副本不可修改：请先复制到工作区其他位置");
        }
        // 工作区根自己的条目（`agent` / `./agent` / 其绝对路径）不能当文件写：根是真实目录时
        // atomic_write 会拒绝目录，但根是符号链接（`agent -> /data/real`）时 rename 会把这个
        // 入口换成一个普通文件，工作区就此失联。
        if is_workspace_root_entry(&self.base, &path) {
            return ToolResult::err(format!(
                "不能把工作区根目录 {} 当文件写入",
                base_str(&self.base)
            ));
        }
        let path = path.to_string_lossy().into_owned();
        let expected_sha256 = get_str(&input, "expected_sha256");
        if input.get("expected_sha256").is_some() && expected_sha256.is_none() {
            return ToolResult::err("expected_sha256 必须是字符串");
        }
        let path_lock = file_mutation_lock(&path);
        let _guard = path_lock.lock().await;
        if let Err(error) = verify_expected_sha256(&path, expected_sha256) {
            return error;
        }
        // 确保父目录存在，然后原子写。
        if let Err(e) = rclaw_store::ensure_parent_dir(&path) {
            return ToolResult::err(format!("无法创建父目录: {e}"));
        }
        let before_identity = rclaw_store::document::file_object_identity(Path::new(&path));
        match rclaw_store::fs::atomic_write_with_identity(&path, content.as_bytes()) {
            Ok(identity) => {
                crate::skill_entrypoint::notify_skill_script_changed(Path::new(&path));
                let version = sha256_bytes(content.as_bytes());
                let mut result = ToolResult::ok(format!(
                    "OK: 已写入 {} 字节到 {path}; sha256={version}",
                    content.len(),
                ));
                result.metadata = file_write_effect_metadata(
                    &self.base,
                    &path,
                    &version,
                    &before_identity,
                    &identity,
                );
                result
            }
            Err(StoreError::Io(e)) => ToolResult::err(format!("写入失败: {e}")),
            Err(e) => ToolResult::err(format!("写入失败: {e}")),
        }
    }
}

// ===========================================================================
// delete
// ===========================================================================

pub struct DeleteFile {
    base: PathBuf,
}

impl DeleteFile {
    pub fn new(base: PathBuf) -> Self {
        DeleteFile { base }
    }
}

#[async_trait]
impl Tool for DeleteFile {
    fn name(&self) -> &str {
        "delete"
    }
    fn description(&self) -> &str {
        "Delete a file or directory (directories removed recursively). Paths outside agent storage require unrestricted access."
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type":"object",
            "properties":{
                "path":{"type":"string","description":format!("Absolute path, or path relative to {}/ (outside it requires unrestricted access)", base_str(&self.base))}
            },
            "required":["path"]
        })
    }
    async fn execute(&self, input: Value) -> ToolResult {
        let path = match get_str(&input, "path") {
            Some(p) => p,
            None => return ToolResult::err("缺少 'path' 字段"),
        };
        // 根下叫保留名的【真实目录】允许删（它不可能是库文件，却会让 SQLite 开不了库；
        // 没有这个口子它就永远删不掉）；库文件本身与指向它的链接仍拒绝。
        let path = match resolve_path_with(
            &self.base,
            path,
            PathOp::Delete,
            ReservedDirPolicy::AllowRealDirectory,
        )
        .await
        {
            Ok(p) => p,
            Err(error) => return error,
        };
        // 工作区根（`.` / `agent` / 其绝对路径）及其祖先不能删：目录会连同打开着的
        // state.sqlite 一起被 remove_dir_all，等于绕过数据库守卫删库——与桌面端
        // 「不能删除工作区根目录」同口径。
        if contains_workspace_root(&self.base, &path) {
            return ToolResult::err(format!(
                "不能删除工作区根目录 {}（或其上级目录）：运行时数据库 state.sqlite 在其中；\
                 请逐个删除其下的文件 / 子目录",
                base_str(&self.base)
            ));
        }
        // 项目工作目录根（Project 态，codex r1 P0-04）：`delete(".")` 等根/祖先删除会
        // 把整个项目目录连同其下未入库内容一并 remove_dir_all——与存储根同口径拒绝
        // （根本身及其祖先都不放行；普通子目录不受影响）。
        if let Some(cwd) = crate::access::current_turn_cwd() {
            if contains_workspace_root(&cwd, &path) {
                return ToolResult::err(format!(
                    "不能删除项目工作目录根 {}（或其上级目录）：它是本轮全部文件操作的根；\
                     请逐个删除其下的文件 / 子目录",
                    base_str(&cwd)
                ));
            }
        }
        // 文件系统根 / 盘符根 / 挂载点与工作区是什么关系都不能删（Unrestricted 下别的盘的
        // 根不是工作区祖先，上一道拦不住）。
        if is_filesystem_root(&path) {
            return ToolResult::err(format!(
                "不能删除文件系统根 / 盘符根 / 挂载点 {}",
                path.display()
            ));
        }
        // 不排队接管另一写操作刚发布的替换件。
        let path_lock = file_mutation_lock(&path.to_string_lossy());
        let Ok(_guard) = path_lock.try_lock() else {
            return ToolResult::err("文件正在操作中，请重新核对后再删除");
        };
        // 用 symlink_metadata 判类型（不跟随符号链接）：把符号链接本身当作条目删除，
        // 而非顺着链接删除其目标内容。
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return ToolResult::err(format!("文件不存在：{}", path.display()));
            }
            Err(e) => return ToolResult::err(format!("读取元数据失败：{e}")),
        };
        // 解析时按「真实目录」放行的保留名，到这里若已不是目录（两次 stat 之间被换成了
        // 文件），按库文件口径重新拒绝：remove_file 删掉的会是一个叫保留名的文件。
        if !meta.is_dir() && is_state_db_file(&self.base, &path) {
            return ToolResult::err(format!(
                "拒绝删除运行时数据库文件 {}（state.sqlite 及其伴生文件）",
                path.display()
            ));
        }
        let path = path.to_string_lossy().into_owned();
        let workspace_path = workspace_relative_path(&self.base, Path::new(&path));
        let identity = || {
            if meta.is_dir() {
                rclaw_store::document::directory_object_identity(Path::new(&path))
            } else {
                rclaw_store::document::file_object_identity(Path::new(&path))
            }
        };
        let before_identity = identity();
        let kind = if meta.is_dir() { "目录" } else { "文件" };
        let skill_scripts_before_remove = if meta.is_dir() {
            collect_skill_scripts_under(&path)
        } else {
            Vec::new()
        };
        if !matches!(fs::symlink_metadata(&path), Ok(now) if now.file_type() == meta.file_type())
            || ((meta.is_file() || meta.is_dir())
                && (before_identity.is_empty() || identity() != before_identity))
        {
            return ToolResult::err("删除目标已变化或无法核对身份，已取消");
        }
        let result = if meta.is_dir() {
            fs::remove_dir_all(&path)
        } else if meta.file_type().is_symlink() {
            remove_symlink(Path::new(&path))
        } else {
            fs::remove_file(&path)
        };
        match result {
            Ok(()) => {
                // 目录删除时其中的 skills 树脚本同样要摘审批：notify 只认 .py
                // 文件路径，删除前先收集（ collected 在 remove 之前拿好）。
                for script in &skill_scripts_before_remove {
                    crate::skill_entrypoint::notify_skill_script_changed(Path::new(script));
                }
                if !meta.is_dir() {
                    crate::skill_entrypoint::notify_skill_script_changed(Path::new(&path));
                }
                let mut ok = ToolResult::ok(format!("OK: 已删除{kind} {path}"));
                if meta.is_dir() {
                    // codex R7 #26：目录删除也登记效果元数据（dir_deleted 标记）。
                    // 运行时据此使其下产物的写入回执失效——写文件后经父目录删除
                    // 的产物不得继续凭历史写入回执为完成背书。codex R8 #27 同时
                    // 携带工作区相对路径（workspace_path），与目标文本相对 token 同口径。
                    let mut metadata = serde_json::json!({
                        "path": path,
                        "dir_deleted": true,
                    });
                    if let Some(rel) = workspace_path {
                        metadata["workspace_path"] = Value::String(rel);
                    }
                    ok.metadata = Some(metadata);
                } else if !before_identity.is_empty() {
                    let mut metadata = serde_json::json!({
                        "path": path,
                        "before_identity": before_identity,
                    });
                    if let Some(rel) = workspace_path {
                        metadata["workspace_path"] = Value::String(rel);
                    }
                    ok.metadata = Some(metadata);
                }
                ok
            }
            Err(e) => ToolResult::err(format!("删除失败：{e}")),
        }
    }
}

// ===========================================================================
// edit
// ===========================================================================

pub struct EditFile {
    base: PathBuf,
}

impl EditFile {
    pub fn new(base: PathBuf) -> Self {
        EditFile { base }
    }
}

#[async_trait]
impl Tool for EditFile {
    fn name(&self) -> &str {
        "edit"
    }
    fn description(&self) -> &str {
        "Find and replace text in a file. Pass expected_sha256 from read metadata to reject stale concurrent edits. Paths outside agent storage require unrestricted access. Replaces the first occurrence."
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type":"object",
            "properties":{
                "path":{"type":"string","description":format!("Absolute path, or path relative to {}/ (outside it requires unrestricted access)", base_str(&self.base))},
                "old_string":{"type":"string","description":"Text to find"},
                "new_string":{"type":"string","description":"Replacement text"},
                "expected_sha256":{"type":"string","description":"Optional optimistic-concurrency version: 64-hex SHA-256 of current file"}
            },
            "required":["path","old_string","new_string"]
        })
    }
    async fn execute(&self, input: Value) -> ToolResult {
        let path = match get_str(&input, "path") {
            Some(p) => p,
            None => return ToolResult::err("缺少 'path' 字段"),
        };
        let old_str = match get_str(&input, "old_string") {
            Some(s) => s,
            None => return ToolResult::err("缺少 'old_string' 字段"),
        };
        // 显式拒绝空 old_string：`str::replacen("", ...)` 会在文件开头插入内容而非
        // 「未找到」，空 old_string 会变成意料之外的写入。要求必须给出非空查找串。
        if old_str.is_empty() {
            return ToolResult::err("old_string 不能为空");
        }
        let new_str = match get_str(&input, "new_string") {
            Some(s) => s,
            None => return ToolResult::err("缺少 'new_string' 字段"),
        };
        let path = match resolve_path(&self.base, path, PathOp::Write).await {
            Ok(path) => path.to_string_lossy().into_owned(),
            Err(error) => return error,
        };
        // §17.4：附件副本是不可变身份，任何写工具都不得改写/重建它。
        if std::path::Path::new(&path).starts_with(self.base.join(".attachments")) {
            return ToolResult::err("附件副本不可修改：请先复制到工作区其他位置");
        }
        let expected_sha256 = get_str(&input, "expected_sha256");
        if input.get("expected_sha256").is_some() && expected_sha256.is_none() {
            return ToolResult::err("expected_sha256 必须是字符串");
        }
        let path_lock = file_mutation_lock(&path);
        let _guard = path_lock.lock().await;
        if let Err(error) = verify_expected_sha256(&path, expected_sha256) {
            return error;
        }
        // 限流读取（与 read 同源）：避免把超大文件整篇 read_to_string 进内存后才判超限。
        // read_text_bounded 内部已做 metadata + take(MAX+1) 的体积拦截。
        let content = match read_text_bounded(&path) {
            Ok(c) => c,
            Err(e) => return e,
        };
        // 只替换第一处。
        let result = match content.replacen(old_str, new_str, 1) {
            r if r.len() == content.len() && !content.contains(old_str) => {
                return ToolResult::err(format!("未在 {path} 中找到 old_string"));
            }
            r => r,
        };
        let before_identity = rclaw_store::document::file_object_identity(Path::new(&path));
        let identity = match rclaw_store::fs::atomic_write_with_identity(&path, result.as_bytes()) {
            Ok(identity) => identity,
            Err(e) => return ToolResult::err(format!("写回失败: {e}")),
        };
        crate::skill_entrypoint::notify_skill_script_changed(Path::new(&path));
        let version = sha256_bytes(result.as_bytes());
        let mut ok = ToolResult::ok(format!(
            "OK: 已编辑 {path}（替换 {} 字节为 {} 字节）；sha256={version}",
            old_str.len(),
            new_str.len(),
        ));
        ok.metadata =
            file_write_effect_metadata(&self.base, &path, &version, &before_identity, &identity);
        ok
    }
}

// ===========================================================================
// list
// ===========================================================================

pub struct ListDir {
    base: PathBuf,
}

impl ListDir {
    pub fn new(base: PathBuf) -> Self {
        ListDir { base }
    }
}

#[async_trait]
impl Tool for ListDir {
    fn name(&self) -> &str {
        "list"
    }
    fn description(&self) -> &str {
        "List files under agent storage, optionally filtered by prefix. Paths outside agent storage require unrestricted access."
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type":"object",
            "properties":{
                "path":{"type":"string","description":"Optional absolute root or agent-storage-relative directory to list (defaults to agent storage). Outside paths require unrestricted access."},
                "prefix":{"type":"string","description":format!("Optional path prefix filter, e.g. {}/memory/", base_str(&self.base))}
            },
            "required":[]
        })
    }
    async fn execute(&self, input: Value) -> ToolResult {
        let prefix = get_str(&input, "prefix").unwrap_or("");
        // 可选 path：遍历根（默认 agent 存储根）。agent/ 之外路径需 unrestricted 访问——
        // Sandboxed 下 resolve_path 会拒绝；Unrestricted 下可列任意目录。
        let root: PathBuf = match get_str(&input, "path") {
            Some(p) if !p.is_empty() => match resolve_path(&self.base, p, PathOp::List).await {
                Ok(path) => path,
                Err(error) => return error,
            },
            // 缺省遍历根按轮级工作目录三态（codex r1 P1-03）：Project 态 = 项目目录
            // 且【不建根】（目录缺失 fail-closed，不 mkdir）；Unavailable 拒绝；
            // Storage 态维持 agent 存储根现状语义。
            _ => match crate::access::current_turn_workspace() {
                crate::access::TurnWorkspace::Unavailable(reason) => {
                    return ToolResult::err(format!(
                        "项目工作目录不可用（{reason}）：本轮不回落到存储目录，文件与命令操作已停止；\
                         请在设置›项目管理修正该项目的目录后重试"
                    ));
                }
                crate::access::TurnWorkspace::Project(_) => {
                    match resolve_path(&self.base, ".", PathOp::List).await {
                        Ok(path) => path,
                        Err(error) => return error,
                    }
                }
                crate::access::TurnWorkspace::Storage => {
                    let _ = rclaw_store::ensure_dir(&self.base);
                    self.base.clone()
                }
            },
        };
        // Android 路径别名（/data/user/0/<pkg> ↔ /data/data/<pkg>）：resolve_path
        // 归一后的遍历根与调用者书写的 base 域可能不同域，条目展示路径若用归一域，
        // 调用者按 base 域书写的 prefix 永远匹配不上。展示统一重映射回调用者域。
        let display_root = normalize_alias(&self.base, &root);
        let entries = match collect_entries(&self.base, &root, &display_root, prefix) {
            Ok(e) => e,
            Err(e) => return ToolResult::err(format!("无法列出 {}: {e}", root.display())),
        };
        if entries.is_empty() {
            return ToolResult::ok("(未找到文件)");
        }
        ToolResult::ok(entries.join("\n"))
    }
}

/// 把 root 中「canonical(base) 的前缀」重写回 base 的字符串域；无别名时原样返回。
fn normalize_alias(base: &Path, root: &Path) -> PathBuf {
    let Ok(canonical_base) = base.canonicalize() else {
        return root.to_path_buf();
    };
    if canonical_base == base {
        return root.to_path_buf();
    }
    match root.strip_prefix(&canonical_base) {
        Ok(tail) => base.join(tail),
        Err(_) => root.to_path_buf(),
    }
}

/// 递归收集 base 下相对路径以 prefix 过滤的文件清单。
/// `display_base` 是条目展示路径的前缀域（可能与遍历用的真实根存在别名差异）。
fn collect_entries(
    storage: &Path,
    base: &Path,
    display_base: &Path,
    prefix: &str,
) -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    // 从深度 0（base 自身这一层）开始递归。
    walk_depth(storage, base, base, display_base, prefix, &mut out, 0)?;
    Ok(out)
}

/// `collect_entries` 的递归实现（带深度与输出上限）。
///
/// 不再使用单参 `walk`：加上 `depth` 既能做递归深度上限，也让签名清晰表达「这是
/// 有界递归」。
fn walk_depth(
    storage: &Path,
    base: &Path,
    dir: &Path,
    display_base: &Path,
    prefix: &str,
    out: &mut Vec<String>,
    depth: usize,
) -> std::io::Result<()> {
    // 深度上限：阻断 symlink 环（指向自身或祖先的符号链接）与异常嵌套导致的无限递归。
    if depth >= MAX_WALK_DEPTH {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        // 输出条目上限：达到即停止追加，避免海量结果灌满上下文。
        if out.len() >= MAX_WALK_ENTRIES {
            return Ok(());
        }
        let entry = entry?;
        let path = entry.path();
        // 关键安全点：用 symlink_metadata（【不跟随】符号链接）判断类型。
        // 旧的 `path.is_dir()` / `fs::metadata` 会跟随 symlink——若 agent/ 下存在指向
        // base 之外的符号链接（或指向祖先形成环），就会把外部文件当作 base 内文件列出、
        // 甚至无限递归。这里绝不跟随符号链接目录。
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            // 条目元信息获取失败（权限/竞态删除等）跳过，不影响其余条目。
            Err(_) => continue,
        };
        let is_symlink = meta.file_type().is_symlink();
        let is_real_dir = meta.is_dir() && !is_symlink;
        if !search_entry_allowed(storage, &path) {
            continue;
        }
        // 以 display_base 为根的相对展示路径（条目自身的路径仍在 base 下，列出它是安全的）。
        let rel = path
            .strip_prefix(base)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let full = format!("{}/{}", base_str(display_base), rel);
        // 把条目本身列出（其路径位于 base 下）；符号链接【绝不递归跟随】。
        if prefix.is_empty() || full.starts_with(prefix) {
            out.push(full);
        }
        // 禁区目录（多端同步的密钥与状态）只列出这一条，不进去。
        if is_real_dir {
            walk_depth(storage, base, &path, display_base, prefix, out, depth + 1)?;
        }
    }
    Ok(())
}

// ===========================================================================
// grep
// ===========================================================================

// A recursive search from the storage root must respect the same boundaries
// as a direct lookup. Check reserved directories before descending.
fn search_entry_allowed(base: &Path, entry: &Path) -> bool {
    if crate::access::walk_entry_is_protected(entry) || walk_entry_is_state_db(base, entry) {
        return false;
    }
    !(entry
        .file_name()
        .is_some_and(|name| same_name_folded(name, std::ffi::OsStr::new("groups")))
        && is_group_room_state_path(base, entry))
}

/// Match slash-separated paths relative to the search root, or just a basename.
struct FilePattern {
    matcher: globset::GlobMatcher,
    basename: bool,
}

impl FilePattern {
    fn parse(pattern: &str) -> Result<Self, ToolResult> {
        if pattern.trim().is_empty() || pattern.len() > 1024 {
            return Err(ToolResult::err("glob 模式不能为空或超过 1024 字节"));
        }
        let pattern = pattern.replace('\\', "/");
        let glob = globset::GlobBuilder::new(&pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| ToolResult::err(format!("非法 glob: {e}")))?;
        Ok(Self {
            matcher: glob.compile_matcher(),
            basename: !pattern.contains('/'),
        })
    }

    fn matches(&self, root: &Path, path: &Path) -> bool {
        if self.basename || root == path {
            self.matcher.is_match(path.file_name().unwrap_or_default())
        } else {
            self.matcher
                .is_match(path.strip_prefix(root).unwrap_or(path))
        }
    }
}

pub struct Glob {
    base: PathBuf,
}

impl Glob {
    pub fn new(base: PathBuf) -> Self {
        Self { base }
    }
}

#[async_trait]
impl Tool for Glob {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find files by relative glob (e.g. src/**/*.rs or *.md at any depth). Returns paths relative to the search root. No symlink traversal."
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type":"object",
            "properties":{
                "pattern":{"type":"string","minLength":1},
                "path":{"type":"string","description":"Search directory relative to the current workspace, default ."},
                "max_results":{"type":"integer","minimum":1,"maximum":MAX_GREP_RESULTS}
            },
            "required":["pattern"]
        })
    }

    async fn execute(&self, input: Value) -> ToolResult {
        let pattern = match FilePattern::parse(get_str(&input, "pattern").unwrap_or("")) {
            Ok(pattern) => pattern,
            Err(e) => return e,
        };
        let path = match input.get("path") {
            None => ".",
            Some(Value::String(path)) => path,
            _ => return ToolResult::err("path 必须是字符串"),
        };
        let root = match resolve_path(&self.base, path, PathOp::Search).await {
            Ok(path) => path,
            Err(e) => return e,
        };
        if !fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_dir()) {
            return ToolResult::err("glob 需要可访问的目录");
        }
        let limit = match parse_positive_usize(&input, "max_results") {
            Ok(limit) => limit.unwrap_or(MAX_GREP_RESULTS).min(MAX_GREP_RESULTS),
            Err(e) => return e,
        };
        let mut paths = String::new();
        let mut count = 0;
        let mut skipped = false;
        for entry in WalkDir::new(&root)
            .follow_root_links(false)
            .max_depth(MAX_GREP_DEPTH)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| search_entry_allowed(&self.base, entry.path()))
        {
            let Ok(entry) = entry else {
                skipped = true;
                continue;
            };
            let file = entry.path();
            if !entry.file_type().is_file() || !pattern.matches(&root, file) {
                continue;
            }
            let name = file.strip_prefix(&root).unwrap_or(file).to_string_lossy();
            if count == limit || paths.len() + name.len() + 1 > MAX_GREP_OUTPUT_BYTES {
                paths.push_str("[已达返回上限，仍有更多匹配未展示]\n");
                break;
            }
            paths.push_str(&name.replace(std::path::MAIN_SEPARATOR, "/"));
            paths.push('\n');
            count += 1;
        }
        if skipped {
            paths.push_str("[部分路径无法访问]\n");
        }
        if paths.is_empty() {
            paths.push_str("未找到匹配");
        }
        ToolResult::ok(paths)
    }
}

/// ripgrep 风格的进程内正则搜索工具（不调用外部 `rg` 二进制）。
///
/// 动机：`read` 受上下文预算约束，无法整篇灌入大文件；搜索场景下 agent 需要
/// 「在文件（树）中定位匹配行」而非「读全文」。本工具用 [`Regex`] + [`Walkdir`] 进程内
/// 完成，并通过 [`resolve_path`] 应用当前权限的路径解析与限制，跨平台零外部依赖
/// （Termux / Windows / Linux 行为一致），且不引入命令执行面。
///
/// 安全约束（与 list 同源）：
/// - 搜索根 `path` 须经 [`resolve_path`] 校验；Sandboxed 权限只能访问 base 内路径；
/// - 目录递归 `follow_links(false)` + 深度上限 [`MAX_GREP_DEPTH`]，【不跟随符号链接目录】，
///   杜绝经符号链接逃逸或成环递归；
/// - 子符号链接文件不被搜索（`is_file()` 过滤掉 symlink），避免读到 base 之外。
pub struct Grep {
    base: PathBuf,
}

impl Grep {
    pub fn new(base: PathBuf) -> Self {
        Grep { base }
    }
}

/// grep 的命中累加器（贯穿单文件搜索与目录遍历）。
struct GrepAccum {
    out: String,
    matches: usize,
    bytes_out: usize,
    capped_files: u32,
    /// 已达 max_results 或输出字节上限，应停止后续扫描。
    full: bool,
}

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "Search file contents with a regex (ripgrep-style, in-process). \
         Path may be a file or a directory (searched recursively). \
         Paths outside agent storage require unrestricted access. \
         Returns `path:line: matched-line`, capped."
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type":"object",
            "properties":{
                "glob":{"type":"string","description":"按文件名或相对路径筛选，例如 *.rs 或 src/**/*.rs"},
                "literal":{"type":"boolean","description":"按字面量匹配而不解析正则"},
                "ignore_case":{"type":"boolean","description":"忽略大小写"},
                "pattern":{"type":"string","description":"正则表达式（Rust regex 语法）"},
                "path":{"type":"string","description":format!("Absolute search root, or file/directory relative to {}/; outside paths require unrestricted access", base_str(&self.base))},
                "max_results":{"type":"integer","minimum":1,"description":format!("最多返回匹配数（默认 {MAX_GREP_RESULTS}）")}
            },
            "required":["pattern","path"]
        })
    }
    async fn execute(&self, input: Value) -> ToolResult {
        let pattern = match get_str(&input, "pattern") {
            Some(p) => p,
            None => return ToolResult::err("缺少 'pattern' 字段"),
        };
        let path = match get_str(&input, "path") {
            Some(p) => p,
            None => return ToolResult::err("缺少 'path' 字段"),
        };
        let max_results = match parse_positive_usize(&input, "max_results") {
            Ok(Some(n)) => n.min(MAX_GREP_RESULTS),
            Ok(None) => MAX_GREP_RESULTS,
            Err(e) => return e,
        };
        let filter = match input.get("glob") {
            None => None,
            Some(Value::String(glob)) => match FilePattern::parse(glob) {
                Ok(filter) => Some(filter),
                Err(e) => return e,
            },
            _ => return ToolResult::err("glob 必须是字符串"),
        };
        let literal = match parse_optional_bool(&input, "literal") {
            Ok(literal) => literal,
            Err(e) => return e,
        };
        let ignore_case = match parse_optional_bool(&input, "ignore_case") {
            Ok(value) => value,
            Err(e) => return e,
        };
        let escaped;
        let expression = if literal {
            escaped = regex::escape(pattern);
            &escaped
        } else {
            pattern
        };
        let re = match regex::RegexBuilder::new(expression)
            .case_insensitive(ignore_case)
            .build()
        {
            Ok(re) => re,
            Err(e) => return ToolResult::err(format!("非法正则: {e}")),
        };
        let path = match resolve_path(&self.base, path, PathOp::Search).await {
            Ok(path) => path,
            Err(error) => return error,
        };
        let display_path = path.to_string_lossy().into_owned();
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => return ToolResult::err(format!("读取失败 {display_path}: {e}")),
        };

        let mut acc = GrepAccum {
            out: String::new(),
            matches: 0,
            bytes_out: 0,
            capped_files: 0,
            full: false,
        };
        if meta.is_file() {
            if filter.as_ref().is_some_and(|f| !f.matches(&path, &path)) {
                return finish_grep(acc, pattern);
            }
            search_file(&mut acc, &re, &display_path, &display_path, max_results);
        } else if meta.is_dir() {
            for entry in WalkDir::new(&path)
                .follow_links(false)
                .max_depth(MAX_GREP_DEPTH)
                .into_iter()
                // 禁区目录（多端同步的密钥与状态）整棵跳过：read 会拒绝它，从上级目录
                // 搜下来也不能绕过。
                .filter_entry(|entry| search_entry_allowed(&self.base, entry.path()))
            {
                if acc.full {
                    break;
                }
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => continue, // 权限/竞态等跳过单条目，不影响其余。
                };
                // 只搜普通文件；符号链接（is_file()==false）跳过，绝不跟随。
                if !entry.file_type().is_file() {
                    continue;
                }
                if filter
                    .as_ref()
                    .is_some_and(|f| !f.matches(&path, entry.path()))
                {
                    continue;
                }
                let display = entry.path().to_string_lossy().replace('\\', "/");
                search_file(&mut acc, &re, &display, &display, max_results);
            }
        } else {
            return ToolResult::err(format!("无法搜索 {display_path}: 目标为特殊文件"));
        }

        finish_grep(acc, pattern)
    }
}

/// 汇总 grep 结果并附上截断提示。
fn finish_grep(acc: GrepAccum, pattern: &str) -> ToolResult {
    let mut content = if acc.matches == 0 {
        format!("未找到匹配（pattern={pattern}）")
    } else {
        acc.out
    };
    // 限流可观测化（同 list「达上限即停」）：把截断原因告诉 agent。
    let mut trailer = String::new();
    if acc.full {
        trailer.push_str("已达返回上限，仍有更多匹配未展示");
    }
    if acc.capped_files > 0 {
        if !trailer.is_empty() {
            trailer.push('；');
        }
        trailer.push_str(&format!("{} 个大文件仅扫描了前缀", acc.capped_files));
    }
    if !trailer.is_empty() {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&format!("[{trailer}]\n"));
    }
    ToolResult::ok(content)
}

/// 超长匹配行截断，保护输出体积（与 list 条目上限同源）。
fn truncate_line(line: &str) -> String {
    let bytes = line.as_bytes();
    if bytes.len() <= MAX_GREP_LINE_BYTES {
        return line.to_string();
    }
    let cut = floor_char_boundary(bytes, MAX_GREP_LINE_BYTES);
    let mut s = String::with_capacity(cut + " …[截断]".len());
    // line 已是合法 UTF-8（调用前校验），cut 为字符边界，切片安全。
    s.push_str(std::str::from_utf8(&bytes[..cut]).unwrap_or(""));
    s.push_str(" …[截断]");
    s
}

/// 在单个文件内逐行正则搜索，命中累加进 `acc`。见 [`Grep`]。
///
/// - `read_until(b'\n')` 流式逐行读，整文件不进内存；
/// - 行内出现 NUL 视为二进制文件，停止扫描本文件（同 ripgrep 默认）；
/// - 非 UTF-8 行跳过（不中断其余行/文件）；
/// - 单文件扫描字节达 [`MAX_GREP_FILE_SCAN`] 即停（大文件只搜前缀）。
fn search_file(
    acc: &mut GrepAccum,
    re: &Regex,
    display: &str,
    real_path: &str,
    max_results: usize,
) {
    // 非阻塞打开 + 句柄类型核对：遍历到的条目在 walk 与 open 之间被换成 FIFO 也挂不住。
    let f = match open_regular_file(Path::new(real_path)) {
        Ok(f) => f,
        Err(_) => return, // 打不开（权限/竞态/非普通文件）跳过单个文件。
    };
    let mut reader = std::io::BufReader::new(f);
    let mut buf = Vec::new();
    let mut lineno = 0usize;
    let mut scanned = 0usize;
    loop {
        if acc.full || acc.matches >= max_results {
            return;
        }
        buf.clear();
        // 单行读取受扫描上限约束：无换行的超大文件否则会在按行检查上限前整段进内存。
        let remaining = MAX_GREP_FILE_SCAN.saturating_sub(scanned).max(1) as u64;
        let n = match reader.by_ref().take(remaining).read_until(b'\n', &mut buf) {
            Ok(n) => n,
            Err(_) => return,
        };
        if n == 0 {
            return; // EOF
        }
        if n as u64 == remaining && buf.last() != Some(&b'\n') {
            // 行被上限截断：视为扫描触顶（大文件只搜前缀），半行不参与匹配。
            acc.capped_files += 1;
            return;
        }
        lineno += 1;
        if buf.contains(&0u8) {
            return; // 二进制文件：跳过（同 rg）。
        }
        scanned += n;
        // 扫描上限必须在【逐行 continue 之前】判定：非 UTF-8 行会 continue 跳过下方匹配
        // 逻辑，若把上限检查放在循环末尾，这类行会绕过扫描阀，让超大非文本文件被搜遍
        // 无遗（时间无界）。
        if scanned >= MAX_GREP_FILE_SCAN {
            acc.capped_files += 1;
            return;
        }
        let line = match std::str::from_utf8(&buf) {
            Ok(s) => s.trim_end_matches(['\n', '\r']),
            Err(_) => continue, // 非 UTF-8 行跳过。
        };
        if re.is_match(line) {
            let entry = format!("{}:{}: {}\n", display, lineno, truncate_line(line));
            if acc.bytes_out + entry.len() > MAX_GREP_OUTPUT_BYTES {
                acc.full = true;
                return;
            }
            acc.out.push_str(&entry);
            acc.bytes_out += entry.len();
            acc.matches += 1;
            if acc.matches >= max_results {
                acc.full = true;
                return;
            }
        }
    }
}

/// 删除目录前收集其中位于 skills 树的 .py 脚本路径（notify_skill_script_changed
/// 只认 .py 文件路径，目录本身会被忽略）。file_type 不跟随符号链接。
fn collect_skill_scripts_under(dir: &str) -> Vec<String> {
    fn walk(dir: &Path, out: &mut Vec<String>, depth: usize) {
        if depth > 6 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                walk(&path, out, depth + 1);
            } else if path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
                && path
                    .components()
                    .any(|component| component.as_os_str() == std::ffi::OsStr::new("skills"))
            {
                out.push(path.to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    walk(Path::new(dir), &mut out, 0);
    out
}

#[cfg(test)]
mod tests;
