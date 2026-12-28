//! 内置文档浏览器与收藏夹命令（docs/document-browser-design.md）。
//!
//! 所有动作统一按 `doc_id` 重新确认当前授权根、完整路径、普通文件与文件版本
//! （SHA-256）；文件内容仍在原位置，索引在本机 `state.sqlite`。

use std::cmp::Ordering;

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use pinyin::ToPinyin;
use serde::{Deserialize, Serialize};

use sha2::{Digest, Sha256};
use tauri::State;

use rclaw_store::document::{DocumentOriginView, DocumentRecord, TrustedExistingUpdate};
use rclaw_store::fs::Layout;

use crate::state::AppState;

use super::{
    encode_base64, is_redirect_meta, run_blocking, storage_workspace_root, MEDIA_MAX_BYTES,
};

const DOCUMENTS_SCAN_KV: &str = "documents-scan-state";

fn layout_of(state: &AppState) -> Layout {
    state
        .layout()
        .unwrap_or_else(|| Layout::new(state.home.join("agent")))
}

fn normalized_ext(path_or_name: &str) -> String {
    path_or_name
        .rsplit('.')
        .next()
        .filter(|_| path_or_name.contains('.'))
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn is_confirmed_missing_error(error: &str) -> bool {
    (error.contains("文件已删除或移动") || error.contains("文件不存在"))
        && !error.contains("读取文档失败")
}

/// 文件对象身份（Unix `dev:ino` / Windows `volume_serial:file_index`，均为十进制）：
/// 队列不变量与迁移证据共用同一格式判据（codex R10 #26）。
fn is_valid_object_identity(identity: &str) -> bool {
    let mut parts = identity.split(':');
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(second) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    !first.is_empty()
        && !second.is_empty()
        && first.bytes().all(|b| b.is_ascii_digit())
        && second.bytes().all(|b| b.is_ascii_digit())
}

/// 严格 SHA-256 hex 判据（调用方先 trim + ASCII 小写化）。
fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 在保存/扫描共用的 file-path 变更锁内复核缺席并条件把可用记录置为 missing
/// （codex R10 #24）：锁内重新读取当前记录、重新解析文件是否仍缺席、重读待核对
/// 队列；任一环节显示文件已恢复、记录已变化/身份已更新或仍有待重试转换时放弃
/// 退役，避免并发保存把有效转换入队到已被退役的记录上。
fn retire_missing_document_locked(
    session: &rclaw_store::SessionStore,
    doc_id: &str,
    root_key: &str,
    rel_path: &str,
) -> bool {
    let docs = session.documents();
    let Ok(Some(initial)) = docs.get(doc_id) else {
        return false;
    };
    if initial.status != "available"
        || initial.kind != "file"
        || initial.root_key != root_key
        || initial.rel_path != rel_path
    {
        return false;
    }
    let full = Path::new(&initial.root_key).join(&initial.rel_path);
    let lock = rclaw_tools::files::workspace_file_mutation_lock(&full.to_string_lossy());
    let _guard = lock.blocking_lock();
    let Ok(Some(current)) = docs.get(doc_id) else {
        return false;
    };
    if current.status != "available"
        || current.kind != "file"
        || current.root_key != root_key
        || current.rel_path != rel_path
    {
        return false;
    }
    if read_pending_reconcile_state(session).blocks_retirement(&current.root_key, &current.rel_path)
    {
        return false;
    }
    // 锁内重新解析：等待锁期间文件被恢复或替换时不退役，交给正常扫描/身份对账。
    match resolve_doc_file(&current) {
        Ok(_) => return false,
        Err(error) if !is_confirmed_missing_error(&error) => return false,
        Err(_) => {}
    }
    matches!(
        docs.set_status_if_identity(&current.doc_id, &current.file_identity, "missing"),
        Ok(true)
    )
}

const DOCUMENTS_RECONCILE_KV: &str = "documents-reconcile-pending";
static DOCUMENTS_RECONCILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 读取待核对队列的严格状态（codex R9 #18 / R10 #26）：使用严格 KV 解码（非法
/// JSON 返回错误而不是当作缺失），只有「不存在」或「全部条目通过完整 transition
/// invariants 的数组」才算可读；非数组、包含 malformed 条目的数组一律视为损坏，
/// 调用方必须保留原始 kv 内容，不得清空/覆盖，直到恢复。
fn read_valid_reconcile_entries(
    session: &rclaw_store::SessionStore,
) -> Result<Option<Vec<serde_json::Value>>, String> {
    let journal = session.journal();
    match journal
        .kv_get_strict(DOCUMENTS_RECONCILE_KV)
        .map_err(|e| format!("读取待核对队列失败: {e}"))?
    {
        None => Ok(None),
        Some(value) => match value.as_array() {
            Some(entries)
                if entries
                    .iter()
                    .all(|entry| reconcile_entry_key(entry).is_some()) =>
            {
                Ok(Some(entries.clone()))
            }
            _ => Err("待核对队列状态损坏".to_string()),
        },
    }
}

pub(super) fn record_document_reconciliation(
    session: &rclaw_store::SessionStore,
    entry: serde_json::Value,
) -> Result<(), String> {
    let _guard = DOCUMENTS_RECONCILE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut entries = match read_valid_reconcile_entries(session) {
        Ok(Some(entries)) => entries,
        Ok(None) => Vec::new(),
        Err(_) => {
            return Err(
                "待核对队列状态损坏；已保留原队列内容，未写入新记录，请先恢复队列".to_string(),
            )
        }
    };
    if reconcile_entry_key(&entry).is_none() {
        return Err("待核对记录格式不完整，未写入".to_string());
    }
    // 同一文件同一代次只保留一条（失败重试替换旧项）；不淘汰未解决条目，
    // 避免瞬时故障导致可恢复的索引更新被静默丢弃。
    let same_entry = |existing: &serde_json::Value| {
        existing.get("root_key") == entry.get("root_key")
            && existing.get("rel_path") == entry.get("rel_path")
            && existing.get("new_identity") == entry.get("new_identity")
    };
    if let Some(slot) = entries.iter_mut().find(|existing| same_entry(existing)) {
        *slot = entry;
    } else {
        entries.push(entry);
    }
    session
        .journal()
        .kv_set(DOCUMENTS_RECONCILE_KV, &serde_json::Value::Array(entries))
        .map_err(|e| format!("写入待核对队列失败: {e}"))
}

/// 待核对队列条目的稳定身份键：用于在「处理期间并发入队」时只移除本次已处理
/// 的原条目、保留新增/更新后的条目（codex R8 #10）。
#[derive(Clone, PartialEq, Eq, Hash)]
struct ReconcileEntryKey {
    root_key: String,
    rel_path: String,
    previous_identity: String,
    new_identity: String,
    version: String,
}

/// 待核对转换条目的完整不变量（codex R10 #26）：除字段齐全外，还要求授权根 /
/// 相对路径合法、前后对象身份均为非空合法身份、版本为合法 SHA-256 hex，
/// doc_id/size/modified_at 若存在且非 JSON null 也必须类型合法（null 表示
/// 入队时不携带事实，R11-c）。任何一条不满足都按 malformed 处理，整条队列
/// 视为不可读，绝不静默覆盖原内容。
fn reconcile_entry_key(entry: &serde_json::Value) -> Option<ReconcileEntryKey> {
    let object = entry.as_object()?;
    let root_key = object.get("root_key")?.as_str()?;
    if !Path::new(root_key).is_absolute() || root_key.contains('\0') {
        return None;
    }
    let rel_path = object.get("rel_path")?.as_str()?;
    if invalid_relative_doc_path(rel_path)
        || rel_path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    let previous_identity = object.get("previous_identity")?.as_str()?;
    let new_identity = object.get("new_identity")?.as_str()?;
    if !is_valid_object_identity(previous_identity) || !is_valid_object_identity(new_identity) {
        return None;
    }
    let version = object.get("version")?.as_str()?.trim().to_ascii_lowercase();
    if !is_sha256_hex(&version) {
        return None;
    }
    if let Some(doc_id) = object.get("doc_id") {
        let doc_id = doc_id.as_str()?;
        if doc_id.trim().is_empty() {
            return None;
        }
    }
    if let Some(size) = object.get("size") {
        if !size.is_null() {
            size.as_i64()?;
        }
    }
    if let Some(modified_at) = object.get("modified_at") {
        if !modified_at.is_null() {
            modified_at.as_i64()?;
        }
    }
    Some(ReconcileEntryKey {
        root_key: root_key.to_string(),
        rel_path: rel_path.to_string(),
        previous_identity: previous_identity.to_string(),
        new_identity: new_identity.to_string(),
        version,
    })
}

/// 待核对队列的可读状态（codex R8 #11）：扫描据此避开仍待重试的身份转换路径，
/// 队列读不可靠时暂停墓碑化/退役，避免把可信替换误判成外部替换而销毁可重试
/// 的索引更新。
enum PendingReconcileState {
    Readable(std::collections::HashSet<(String, String)>),
    Unreadable,
}

impl PendingReconcileState {
    fn blocks_retirement(&self, root_key: &str, rel_path: &str) -> bool {
        match self {
            PendingReconcileState::Unreadable => true,
            PendingReconcileState::Readable(paths) => paths
                .iter()
                .any(|(root, rel)| root.as_str() == root_key && rel.as_str() == rel_path),
        }
    }
}

fn read_pending_reconcile_state(session: &rclaw_store::SessionStore) -> PendingReconcileState {
    // 严格解码（codex R10 #26）：非法 JSON 视为损坏队列（Unreadable），不得当作
    // 空队列从而放行退役/覆盖。
    match session.journal().kv_get_strict(DOCUMENTS_RECONCILE_KV) {
        Ok(None) => PendingReconcileState::Readable(std::collections::HashSet::new()),
        Ok(Some(value)) => match value.as_array() {
            Some(entries) => {
                let mut paths = std::collections::HashSet::new();
                for entry in entries {
                    // codex R9 #18：任何 malformed 条目都让整条队列视为不可读，
                    // 防止损坏条目绕过退役保护或被重放合并时静默丢弃。
                    let Some(key) = reconcile_entry_key(entry) else {
                        return PendingReconcileState::Unreadable;
                    };
                    paths.insert((key.root_key, key.rel_path));
                }
                PendingReconcileState::Readable(paths)
            }
            None => PendingReconcileState::Unreadable,
        },
        Err(_) => PendingReconcileState::Unreadable,
    }
}

/// 单条路径上的待核对队列在路径锁内重建连续身份链（codex R9 #17 / R10 #25）：
/// 使用锁内重新读取的当前队列（含本次快照之后并发保存新入队的转换），只移除已
/// 落库或被本次提交覆盖的转换；链尾对象身份仍在但内容被原地改写（摘要变化）时
/// 以观察到的磁盘事实提交身份转换（不丢链、不退役文档），链尾对象已被替换/删除
/// 时才清理该链交给正常扫描。
fn reconcile_entries_for_path_locked(
    docs: &rclaw_store::document::DocumentStore,
    root_key: &str,
    rel_path: &str,
    entries: &[serde_json::Value],
) -> Vec<ReconcileEntryKey> {
    let mut removed: Vec<ReconcileEntryKey> = Vec::new();
    let current = match docs.find_by_path(root_key, rel_path) {
        Ok(current) => current,
        Err(_) => return removed,
    };
    let Some(current) = current else {
        // 索引里已无对应记录（codex R7 #45）：无可核对对象，丢弃该路径历史转换。
        return entries.iter().filter_map(reconcile_entry_key).collect();
    };
    if current.status == "missing" || current.kind != "file" {
        return entries.iter().filter_map(reconcile_entry_key).collect();
    }
    let current_identity = current.file_identity.clone();
    if current_identity.is_empty() {
        return removed;
    }
    let mut used = vec![false; entries.len()];
    // 索引已到达链尾时，倒序清理已提交的转换。原地改写会改变摘要，
    // 不能因此在出队失败重试时遗留旧链。这里只出队，不授予任何新身份。
    let mut committed = current_identity.as_str();
    for (index, entry) in entries.iter().enumerate().rev() {
        if entry.get("new_identity").and_then(|v| v.as_str()) == Some(committed) {
            if let Some(key) = reconcile_entry_key(entry) {
                used[index] = true;
                removed.push(key);
                committed = entry
                    .get("previous_identity")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
            }
        }
    }
    // 从当前索引身份出发，按队列顺序拼接连续身份链 A→B、B→C ...；链中每个
    // 条目都记录了一次「磁盘已确认装入 new_identity 后索引刷新失败」的保存。
    let mut chain_indices: Vec<usize> = Vec::new();
    let mut chain_prev = current_identity.clone();
    let mut chain_new = String::new();
    loop {
        let mut next: Option<usize> = None;
        for (index, entry) in entries.iter().enumerate() {
            if used[index] {
                continue;
            }
            let previous = entry
                .get("previous_identity")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if previous == chain_prev {
                next = Some(index);
                break;
            }
        }
        let Some(index) = next else {
            break;
        };
        let entry = &entries[index];
        used[index] = true;
        chain_indices.push(index);
        chain_new = entry
            .get("new_identity")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        chain_prev = chain_new.clone();
    }
    if chain_indices.is_empty() {
        return removed;
    }
    let full = Path::new(root_key).join(rel_path);
    let root = Path::new(root_key);
    let facts = match verified_file_facts_checked(&full, root, "") {
        Ok(facts) => facts,
        Err(_) => return removed,
    };
    let (disk_version, disk_size, disk_modified, disk_identity) = facts;
    let disk_version_lower = disk_version.trim().to_ascii_lowercase();
    let remove_chain = |removed: &mut Vec<ReconcileEntryKey>| {
        for &index in &chain_indices {
            if let Some(key) = reconcile_entry_key(&entries[index]) {
                removed.push(key);
            }
        }
    };
    if disk_identity != chain_new {
        // 磁盘对象已不是链尾目标（外部写者替换/删除）：链内转换已被明确取代，
        // 移除链条目交给正常扫描按当前磁盘事实处理；不波及其他路径或链外条目。
        remove_chain(&mut removed);
        return removed;
    }
    // codex R10 #25：磁盘身份仍等于链尾目标（例如 A→B 已入队后外部编辑器在同
    // inode 上原地改写 B，摘要与队列记录的版本不同）。此时不得把整条链当作过期
    // 丢弃：索引仍停在 A，下一次扫描会把 B 误判为外部替换而退役文档/收藏。
    // 直接以观察到的磁盘事实把身份转换（A→B）提交进索引：doc_id/收藏/来源保持，
    // 版本更新为当前 B 的内容摘要；失败则保留未解决转换，继续阻止退役。
    match docs.update_trusted_existing_outcome(
        root_key,
        rel_path,
        disk_size,
        &disk_version_lower,
        disk_modified,
        &current_identity,
        &chain_new,
        None,
    ) {
        Ok(TrustedExistingUpdate::Updated) | Ok(TrustedExistingUpdate::NoIndexRow) => {
            remove_chain(&mut removed);
        }
        Ok(TrustedExistingUpdate::Rejected) => match docs.find_by_path(root_key, rel_path) {
            Ok(Some(now)) => {
                if now.status == "missing"
                    || (now.file_identity == chain_new
                        && now.version.trim().eq_ignore_ascii_case(&disk_version_lower))
                {
                    remove_chain(&mut removed);
                }
            }
            Ok(None) => remove_chain(&mut removed),
            Err(_) => {}
        },
        Err(_) => {}
    }
    removed
}

/// 重放「磁盘已更新但索引刷新失败」的核对记录：只在当前文件身份仍等于那次
/// 已验证的新身份时条件刷新索引，避免把后来外部写入的身份误写进数据库。
/// 取得每条路径的变更锁后重新读取当前队列并重建连续身份链（codex R9 #17），
/// 避免并发保存新入队的 B→C 因旧快照里 A→B 被过早移除而永久失配。
///
/// 锁序（codex R8 #10）：只在快照队列与合并写回时短暂持有
/// DOCUMENTS_RECONCILE_LOCK，等待文件变更锁期间绝不持有它——保存路径会持
/// 文件锁再入队等这把锁，同时持锁会形成死锁。写回时重新读取当前队列，
/// 只移除本次已处理/已提交覆盖的原条目，并发新入队的条目全部保留。
fn process_pending_document_reconciliations(session: &rclaw_store::SessionStore) {
    let entries = {
        let _guard = DOCUMENTS_RECONCILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match read_valid_reconcile_entries(session) {
            Ok(Some(entries)) => {
                if entries.is_empty() {
                    let _ = session.journal().kv_delete(DOCUMENTS_RECONCILE_KV);
                    return;
                }
                entries
            }
            Ok(None) | Err(_) => return,
        }
    };
    let mut paths: Vec<(String, String)> = Vec::new();
    let mut seen_paths: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    for entry in &entries {
        if let Some(key) = reconcile_entry_key(entry) {
            let pair = (key.root_key, key.rel_path);
            if seen_paths.insert(pair.clone()) {
                paths.push(pair);
            }
        }
    }
    for (root_key, rel_path) in paths {
        let full = Path::new(&root_key).join(&rel_path);
        let lock = rclaw_tools::files::workspace_file_mutation_lock(&full.to_string_lossy());
        let _mutation_guard = lock.blocking_lock();
        if let Err(error) = reconcile_pending_edit_transition(session, &root_key, &rel_path) {
            tracing::warn!("文档待核对记录未能处理: {error}");
        }
    }
}

/// 调用方已持有文件路径锁。哈希期间不持队列锁，出队先于下一次保存。
pub(super) fn reconcile_pending_edit_transition(
    session: &rclaw_store::SessionStore,
    root_key: &str,
    rel_path: &str,
) -> Result<(), String> {
    let path_entries: Vec<_> = {
        let _guard = DOCUMENTS_RECONCILE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        read_valid_reconcile_entries(session)?
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| {
                reconcile_entry_key(entry)
                    .is_some_and(|key| key.root_key == root_key && key.rel_path == rel_path)
            })
            .collect()
    };
    if path_entries.is_empty() {
        return Ok(());
    }
    let removed =
        reconcile_entries_for_path_locked(&session.documents(), root_key, rel_path, &path_entries);
    if removed.is_empty() {
        return Err("上次保存的文档身份尚未核对，请重新扫描后再试".into());
    }
    let _guard = DOCUMENTS_RECONCILE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(mut current) = read_valid_reconcile_entries(session)? else {
        return Ok(());
    };
    let removed: std::collections::HashSet<_> = removed.into_iter().collect();
    current.retain(|entry| !reconcile_entry_key(entry).is_some_and(|key| removed.contains(&key)));
    let pending = current.iter().any(|entry| {
        reconcile_entry_key(entry)
            .is_some_and(|key| key.root_key == root_key && key.rel_path == rel_path)
    });
    let journal = session.journal();
    if current.is_empty() {
        journal.kv_delete(DOCUMENTS_RECONCILE_KV)
    } else {
        journal.kv_set(DOCUMENTS_RECONCILE_KV, &serde_json::Value::Array(current))
    }
    .map_err(|e| format!("更新待核对队列失败: {e}"))?;
    if pending {
        return Err("文档仍有未核对的保存记录，请重新扫描后再试".into());
    }
    Ok(())
}

/// 异步命令在阻塞线程池执行待核对重放（codex R8 #9）：重放内部会用
/// `blocking_lock()` 等待文件变更锁，直接在 async 运行时线程调用会 panic。
async fn reconcile_pending_documents(session: rclaw_store::SessionStore) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        process_pending_document_reconciliations(&session);
    })
    .await
    .map_err(|e| format!("核对文档待处理任务失败: {e}"))
}

fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "md" | "markdown" | "txt" | "csv" | "tsv" | "json" | "jsonl" | "html" | "htm"
    )
}

fn is_spreadsheet_ext(ext: &str) -> bool {
    matches!(ext, "xlsx" | "xls")
}

fn is_deliverable_ext(ext: &str) -> bool {
    is_text_ext(ext)
        || is_spreadsheet_ext(ext)
        || matches!(
            ext,
            "pdf" | "doc" | "docx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "rtf"
        )
}

fn reader_kind_of(ext: &str) -> &'static str {
    if is_text_ext(ext) {
        "text"
    } else if is_spreadsheet_ext(ext) {
        "spreadsheet"
    } else {
        "external"
    }
}

fn mime_of(ext: &str) -> &'static str {
    match ext {
        "md" | "markdown" => "text/markdown",
        "txt" | "log" => "text/plain",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "json" => "application/json",
        "jsonl" => "application/x-ndjson",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

/// 当前授权的根（存储根 + 仍有效的项目工作目录），返回 `(canonical 路径, 根键)`。
fn authorized_roots_for(
    home: &Path,
    layout: &Layout,
    session: Option<&rclaw_store::SessionStore>,
) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let storage = storage_workspace_root(home);
    let key = storage.to_string_lossy().into_owned();
    out.push((storage, key));
    if let Some(session) = session {
        if let Ok(projects) = session.projects().list(false) {
            for project in projects {
                let Some(dir) = project.dir else { continue };
                let Some(canon) = rclaw_runtime::turn::validate_workspace_hint(&dir, layout) else {
                    continue;
                };
                let key = canon.to_string_lossy().into_owned();
                if !out.iter().any(|(_, existing)| existing == &key) {
                    out.push((canon, key));
                }
            }
        }
    }
    out
}

fn authorized_roots(state: &AppState) -> Vec<(PathBuf, String)> {
    let layout = layout_of(state);
    let session = state.session();
    authorized_roots_for(&state.home, &layout, session.as_ref())
}

fn root_is_authorized(roots: &[(PathBuf, String)], root_key: &str) -> bool {
    roots.iter().any(|(_, key)| key == root_key)
}

/// 解析文档当前磁盘路径（逐段拒绝链接/重解析点、越界与运行时保留对象）。
fn resolve_doc_file(doc: &DocumentRecord) -> Result<PathBuf, String> {
    let root = PathBuf::from(&doc.root_key);
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("文档所在目录不可用: {e}"))?;
    if root_canon != root {
        return Err("文档所在目录身份已改变，请重新扫描".to_string());
    }
    if invalid_relative_doc_path(&doc.rel_path) {
        return Err("非法文档路径".to_string());
    }
    let parts: Vec<&str> = doc.rel_path.split('/').collect();
    let mut full = root.clone();
    for (index, segment) in parts.iter().enumerate() {
        if segment.is_empty() || *segment == "." || *segment == ".." {
            return Err("非法文档路径".to_string());
        }
        full.push(segment);
        let meta = std::fs::symlink_metadata(&full).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("文件已删除或移动: {e}")
            } else {
                format!("读取文档失败: {e}")
            }
        })?;
        if is_redirect_meta(&meta) {
            return Err("文档路径包含符号链接或重解析点，已拒绝".to_string());
        }
        if index + 1 < parts.len() {
            if !meta.is_dir() {
                return Err("文档路径不是目录".to_string());
            }
        } else if !meta.is_file() {
            return Err("文档路径不是普通文件".to_string());
        }
    }
    let canon = full.canonicalize().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("文件已删除或移动: {e}")
        } else {
            format!("读取文档失败: {e}")
        }
    })?;
    if !canon.starts_with(&root) {
        return Err("文档路径越出工作区".to_string());
    }
    if super::is_state_db_target(&root, &canon) || super::is_room_state_target(&root, &canon) {
        return Err("运行时保留文件不在文档范围内".to_string());
    }
    // codex R9 #25：敏感策略同时作用于实际解析后的源路径（绝对路径/宿主分隔符）。
    if is_sensitive_doc_path(&canon.to_string_lossy()) {
        return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
    }
    Ok(canon)
}

fn checked_rel_segments(rel_path: &str) -> Result<Vec<&str>, String> {
    if invalid_relative_doc_path(rel_path) {
        return Err("非法文档路径".to_string());
    }
    let parts: Vec<&str> = rel_path.split('/').collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return Err("非法文档路径".to_string());
    }
    Ok(parts)
}

/// 词法剥离授权根前缀（Windows 统一 verbatim/普通路径与大小写，不访问文件系统；
/// 拒绝 `..`/根/盘符前缀）。用于把 checkpoint/前端传入的普通路径与 canonical
/// 根对齐后再做授权与重解析检查。
fn strip_root_lexical(path: &Path, root: &Path) -> Option<PathBuf> {
    use std::path::Component;
    #[cfg(windows)]
    {
        fn norm(text: &str) -> String {
            let text = text.replace('/', "\\");
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                format!(r"\\{rest}")
            } else if let Some(rest) = text.strip_prefix(r"\\?\") {
                rest.to_string()
            } else {
                text
            }
        }
        let path_plain = norm(path.to_str()?);
        let root_plain = norm(root.to_str()?);
        let path_lower = path_plain.to_ascii_lowercase();
        let root_lower = root_plain.to_ascii_lowercase();
        let root_trim = root_lower.trim_end_matches('\\');
        let prefix = format!("{root_trim}\\");
        if path_lower == root_trim || !path_lower.starts_with(&prefix) {
            return None;
        }
        let suffix = &path_plain[prefix.len()..];
        let rel = suffix.trim_start_matches('\\');
        if rel.is_empty() {
            return None;
        }
        let rel_path = PathBuf::from(rel);
        if rel_path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir
                    | Component::RootDir
                    | Component::Prefix(_)
                    | Component::CurDir
            )
        }) {
            return None;
        }
        Some(rel_path)
    }
    #[cfg(not(windows))]
    {
        let rel = path.strip_prefix(root).ok()?;
        if rel.as_os_str().is_empty()
            || rel.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir
                        | Component::RootDir
                        | Component::Prefix(_)
                        | Component::CurDir
                )
            })
        {
            return None;
        }
        Some(rel.to_path_buf())
    }
}

/// 相对路径 → 文档规范字符串：按宿主平台处理分隔符；任何非 UTF-8/非法段返回
/// None（绝不 lossy 折叠两个不同文件名）。Unix 下反斜杠是合法文件名字符，原样保留。
fn host_rel_string(rel: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        let text = rel.to_str()?;
        let text = text.replace('\\', "/");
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

fn rel_string_under(root: &Path, full: &Path) -> Option<String> {
    let rel = full.strip_prefix(root).ok()?;
    host_rel_string(rel)
}

fn invalid_relative_doc_path(rel_path: &str) -> bool {
    if rel_path.is_empty() || rel_path.starts_with('/') || rel_path.contains('\0') {
        return true;
    }
    #[cfg(windows)]
    {
        if rel_path.contains('\\') {
            return true;
        }
    }
    false
}

fn file_identity_at(full: &Path) -> String {
    rclaw_store::document::file_object_identity(full)
}

/// 在变更锁内重新校验原始授权路径（逐段不跟随链接）并核对文件对象身份：
/// 防止等待锁期间目录/叶子被替换成链接或同路径的另一对象。
fn revalidate_locked_path(
    root: &Path,
    rel_path: &str,
    expected_identity: &str,
) -> Result<PathBuf, String> {
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("文档所在目录不可用: {e}"))?;
    if root_canon != root {
        return Err("文档所在目录身份已改变，请重新扫描".to_string());
    }
    let parts = checked_rel_segments(rel_path)?;
    let mut full = root.to_path_buf();
    for (index, segment) in parts.iter().enumerate() {
        full.push(segment);
        let meta = std::fs::symlink_metadata(&full).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("文件已删除或移动: {e}")
            } else {
                format!("读取文档失败: {e}")
            }
        })?;
        if is_redirect_meta(&meta) {
            return Err("文档路径包含符号链接或重解析点，已拒绝".to_string());
        }
        if index + 1 < parts.len() {
            if !meta.is_dir() {
                return Err("文档路径不是目录".to_string());
            }
        } else if !meta.is_file() {
            return Err("文档路径不是普通文件".to_string());
        }
    }
    if super::is_state_db_target(root, &full) || super::is_room_state_target(root, &full) {
        return Err("运行时保留文件不在文档范围内".to_string());
    }
    // codex R10 #34：锁内复核同样应用完整路径敏感策略（含根祖先目录）。
    if is_sensitive_doc_path(&full.to_string_lossy()) {
        return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
    }
    if !expected_identity.is_empty() {
        let actual = file_identity_at(&full);
        if actual != expected_identity {
            return Err("文件对象已被替换，已取消操作；请重新扫描后再试".to_string());
        }
    }
    Ok(full)
}

fn open_verified_handle(full: &Path) -> Result<std::fs::File, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(0x0000_0001); // FILE_SHARE_READ：校验期间拒绝其他写者/删除者
        options.custom_flags(0x0020_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(full)
        .map_err(|e| format!("打开文档失败: {e}"))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || is_redirect_meta(&meta) {
        return Err("文档路径不是普通文件".to_string());
    }
    let real = super::handle_path(&file)
        .map(super::normalize_handle_path)
        .ok_or_else(|| "无法核对文档真实路径".to_string())?;
    if !super::same_path_key(&real, full) {
        return Err("文档在打开前被替换，已取消".to_string());
    }
    Ok(file)
}

/// 原子替换保存（CAS 语义）：同目录独占临时文件写满+fsync → 核对原始对象/版本/
/// 目录身份 → 平台原子交换（Linux/Android/macOS）或带备份替换（Windows）→ 复核
/// 换出的旧对象确为用户确认版本、装入的确是本次写入内容；任一不符保留双方版本
/// 并报冲突，绝不自动覆盖或删除可能仍被外部写者持有的旧版本。
pub(super) fn atomic_replace_verified(
    root: &Path,
    rel_path: &str,
    expected_identity: &str,
    expected_version: &str,
    new_bytes: &[u8],
) -> Result<(String, String), String> {
    let full = revalidate_locked_path(root, rel_path, expected_identity)?;
    let parent = full.parent().ok_or_else(|| "文档目录不可用".to_string())?;
    // 先把父目录固定为可信目录句柄，再在其内创建临时文件；创建后核对句柄真实
    // 落点/目录身份通过后才写入用户内容（防检查后父目录被重定向到授权范围外）。
    let trusted_parent = TrustedDir::open_within(root, parent)?;
    let parent_identity = trusted_parent.identity.clone();
    let (tmp_buf, mut file) = create_private_staging(&trusted_parent, "save")?;
    let tmp_path_ref = tmp_buf.as_path();
    let temp_identity = rclaw_store::document::file_object_identity_from_handle(&file);
    if temp_identity.is_empty() {
        return Err("保存临时文件身份核对失败，已取消".to_string());
    }
    let temp_path_identity = file_identity_at(tmp_path_ref);
    if temp_path_identity.is_empty() || temp_path_identity != temp_identity {
        // 身份不符：不删除路径上的任何对象（可能是被替换进来的他方文件）。
        return Err("保存临时文件身份核对失败，已取消".to_string());
    }
    let original_permissions = std::fs::metadata(&full).ok().map(|meta| meta.permissions());
    let cleanup_tmp = |file_handle: Option<std::fs::File>| {
        drop(file_handle);
        // 经独占隔离目录核对身份后删除（codex R8 #1）：不再有独立的
        // stat-then-remove_file 检查窗口；被换入的原件/他方文件不会被删除。
        remove_staging_if_owned(tmp_path_ref, &temp_identity);
    };
    let write_result = file
        .write_all(new_bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("写入保存临时文件失败: {e}"));
    if let Err(error) = write_result {
        cleanup_tmp(Some(file));
        return Err(error);
    }
    if let Some(permissions) = original_permissions {
        if let Err(error) = file.set_permissions(permissions) {
            #[cfg(unix)]
            {
                cleanup_tmp(Some(file));
                return Err(format!("设置保存权限失败: {error}"));
            }
            #[cfg(not(unix))]
            {
                let _ = error;
            }
        }
    }
    let new_version = super::doc_sha256_hex(new_bytes);
    // 原文件二次核对：真实路径/对象身份/内容版本必须仍与用户保存基线一致。
    let verify_original = || -> Result<(), String> {
        let full_now = revalidate_locked_path(root, rel_path, expected_identity)?;
        let handle = open_verified_handle(&full_now)?;
        let handle_identity = rclaw_store::document::file_object_identity_from_handle(&handle);
        if handle_identity.is_empty()
            || (!expected_identity.is_empty() && handle_identity != expected_identity)
        {
            return Err("文件对象已被替换，已取消保存".to_string());
        }
        if hash_regular_handle(&handle)? != expected_version.trim().to_ascii_lowercase() {
            return Err(
                "文档已被其它程序（或 agent）改写，保存被拒绝；请重新打开再编辑".to_string(),
            );
        }
        Ok(())
    };
    if let Err(error) = verify_original() {
        cleanup_tmp(Some(file));
        return Err(error);
    }
    // 临时路径/内容再核对：用同一个已打开的读写句柄核身份与摘要（Windows 上用
    // FILE_SHARE_READ 二次打开会确定性地 sharing violation），再核对路径仍指向它。
    let verify_temp = || -> Result<(), String> {
        let path_identity = file_identity_at(tmp_path_ref);
        if path_identity.is_empty() || path_identity != temp_identity {
            return Err("保存临时文件被替换，已取消保存".to_string());
        }
        let identity = rclaw_store::document::file_object_identity_from_handle(&file);
        if identity.is_empty() || identity != temp_identity {
            return Err("保存临时文件身份核对失败，已取消保存".to_string());
        }
        if hash_regular_handle(&file)? != new_version {
            return Err("保存临时文件内容校验失败，已取消保存".to_string());
        }
        let path_identity_after = file_identity_at(tmp_path_ref);
        if path_identity_after.is_empty() || path_identity_after != temp_identity {
            return Err("保存临时文件在核对期间被替换，已取消保存".to_string());
        }
        Ok(())
    };
    if let Err(error) = verify_temp() {
        cleanup_tmp(Some(file));
        return Err(error);
    }
    trusted_parent.verify()?;
    if rclaw_store::document::directory_object_identity(parent) != parent_identity {
        cleanup_tmp(Some(file));
        return Err("文档目录在保存期间被替换，已取消保存".to_string());
    }
    drop(file);

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        match exchange_paths(tmp_path_ref, &full) {
            Ok(true) => {
                let new_ok = file_identity_at(&full) == temp_identity
                    && hash_regular_path(&full).ok().as_deref() == Some(new_version.as_str());
                let expected_lower = expected_version.trim().to_ascii_lowercase();
                let old_ok = (expected_identity.is_empty()
                    || file_identity_at(tmp_path_ref) == expected_identity)
                    && hash_regular_path(tmp_path_ref).ok().as_deref()
                        == Some(expected_lower.as_str());
                if new_ok && old_ok {
                    // 不 unlink 换出的旧原件：Unix 无法排除外部进程仍持有旧对象的可
                    // 写 fd 并在核对后继续写入；保留隐藏的 .rclaw-save-*.tmp 作为可
                    // 恢复版本，避免把并发写入静默销毁（扫描器忽略点文件）。
                    return Ok((new_version, temp_identity));
                }
                if old_ok && !new_ok {
                    return Err(format!(
                        "保存冲突：目标文件在保存期间被再次修改，本次保存未生效；原始版本完整保留在 {}，当前目标也未被覆盖，请手动核对",
                        tmp_path_ref.display()
                    ));
                }
                if new_ok && !old_ok {
                    return Err(format!(
                        "保存冲突：交换前目标已被其他写者更新，对方版本完整保留在 {}，本次内容在目标路径；请手动核对后再保存",
                        tmp_path_ref.display()
                    ));
                }
                Err(format!(
                    "保存冲突：目标/临时对象身份无法确认，两个版本均保留（{} 与目标路径），请手动核对",
                    tmp_path_ref.display()
                ))
            }
            Ok(false) => {
                // 文件系统不支持原子交换：拒绝保存并让前端把文档保持只读，绝不
                // 退化为会覆盖并发更新或让目标短暂缺失的非原子回退。
                cleanup_tmp(None);
                Err("当前文件系统不支持安全的原子交换保存，已取消保存，原文件未改动".to_string())
            }
            Err(error) => {
                cleanup_tmp(None);
                Err(error)
            }
        }
    }
    #[cfg(windows)]
    {
        let backup = parent.join(format!(
            ".rclaw-save-{}-{}.bak.tmp",
            std::process::id(),
            rclaw_sync::ids::random_hex::<8>()
        ));
        match replace_with_backup(tmp_path_ref, &full, Some(&backup)) {
            Ok(()) => {
                let new_ok = file_identity_at(&full) == temp_identity
                    && hash_regular_path(&full).ok().as_deref() == Some(new_version.as_str());
                let expected_lower = expected_version.trim().to_ascii_lowercase();
                let old_ok = (expected_identity.is_empty()
                    || file_identity_at(&backup) == expected_identity)
                    && hash_regular_path(&backup).ok().as_deref() == Some(expected_lower.as_str());
                if new_ok && old_ok {
                    // 与 Unix 同口径：保留备份文件作为可恢复的旧版本（外部仍可能
                    // 持有旧对象句柄并在核对后写入）。
                    return Ok((new_version, temp_identity));
                }
                if old_ok && !new_ok {
                    return Err(format!(
                        "保存冲突：目标文件在保存期间被再次修改，本次保存未生效；原始版本完整保留在 {}，当前目标未被覆盖，请手动核对",
                        backup.display()
                    ));
                }
                Err(format!(
                    "保存冲突：目标在替换前/后被其他写者更新，双方版本均保留（备份 {} 与当前目标），请手动核对",
                    backup.display()
                ))
            }
            Err(error) => {
                // 不确定 ReplaceFileW 是否已移动对象：保留临时文件与备份，不删任何
                // 可能仍属于他方/旧版本的对象。
                Err(error)
            }
        }
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        windows
    )))]
    {
        cleanup_tmp(None);
        Err("当前平台不支持安全的原子保存，已取消保存，原文件未改动".to_string())
    }
}

/// 句柄绑定的对象删除（codex R7 #2）：删除绑定在「已核对身份的那个对象」上，
/// 不再按路径 check-then-unlink——核对与 unlink 之间同路径被换入他方文件时，
/// 按路径删除会误删他方对象。
/// - Windows：以 DELETE 访问打开（FILE_SHARE_READ 拒并发写者），句柄身份
///   （volume:file_index）与期望一致才置 FileDispositionInfo 删除位；删除随
///   句柄关闭生效，与路径名此后是否再被换入无关。
/// - Unix：固定父目录句柄（O_DIRECTORY|O_NOFOLLOW）后先核对「路径当前指向的
///   目录对象」仍是父目录本体，再在固定句柄上 fstatat 核对 (dev,ino)，一致才
///   unlinkat(父句柄, 名字)。路径在其它目录的挂载/更名不影响删除作用点。
///
/// 返回 false = 无法确立独占所有权（打开失败/身份不符/不可核对）——调用方
/// 必须保留对象，绝不退化为按路径盲删。
#[cfg(windows)]
fn unlink_owned_handle_bound(path: &Path, expected_identity: &str) -> bool {
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn SetFileInformationByHandle(
            handle: *mut core::ffi::c_void,
            class: u32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
    }
    if expected_identity.is_empty() {
        return false;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0x8000_0000 | 0x0001_0000, // GENERIC_READ | DELETE
            0x0000_0001,               // FILE_SHARE_READ：拒绝并发写者/删除者
            std::ptr::null_mut(),
            3,           // OPEN_EXISTING
            0x0020_0000, // FILE_FLAG_OPEN_REPARSE_POINT
            std::ptr::null_mut(),
        )
    };
    if handle == (-1isize) as *mut core::ffi::c_void {
        return false;
    }
    let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(_) => return false,
    };
    if !meta.is_file() || is_redirect_meta(&meta) {
        return false;
    }
    let real = super::handle_path(&file).map(super::normalize_handle_path);
    if !real
        .map(|real| super::same_path_key(&real, path))
        .unwrap_or(false)
    {
        return false;
    }
    let identity = rclaw_store::document::file_object_identity_from_handle(&file);
    if identity != expected_identity {
        return false;
    }
    #[repr(C)]
    struct FileDispositionInfo {
        delete_file: u8,
    }
    let info = FileDispositionInfo { delete_file: 1 };
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as _,
            4, // FileDispositionInfo
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<FileDispositionInfo>() as u32,
        )
    };
    ok != 0
}

/// Unix 独占隔离目录（codex R8 #1）：删除/清理前先把候选对象移入一个由本进程
/// 新建、权限 0700、属主为当前用户、与源同设备的隔离目录；核对只在固定目录 fd
/// 上进行，删除也只在隔离目录 fd 内 unlinkat。这样即便原目录里发生「fstatat
/// 与 unlinkat 之间换入他方文件」的竞态，也只会把换入的对象移进隔离目录并在
/// 身份不符时恢复/保留，绝不会删除他方文件；无法建立独占隔离目录时保留对象。
#[cfg(unix)]
struct OwnedQuarantine {
    anchor: std::fs::File,
    anchor_path: PathBuf,
    anchor_identity: String,
    dir: std::fs::File,
    entry_name: std::ffi::CString,
    dir_name: String,
    dir_identity: String,
}

#[cfg(unix)]
impl OwnedQuarantine {
    /// 隔离失败时保留对象的可报告位置（父目录 + 私有隔离目录 + 固定条目名）。
    fn retained_location(&self) -> PathBuf {
        self.anchor_path.join(&self.dir_name).join("item")
    }

    /// 原父目录路径仍是创建隔离目录时固定的同一目录对象：路径被替换/移走时
    /// 恢复原路径无意义，宁可保留隔离对象并返回位置（codex R10 #8）。
    fn anchor_still_at_path(&self) -> bool {
        rclaw_store::document::directory_object_identity(&self.anchor_path) == self.anchor_identity
    }

    fn cleanup_dir(&self) {
        use std::os::unix::io::AsRawFd as _;
        // 只删除仍是我们创建（按锚点 fd 重新核对目录身份）且已空的隔离目录；
        // 非空/身份变化时保留现场。
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let matches = unsafe {
            libc::fstatat(
                self.anchor.as_raw_fd(),
                self.entry_name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
            && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR
            && format!("{}:{}", st.st_dev, st.st_ino) == self.dir_identity;
        if matches {
            let _ = unsafe {
                libc::unlinkat(
                    self.anchor.as_raw_fd(),
                    self.entry_name.as_ptr(),
                    libc::AT_REMOVEDIR,
                )
            };
        }
    }
}

#[cfg(unix)]
unsafe fn unix_errno_location() -> *mut libc::c_int {
    #[cfg(target_os = "android")]
    {
        // codex R10 #1：NDK 29 aarch64 libc.so 只导出 `__errno@@LIBC`（无
        // `__errno_location`）；libc crate 的 android 模块提供 `libc::__errno()`。
        libc::__errno()
    }
    #[cfg(target_os = "linux")]
    {
        libc::__errno_location()
    }
    #[cfg(target_os = "macos")]
    {
        libc::__error()
    }
    #[cfg(all(
        unix,
        not(any(target_os = "linux", target_os = "android", target_os = "macos"))
    ))]
    {
        std::ptr::null_mut()
    }
}

/// fd 相对枚举目录项（不含 . / ..）：用于 openat 后校验隔离目录确实为空、
/// 移动后校验目录内只有本次移入的 item（codex R9 #1）。
///
/// codex R10 #7：`dup` 共享底层目录偏移（初始空目录检查会把它推进到 EOF），
/// 因此每次枚举必须打开独立的目录描述（`openat(fd, ".")` 新建 open file
/// description，偏移从 0 开始），否则后续枚举会漏掉新移入的条目。
#[cfg(unix)]
fn unix_dir_entries(fd: libc::c_int) -> Result<Vec<Vec<u8>>, std::io::Error> {
    use std::ffi::CStr;
    unsafe {
        let scan_fd = libc::openat(
            fd,
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        );
        if scan_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let dirp = libc::fdopendir(scan_fd);
        if dirp.is_null() {
            let error = std::io::Error::last_os_error();
            libc::close(scan_fd);
            return Err(error);
        }
        let errno = unix_errno_location();
        let mut entries = Vec::new();
        let result = loop {
            if !errno.is_null() {
                *errno = 0;
            }
            let entry = libc::readdir(dirp);
            if entry.is_null() {
                if !errno.is_null() && *errno != 0 {
                    break Err(std::io::Error::last_os_error());
                }
                break Ok(());
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            entries.push(name.to_vec());
        };
        libc::closedir(dirp);
        result.map(|()| entries)
    }
}

#[cfg(unix)]
fn unix_remove_owned_dir_if_matching(
    anchor_raw: libc::c_int,
    c_name: &std::ffi::CStr,
    dir_identity: &str,
) {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let matches = unsafe {
        libc::fstatat(
            anchor_raw,
            c_name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
        && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR
        && format!("{}:{}", st.st_dev, st.st_ino) == dir_identity;
    if matches {
        // AT_REMOVEDIR 只在目录仍为空时成功；非空时保留现场。
        let _ = unsafe { libc::unlinkat(anchor_raw, c_name.as_ptr(), libc::AT_REMOVEDIR) };
    }
}

/// 同一文件系统内两个已固定目录 fd 之间的原子 no-replace 移动（codex R9 #1）：
/// Linux 用 renameat2(RENAME_NOREPLACE)、Android 经 dlsym 解析 bionic 导出的
/// renameat2、macOS 用 renameatx_np(RENAME_EXCL)。平台/文件系统不支持时返回
/// Unsupported，由调用方 fail-closed 保留原对象，绝不退化为会覆盖目标的 renameat。
#[cfg(unix)]
fn rename_at_noreplace(
    from_fd: libc::c_int,
    from: &std::ffi::CStr,
    to_fd: libc::c_int,
    to: &std::ffi::CStr,
) -> Result<(), std::io::Error> {
    #[cfg(target_os = "linux")]
    {
        const RENAME_NOREPLACE: libc::c_uint = 1;
        let rc = unsafe {
            libc::renameat2(from_fd, from.as_ptr(), to_fd, to.as_ptr(), RENAME_NOREPLACE)
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(target_os = "android")]
    {
        type RenameAt2Fn = unsafe extern "C" fn(
            libc::c_int,
            *const libc::c_char,
            libc::c_int,
            *const libc::c_char,
            libc::c_uint,
        ) -> libc::c_int;
        let symbol = b"renameat2\0";
        let ptr =
            unsafe { libc::dlsym(std::ptr::null_mut(), symbol.as_ptr() as *const libc::c_char) };
        if ptr.is_null() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "当前系统不支持 renameat2(RENAME_NOREPLACE)",
            ));
        }
        const RENAME_NOREPLACE: libc::c_uint = 1;
        let renameat2: RenameAt2Fn = unsafe { std::mem::transmute(ptr) };
        let rc = unsafe { renameat2(from_fd, from.as_ptr(), to_fd, to.as_ptr(), RENAME_NOREPLACE) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn renameatx_np(
                oldfd: libc::c_int,
                old: *const libc::c_char,
                newfd: libc::c_int,
                new: *const libc::c_char,
                flags: libc::c_uint,
            ) -> libc::c_int;
        }
        const RENAME_EXCL: libc::c_uint = 0x0000_0004;
        let rc = unsafe { renameatx_np(from_fd, from.as_ptr(), to_fd, to.as_ptr(), RENAME_EXCL) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(all(
        unix,
        not(any(target_os = "linux", target_os = "android", target_os = "macos"))
    ))]
    {
        let _ = (from_fd, from, to_fd, to);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "当前平台不支持原子 no-replace 移动",
        ))
    }
}

/// 原子 no-replace 原语是否属于「平台/文件系统不支持」类错误（vs 真实冲突
/// EEXIST/EXDEV）；只有前者允许恢复路径用 linkat 退化（创建链接本身原子且
/// no-replace，不覆盖目标）。移动进隔离目录已不再使用 linkat 退化（codex R10
/// #2：源目录可变，linkat 后按名 unlinkat 可能删掉被换入的另一对象）。
#[cfg(unix)]
fn is_noreplace_unsupported(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
    ) || error.kind() == std::io::ErrorKind::Unsupported
}

/// 路径级原子 no-replace 移动：先固定源/目标父目录 fd（O_DIRECTORY|O_NOFOLLOW），
/// 在固定目录 fd 之间调用 rename_at_noreplace，绝不退化为会覆盖目标的 rename。
/// 原语不可用时返回 Unsupported 由调用方 fail-closed。
#[cfg(unix)]
fn rename_path_noreplace(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    fn open_parent(path: &Path) -> Result<(std::fs::File, CString), std::io::Error> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = path.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径缺少文件名")
        })?;
        let c_name = CString::new(name.as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "文件名包含 NUL"))?;
        let c_parent = CString::new(parent.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "父目录包含 NUL"))?;
        let fd = unsafe {
            libc::open(
                c_parent.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((unsafe { std::fs::File::from_raw_fd(fd) }, c_name))
    }
    let (from_parent, from_name) = open_parent(from)?;
    let (to_parent, to_name) = open_parent(to)?;
    rename_at_noreplace(
        from_parent.as_raw_fd(),
        &from_name,
        to_parent.as_raw_fd(),
        &to_name,
    )
}

#[cfg(unix)]
fn create_owned_quarantine(anchor: &Path) -> Result<OwnedQuarantine, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    let c_anchor =
        CString::new(anchor.as_os_str().as_bytes()).map_err(|_| "目标目录路径非法".to_string())?;
    let anchor_fd = unsafe {
        libc::open(
            c_anchor.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if anchor_fd < 0 {
        return Err("无法固定目标目录".to_string());
    }
    let anchor_file = unsafe { std::fs::File::from_raw_fd(anchor_fd) };
    let anchor_meta = anchor_file
        .metadata()
        .map_err(|_| "无法核对目标目录".to_string())?;
    if !anchor_meta.is_dir() {
        return Err("目标目录不是目录".to_string());
    }
    let anchor_raw = anchor_file.as_raw_fd();
    let anchor_identity = format!("{}:{}", anchor_meta.dev(), anchor_meta.ino());
    for _ in 0..8 {
        let name = format!(
            ".rclaw-quarantine-{}-{}.tmp",
            std::process::id(),
            rclaw_sync::ids::random_hex::<8>()
        );
        let c_name = match CString::new(name.clone()) {
            Ok(value) => value,
            Err(_) => continue,
        };
        // 相对已固定父目录 fd 独占创建 0700 目录（mkdirat 原子且不跟随链接），
        // 因此隔离目录对象本身不会被父目录路径替换/重定向带偏。
        if unsafe { libc::mkdirat(anchor_raw, c_name.as_ptr(), 0o700) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err("无法创建独占隔离目录".to_string());
        }
        let qfd = unsafe {
            libc::openat(
                anchor_raw,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if qfd < 0 {
            let _ = unsafe { libc::unlinkat(anchor_raw, c_name.as_ptr(), libc::AT_REMOVEDIR) };
            return Err("无法打开隔离目录".to_string());
        }
        let qdir = unsafe { std::fs::File::from_raw_fd(qfd) };
        let q_meta = match qdir.metadata() {
            Ok(meta) => meta,
            Err(_) => {
                let _ = unsafe { libc::unlinkat(anchor_raw, c_name.as_ptr(), libc::AT_REMOVEDIR) };
                return Err("无法核对隔离目录".to_string());
            }
        };
        // 独占性核对：真实目录、与锚点同设备（rename 原子）、属主为当前用户、
        // 组成员/其他用户无任何权限位；任一条件不满足一律保留对象。
        let clean = q_meta.is_dir()
            && q_meta.dev() == anchor_meta.dev()
            && q_meta.uid() == unsafe { libc::geteuid() }
            && (q_meta.mode() & 0o077) == 0;
        if !clean {
            let dir_identity = format!("{}:{}", q_meta.dev(), q_meta.ino());
            unix_remove_owned_dir_if_matching(anchor_raw, &c_name, &dir_identity);
            return Err("无法确立隔离目录独占所有权".to_string());
        }
        // codex R9 #1：mkdirat 与 openat 之间父目录写者可把名字换成另一个同属主
        // 0700 目录。openat 后在 fd 上枚举，必须完全为空（无任何意外条目），
        // 否则无法确立排他性，fail-closed 放弃隔离并保留原文件。
        match unix_dir_entries(qfd) {
            Ok(entries) if entries.is_empty() => {}
            _ => {
                let dir_identity = format!("{}:{}", q_meta.dev(), q_meta.ino());
                unix_remove_owned_dir_if_matching(anchor_raw, &c_name, &dir_identity);
                return Err("隔离目录非空或无法核对内容，已放弃隔离".to_string());
            }
        }
        let dir_identity = format!("{}:{}", q_meta.dev(), q_meta.ino());
        return Ok(OwnedQuarantine {
            anchor: anchor_file,
            anchor_path: anchor.to_path_buf(),
            anchor_identity,
            dir: qdir,
            entry_name: c_name,
            dir_name: name,
            dir_identity,
        });
    }
    Err("无法生成唯一隔离目录".to_string())
}

/// 把隔离目录中的对象按 no-replace 语义恢复回固定父目录 fd（codex R10 #8）：
/// 优先 renameat2/renameatx_np 的 no-replace 移动；原语不受支持时退化为 linkat
/// （创建硬链接本身原子且不覆盖目标）+ 移除隔离条目；目标已存在或目录被替换
/// 等任何失败都保留隔离对象，绝不覆盖原路径新对象。
#[cfg(unix)]
fn restore_quarantined_from_fds(
    qfd: libc::c_int,
    anchor_fd: libc::c_int,
    q_name: &std::ffi::CStr,
    c_name: &std::ffi::CStr,
) -> Result<(), String> {
    match rename_at_noreplace(qfd, q_name, anchor_fd, c_name) {
        Ok(()) => return Ok(()),
        Err(error) if is_noreplace_unsupported(&error) => {}
        Err(error) => {
            return Err(format!("原路径已存在新对象或恢复被拒: {error}"));
        }
    }
    if unsafe { libc::linkat(qfd, q_name.as_ptr(), anchor_fd, c_name.as_ptr(), 0) } != 0 {
        return Err(format!(
            "恢复原路径失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::unlinkat(qfd, q_name.as_ptr(), 0) } != 0 {
        return Err(format!(
            "原路径已恢复，但隔离条目未能移除: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// 隔离核对失败时统一处理：按 no-replace 恢复原路径（原目录路径已被替换时不
/// 恢复）；恢复失败则在错误信息中附带对象保留位置（codex R10 #8）。
#[cfg(unix)]
fn quarantine_failure_message(
    quarantine: &OwnedQuarantine,
    qfd: libc::c_int,
    anchor_fd: libc::c_int,
    q_name: &std::ffi::CStr,
    c_name: &std::ffi::CStr,
    reason: String,
) -> String {
    let restore = if quarantine.anchor_still_at_path() {
        restore_quarantined_from_fds(qfd, anchor_fd, q_name, c_name)
    } else {
        Err("原目录路径已被替换，未向原路径恢复".to_string())
    };
    quarantine.cleanup_dir();
    match restore {
        Ok(()) => format!("{reason}，已恢复原对象"),
        Err(error) => format!(
            "{reason}；恢复原路径失败（{error}），对象保留在 {}",
            quarantine.retained_location().display()
        ),
    }
}

/// 经独占隔离目录核对并删除 Unix 对象（codex R8 #1 / R9 #1 / R10 #2/#8）。
///
/// 流程：固定父目录 fd → 新建 0700 私有隔离目录并固定其 fd（openat 后按 fd
/// 枚举校验目录为空，非空即排他性被破坏）→ 原子 no-replace 移动把原路径条目
/// 移入隔离目录（renameat2(RENAME_NOREPLACE) 等；不支持时 fail-closed，绝不再
/// 用 linkat+unlinkat 退化——源目录可变时按名 unlinkat 可能删掉被换入的他方
/// 对象）→ 枚举校验目录内只有本次移入的 item → `fstatat` 核对普通文件身份 →
/// 可选经 `openat(O_NOFOLLOW)` 复核 SHA-256 版本 → `unlinkat(隔离目录 fd)`。
/// 身份/版本不符或任一步骤失败时按原子 no-replace 恢复原路径；恢复失败时对象
/// 保留在隔离目录并在错误中返回其位置。无法确立排他性时一律 fail-closed。
#[cfg(unix)]
fn quarantine_delete_verified(
    path: &Path,
    expected_identity: &str,
    expected_version: Option<&str>,
) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    if expected_identity.is_empty() {
        return Err("缺少对象身份，已保留对象".to_string());
    }
    let Some(parent) = path.parent() else {
        return Err("目标目录不可用".to_string());
    };
    let Some(name) = path.file_name() else {
        return Err("目标文件名不可用".to_string());
    };
    let c_name = CString::new(name.as_bytes()).map_err(|_| "目标文件名非法".to_string())?;
    let quarantine = create_owned_quarantine(parent)?;
    let anchor_fd = quarantine.anchor.as_raw_fd();
    let qfd = quarantine.dir.as_raw_fd();
    let q_name = c"item";
    // codex R10 #2：只用原子 no-replace 移动；原语不可用时保留原文件、放弃删除。
    rename_at_noreplace(anchor_fd, &c_name, qfd, q_name).map_err(|error| {
        quarantine.cleanup_dir();
        if is_noreplace_unsupported(&error) {
            format!("当前文件系统不支持原子 no-replace 隔离，已保留原对象: {error}")
        } else {
            format!("隔离待删除对象失败（no-replace），已保留原对象: {error}")
        }
    })?;
    match unix_dir_entries(qfd) {
        Ok(entries) if entries.len() == 1 && entries[0].as_slice() == b"item" => {}
        _ => {
            return Err(quarantine_failure_message(
                &quarantine,
                qfd,
                anchor_fd,
                q_name,
                &c_name,
                "隔离目录出现意外条目，已取消删除".to_string(),
            ));
        }
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(qfd, q_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        let error = std::io::Error::last_os_error();
        return Err(quarantine_failure_message(
            &quarantine,
            qfd,
            anchor_fd,
            q_name,
            &c_name,
            format!("核对隔离对象失败: {error}"),
        ));
    }
    let identity = format!("{}:{}", st.st_dev, st.st_ino);
    if st.st_mode & libc::S_IFMT != libc::S_IFREG || identity != expected_identity {
        return Err(quarantine_failure_message(
            &quarantine,
            qfd,
            anchor_fd,
            q_name,
            &c_name,
            "目标对象身份与核对值不符，已保留且未删除".to_string(),
        ));
    }
    if let Some(expected_version) = expected_version {
        let wanted = expected_version.trim().to_ascii_lowercase();
        let ofd = unsafe {
            libc::openat(
                qfd,
                q_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if ofd < 0 {
            return Err(quarantine_failure_message(
                &quarantine,
                qfd,
                anchor_fd,
                q_name,
                &c_name,
                "无法打开隔离对象核对版本，已保留对象".to_string(),
            ));
        }
        let q_file = unsafe { std::fs::File::from_raw_fd(ofd) };
        let version_ok = match q_file.metadata() {
            Ok(meta) => {
                let q_identity = format!("{}:{}", meta.dev(), meta.ino());
                q_identity == identity
                    && hash_regular_handle(&q_file)
                        .map(|hash| hash == wanted)
                        .unwrap_or(false)
            }
            Err(_) => false,
        };
        drop(q_file);
        if !version_ok {
            return Err(quarantine_failure_message(
                &quarantine,
                qfd,
                anchor_fd,
                q_name,
                &c_name,
                "目标对象在核对期间被修改或替换，已取消删除并保留对象".to_string(),
            ));
        }
    }
    if unsafe { libc::unlinkat(qfd, q_name.as_ptr(), 0) } != 0 {
        let error = std::io::Error::last_os_error();
        return Err(quarantine_failure_message(
            &quarantine,
            qfd,
            anchor_fd,
            q_name,
            &c_name,
            format!("删除隔离对象失败: {error}"),
        ));
    }
    quarantine.cleanup_dir();
    Ok(())
}

#[cfg(unix)]
fn unlink_owned_handle_bound(path: &Path, expected_identity: &str) -> bool {
    match quarantine_delete_verified(path, expected_identity, None) {
        Ok(()) => true,
        Err(error) => {
            // codex R10 #8：失败时保留位置已包含在 error 中（恢复失败会给出隔离
            // 目录位置），至少记入日志，避免对象滞留得无声无息。
            tracing::warn!("占位对象删除失败（已保留对象）: {error}");
            false
        }
    }
}

/// 其它平台：永远无法确立独占所有权（调用方一律保留对象）。
#[cfg(not(any(unix, windows)))]
fn unlink_owned_handle_bound(_path: &Path, _expected_identity: &str) -> bool {
    false
}

/// 探测临时文件的身份隔离清理（codex R7 #2 / R10 #6）：直接用独占隔离目录
/// 协议（no-replace 移入私有 0700 目录 → 核对身份 → unlinkat），不再在可变
/// 目录里做可覆盖 rename 与先查后 rename 的恢复；身份不符或无法核对时按
/// no-replace 恢复原路径或保留隔离对象。
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn cleanup_probe_owned(_probe_dir: &Path, path: &Path, expected_identity: &str) {
    if expected_identity.is_empty() || file_identity_at(path) != expected_identity {
        return;
    }
    if let Err(error) = quarantine_delete_verified(path, expected_identity, None) {
        tracing::warn!("清理原子保存探测文件失败（已保留对象）: {error}");
    }
}

/// 探测路径身份不可得时，也不能按路径盲删：用原子 no-replace 移动移到随机
/// 隐藏隔离名保留对象（不覆盖已存在的同名条目，codex R10 #6）。
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn quarantine_probe_unverified(probe_dir: &Path, path: &Path) {
    for _ in 0..8 {
        let orphan = probe_dir.join(format!(
            ".rclaw-probe-orphan-{}.tmp",
            rclaw_sync::ids::random_hex::<8>()
        ));
        match rename_path_noreplace(path, &orphan) {
            Ok(()) => return,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                tracing::warn!("隔离未核验探测文件失败（已保留原路径）: {error}");
                return;
            }
        }
    }
}

/// 当前平台/文件系统是否具备安全的原子交换替换能力。Android 通过 dlsym 解析
/// bionic 导出的 `renameat2`（API 30+；不调用 raw syscall，避免 seccomp SIGSYS）；
/// 不支持交换的文件系统由上层把文档置为只读，绝不以非原子回退覆盖保存。
pub(super) fn platform_atomic_save_supported(probe_dir: &Path) -> bool {
    #[cfg(windows)]
    {
        let _ = probe_dir;
        true
    }
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        let probe_dir = if probe_dir.is_dir() {
            probe_dir.to_path_buf()
        } else {
            return false;
        };
        let nonce = rclaw_sync::ids::random_hex::<8>();
        let a = probe_dir.join(format!(".rclaw-atomic-probe-{nonce}.a"));
        let b = probe_dir.join(format!(".rclaw-atomic-probe-{nonce}.b"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let Ok(mut fa) = options.open(&a) else {
            return false;
        };
        let ida = rclaw_store::document::file_object_identity_from_handle(&fa);
        let wrote_a = fa.write_all(b"a").is_ok();
        drop(fa);
        if ida.is_empty() {
            quarantine_probe_unverified(&probe_dir, &a);
            return false;
        }
        let Ok(mut fb) = options.open(&b) else {
            cleanup_probe_owned(&probe_dir, &a, &ida);
            return false;
        };
        let idb = rclaw_store::document::file_object_identity_from_handle(&fb);
        let wrote_b = fb.write_all(b"b").is_ok();
        drop(fb);
        let swapped =
            wrote_a && wrote_b && !idb.is_empty() && matches!(exchange_paths(&a, &b), Ok(true));
        let ok = swapped && file_identity_at(&a) == idb && file_identity_at(&b) == ida;
        // 交换成功时 a/b 身份互换；失败时保持原身份。只清理仍属于本轮创建的
        // 两个探测对象（隔离-复核后再删），绝不按路径盲删被换入的他方对象。
        let a_id = file_identity_at(&a);
        if a_id == ida {
            cleanup_probe_owned(&probe_dir, &a, &ida);
        } else if !idb.is_empty() && a_id == idb {
            cleanup_probe_owned(&probe_dir, &a, &idb);
        }
        let b_id = file_identity_at(&b);
        if !ida.is_empty() && b_id == ida {
            cleanup_probe_owned(&probe_dir, &b, &ida);
        } else if b_id == idb {
            cleanup_probe_owned(&probe_dir, &b, &idb);
        }
        ok
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        windows
    )))]
    {
        let _ = probe_dir;
        false
    }
}

/// 在授权根内逐段创建目录（不跟随重解析点）。
fn ensure_dir_no_redirect(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let root_canon = root
        .canonicalize()
        .map_err(|e| format!("授权根不可用: {e}"))?;
    if root_canon != root {
        return Err("授权根身份已改变".to_string());
    }
    let parts = checked_rel_segments(rel)?;
    let mut cur = root.to_path_buf();
    for segment in parts {
        cur.push(segment);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_redirect_meta(&meta) || !meta.is_dir() {
                    return Err("目标目录包含符号链接/重解析点或不是目录".to_string());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur).map_err(|e| format!("创建目录失败: {e}"))?;
                let meta =
                    std::fs::symlink_metadata(&cur).map_err(|e| format!("核对目录失败: {e}"))?;
                if is_redirect_meta(&meta) || !meta.is_dir() {
                    return Err("目标目录身份异常".to_string());
                }
            }
            Err(error) => return Err(format!("读取目录失败: {error}")),
        }
    }
    Ok(cur)
}

/// 可信目录句柄语义：创建前/后核对目录对象身份，打开目标后核对句柄真实路径
/// 仍直接位于该目录（防目录在检查与创建之间被替换）。
struct TrustedDir {
    path: PathBuf,
    identity: String,
}

impl TrustedDir {
    #[cfg(not(target_os = "android"))]
    fn open(dir: &Path) -> Result<Self, String> {
        let canon = dir
            .canonicalize()
            .map_err(|e| format!("目标目录不可用: {e}"))?;
        let identity = rclaw_store::document::directory_object_identity(&canon);
        if identity.is_empty() {
            return Err("无法核对目标目录身份".to_string());
        }
        Ok(Self {
            path: canon,
            identity,
        })
    }

    /// 在授权工作区根内打开目标目录：规范化结果必须仍在根内且无重解析点，
    /// 防止检查后到创建前目录被替换成指向根外的链接/重定向。
    fn open_within(root: &Path, dir: &Path) -> Result<Self, String> {
        let root_canon = root
            .canonicalize()
            .map_err(|e| format!("授权根不可用: {e}"))?;
        if root_canon != root {
            return Err("授权根身份已改变".to_string());
        }
        let canon = dir
            .canonicalize()
            .map_err(|e| format!("目标目录不可用: {e}"))?;
        if !canon.starts_with(&root_canon) || path_has_redirect(&root_canon, &canon) {
            return Err("目标目录越出授权工作区或包含重定向".to_string());
        }
        let identity = rclaw_store::document::directory_object_identity(&canon);
        if identity.is_empty() {
            return Err("无法核对目标目录身份".to_string());
        }
        Ok(Self {
            path: canon,
            identity,
        })
    }

    fn verify(&self) -> Result<(), String> {
        let canon = self
            .path
            .canonicalize()
            .map_err(|e| format!("目标目录不可用: {e}"))?;
        if canon != self.path
            || rclaw_store::document::directory_object_identity(&self.path) != self.identity
        {
            return Err("目标目录在操作期间被替换，已取消".to_string());
        }
        Ok(())
    }

    fn create_unique(&self, base_name: &str) -> Result<(PathBuf, std::fs::File), String> {
        if base_name.is_empty() || base_name == "." || base_name == ".." || base_name.contains('/')
        {
            return Err("目标文件名非法".to_string());
        }
        #[cfg(windows)]
        if base_name.contains('\\') || base_name.contains(':') {
            return Err("目标文件名非法".to_string());
        }
        if base_name.contains('\0') {
            return Err("目标文件名非法".to_string());
        }
        let (stem, ext) = match base_name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
            _ => (base_name.to_string(), String::new()),
        };
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        for index in 0..2008 {
            let name = if index == 0 {
                base_name.to_string()
            } else if index < 2000 {
                format!("{stem} ({index}){ext}")
            } else {
                // 名字用尽兜底：随机名仍独占创建并走同一落点/目录身份校验。
                format!("{stem}-{}{ext}", rclaw_sync::ids::random_hex::<8>())
            };
            self.verify()?;
            let candidate = self.path.join(&name);
            match options.open(&candidate) {
                Ok(file) => {
                    let meta = file.metadata().map_err(|e| e.to_string())?;
                    if !meta.is_file() || is_redirect_meta(&meta) {
                        return Err("创建的目标不是普通文件".to_string());
                    }
                    let real = super::handle_path(&file).map(super::normalize_handle_path);
                    let parent_ok = real
                        .as_deref()
                        .and_then(|real| real.parent())
                        .is_some_and(|parent| super::same_path_key(parent, &self.path));
                    if !parent_ok || self.verify().is_err() {
                        return Err("目标文件创建位置被重定向，已取消".to_string());
                    }
                    return Ok((candidate, file));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("创建目标文件失败: {error}")),
            }
        }
        Err("创建目标文件失败：可用名称已耗尽".to_string())
    }
}

fn create_private_staging(
    trusted: &TrustedDir,
    label: &str,
) -> Result<(PathBuf, std::fs::File), String> {
    let name = format!(
        ".rclaw-{label}-{}-{}.tmp",
        std::process::id(),
        rclaw_sync::ids::random_hex::<8>()
    );
    trusted.create_unique(&name)
}

/// 仅在路径仍指向本次创建的同一对象时清理暂存文件（codex R7 #2：句柄绑定删除，
/// 核对与删除之间被换入他方文件不会误删）；身份不符/无法核对/无法确立独占
/// 所有权时保留，绝不删除他方替换进来的文件。
fn remove_staging_if_owned(path: &Path, expected_identity: &str) {
    if !expected_identity.is_empty() && file_identity_at(path) == expected_identity {
        unlink_owned_handle_bound(path, expected_identity);
    }
}

/// 发布已核验的私有暂存文件到可见名（不覆盖）：硬链接发布后打开同一目标核对象
/// 身份与内容摘要，不符只报错、绝不删除可能属于他方的目标或暂存文件。
fn publish_private_file(
    trusted: &TrustedDir,
    temp: &Path,
    expected_identity: &str,
    expected_digest: &str,
    base_name: &str,
) -> Result<(PathBuf, String), String> {
    if base_name.is_empty() || base_name == "." || base_name == ".." || base_name.contains('/') {
        return Err("目标文件名非法".to_string());
    }
    #[cfg(windows)]
    if base_name.contains('\\') || base_name.contains(':') {
        return Err("目标文件名非法".to_string());
    }
    if base_name.contains('\0') {
        return Err("目标文件名非法".to_string());
    }
    let wanted = expected_digest.trim().to_ascii_lowercase();
    if expected_identity.is_empty() || wanted.is_empty() {
        return Err("暂存文件身份或摘要不可用".to_string());
    }
    if file_identity_at(temp) != expected_identity {
        return Err("暂存文件身份已变化，已取消发布".to_string());
    }
    let (stem, ext) = match base_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
        _ => (base_name.to_string(), String::new()),
    };
    for index in 0..2000 {
        let name = if index == 0 {
            base_name.to_string()
        } else {
            format!("{stem} ({index}){ext}")
        };
        trusted.verify()?;
        let candidate = trusted.path.join(&name);
        match std::fs::hard_link(temp, &candidate) {
            Ok(()) => {
                trusted.verify()?;
                let handle = open_verified_handle(&candidate)?;
                let actual_identity =
                    rclaw_store::document::file_object_identity_from_handle(&handle);
                let actual_digest = hash_regular_handle(&handle)?;
                if actual_identity != expected_identity || actual_digest != wanted {
                    // 身份/内容校验失败：不 unlink 目标（可能是替换进来的他方对象）。
                    return Err("发布文件身份或内容校验失败".to_string());
                }
                return Ok((candidate, actual_identity));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("发布文件失败: {error}")),
        }
    }
    Err("发布文件失败：同名文件过多".to_string())
}

fn hash_regular_path(path: &Path) -> Result<String, String> {
    let file = open_verified_handle(path)?;
    hash_regular_handle(&file)
}

#[cfg(target_os = "linux")]
fn exchange_paths(a: &Path, b: &Path) -> Result<bool, String> {
    use std::os::unix::ffi::OsStrExt as _;
    let ca = std::ffi::CString::new(a.as_os_str().as_bytes())
        .map_err(|_| "临时路径包含 NUL".to_string())?;
    let cb = std::ffi::CString::new(b.as_os_str().as_bytes())
        .map_err(|_| "目标路径包含 NUL".to_string())?;
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            ca.as_ptr(),
            libc::AT_FDCWD,
            cb.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
    ) {
        return Ok(false);
    }
    Err(format!("原子替换文档失败: {error}"))
}

#[cfg(target_os = "android")]
fn exchange_paths(a: &Path, b: &Path) -> Result<bool, String> {
    use std::os::unix::ffi::OsStrExt as _;
    // Android：不调用 raw SYS_renameat2 syscall（旧 API bionic 无符号且部分设备
    // seccomp 可能以 SIGSYS 终止进程）；通过 dlsym 解析 bionic 导出的 renameat2
    // 符号（API 30+），不存在则返回不支持，由上层将编辑态置为只读。
    type RenameAt2Fn = unsafe extern "C" fn(
        libc::c_int,
        *const libc::c_char,
        libc::c_int,
        *const libc::c_char,
        libc::c_uint,
    ) -> libc::c_int;
    let symbol = b"renameat2\0";
    let ptr = unsafe { libc::dlsym(std::ptr::null_mut(), symbol.as_ptr() as *const libc::c_char) };
    if ptr.is_null() {
        return Ok(false);
    }
    let ca = std::ffi::CString::new(a.as_os_str().as_bytes())
        .map_err(|_| "临时路径包含 NUL".to_string())?;
    let cb = std::ffi::CString::new(b.as_os_str().as_bytes())
        .map_err(|_| "目标路径包含 NUL".to_string())?;
    let renameat2: RenameAt2Fn = unsafe { std::mem::transmute(ptr) };
    let rc = unsafe {
        renameat2(
            libc::AT_FDCWD,
            ca.as_ptr(),
            libc::AT_FDCWD,
            cb.as_ptr(),
            libc::RENAME_EXCHANGE as libc::c_uint,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
    ) {
        return Ok(false);
    }
    Err(format!("原子替换文档失败: {error}"))
}

#[cfg(target_os = "macos")]
fn exchange_paths(a: &Path, b: &Path) -> Result<bool, String> {
    use std::os::unix::ffi::OsStrExt as _;
    extern "C" {
        fn renamex_np(
            from: *const core::ffi::c_char,
            to: *const core::ffi::c_char,
            flags: u32,
        ) -> core::ffi::c_int;
    }
    const RENAME_SWAP: u32 = 0x0000_0002;
    let ca = std::ffi::CString::new(a.as_os_str().as_bytes())
        .map_err(|_| "临时路径包含 NUL".to_string())?;
    let cb = std::ffi::CString::new(b.as_os_str().as_bytes())
        .map_err(|_| "目标路径包含 NUL".to_string())?;
    let rc = unsafe { renamex_np(ca.as_ptr(), cb.as_ptr(), RENAME_SWAP) };
    if rc == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::ENOTSUP)
    ) {
        return Ok(false);
    }
    Err(format!("原子替换文档失败: {error}"))
}

#[cfg(windows)]
fn replace_with_backup(
    replacement: &Path,
    target: &Path,
    backup: Option<&Path>,
) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt as _;
    extern "system" {
        fn ReplaceFileW(
            replaced: *const u16,
            replacement: *const u16,
            backup: *const u16,
            flags: u32,
            exclude: *mut core::ffi::c_void,
            reserved: *mut core::ffi::c_void,
        ) -> i32;
    }
    let wide = |path: &Path| -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let replaced_wide = wide(target);
    let replacement_wide = wide(replacement);
    let backup_wide = backup.map(wide);
    let ok = unsafe {
        ReplaceFileW(
            replaced_wide.as_ptr(),
            replacement_wide.as_ptr(),
            backup_wide
                .as_ref()
                .map(|value| value.as_ptr())
                .unwrap_or(std::ptr::null()),
            0x0000_0001,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(format!("替换文档失败: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

fn origin_label(
    origin: Option<&DocumentOriginView>,
    session: Option<&rclaw_store::SessionStore>,
) -> String {
    let Some(origin) = origin else {
        return "来源未知".to_string();
    };
    if origin.chat_id.is_empty() && origin.task_id.as_deref().unwrap_or("").is_empty() {
        return "无关联会话".to_string();
    }
    if origin.session_exists {
        if let Some(title) = origin
            .session_title
            .clone()
            .filter(|title| !title.trim().is_empty())
        {
            return title;
        }
        if let Some(session) = session {
            let derived = session.session_first_user_title(&origin.channel, &origin.chat_id);
            if !derived.trim().is_empty() {
                return derived;
            }
        }
        "未命名会话".to_string()
    } else {
        "来源未知".to_string()
    }
}

fn origin_dto(
    origin: &DocumentOriginView,
    session: Option<&rclaw_store::SessionStore>,
) -> DocumentOriginDto {
    DocumentOriginDto {
        origin_type: origin.origin_type.clone(),
        channel: origin.channel.clone(),
        chat_id: origin.chat_id.clone(),
        record_id: origin.record_id,
        message_id: origin.message_id,
        task_id: origin.task_id.clone(),
        primary: origin.primary,
        session_title: origin.session_title.clone(),
        session_archived: origin.session_archived,
        session_exists: origin.session_exists,
        label: origin_label(Some(origin), session),
    }
}

fn primary_origin(origins: &[DocumentOriginView]) -> Option<&DocumentOriginView> {
    origins
        .iter()
        .find(|origin| origin.primary)
        .or_else(|| origins.first())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DocumentOriginDto {
    pub origin_type: String,
    pub channel: String,
    pub chat_id: String,
    pub record_id: Option<i64>,
    pub message_id: Option<i64>,
    pub task_id: Option<String>,
    pub primary: bool,
    pub session_title: Option<String>,
    pub session_archived: bool,
    pub session_exists: bool,
    pub label: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DocumentItemDto {
    pub doc_id: String,
    pub name: String,
    pub ext: String,
    pub kind: String,
    pub size: i64,
    pub modified_at: i64,
    pub created_at: i64,
    pub last_viewed_at: Option<i64>,
    pub favorite: bool,
    pub status: String,
    pub version: String,
    pub root_key: String,
    pub rel_path: String,
    pub origin_label: String,
    pub session_label: String,
    pub origin: Option<DocumentOriginDto>,
    pub origins: Vec<DocumentOriginDto>,
    pub editable: bool,
    pub readonly: bool,
    pub reader_kind: String,
    /// 是否具有已确认来源或持久编辑信任（codex R8 #18：未确认的启发式发现
    /// 不得物理删除源文件，界面据此隐藏「同时删除源文件」）。
    pub provenance_confirmed: bool,
    pub can_edit: bool,
    pub can_copy: bool,
    pub can_delete: bool,
    pub can_forward: bool,
    pub can_download: bool,
}

#[derive(Debug, serde::Serialize)]
pub struct DocumentListPageDto {
    pub items: Vec<DocumentItemDto>,
    pub next_cursor: Option<String>,
    pub scanning: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct DocumentCursor {
    sort: String,
    direction: String,
    name: String,
    modified_at: i64,
    last_viewed_at: Option<i64>,
    has_source: bool,
    source_label: String,
    #[serde(default)]
    source_identity: String,
    doc_id: String,
}

#[derive(Debug, Clone)]
struct SortKey {
    name: String,
    modified_at: i64,
    last_viewed_at: Option<i64>,
    has_source: bool,
    source_label: String,
    source_identity: String,
    doc_id: String,
}

impl SortKey {
    fn from_cursor(cursor: &DocumentCursor) -> Self {
        SortKey {
            name: cursor.name.clone(),
            modified_at: cursor.modified_at,
            last_viewed_at: cursor.last_viewed_at,
            has_source: cursor.has_source,
            source_label: cursor.source_label.clone(),
            source_identity: cursor.source_identity.clone(),
            doc_id: cursor.doc_id.clone(),
        }
    }
}

fn char_sort_key(c: char) -> String {
    if let Some(py) = c.to_pinyin() {
        format!("1:{}", py.plain())
    } else {
        format!("0:{}", c.to_lowercase().collect::<String>())
    }
}

fn numeric_cmp(a: &[char], b: &[char]) -> Ordering {
    let a_trim: String = a
        .iter()
        .collect::<String>()
        .trim_start_matches('0')
        .to_string();
    let b_trim: String = b
        .iter()
        .collect::<String>()
        .trim_start_matches('0')
        .to_string();
    a_trim
        .len()
        .cmp(&b_trim.len())
        .then_with(|| a_trim.cmp(&b_trim))
        .then_with(|| a.len().cmp(&b.len()))
}

/// 中文按拼音、数字按任意精度数值比较的自然升序（不把超长数字压成 u64::MAX）。
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let mut ai = 0usize;
    let mut bi = 0usize;
    while ai < a_chars.len() && bi < b_chars.len() {
        let ac = a_chars[ai];
        let bc = b_chars[bi];
        if ac.is_ascii_digit() && bc.is_ascii_digit() {
            let a_start = ai;
            while ai < a_chars.len() && a_chars[ai].is_ascii_digit() {
                ai += 1;
            }
            let b_start = bi;
            while bi < b_chars.len() && b_chars[bi].is_ascii_digit() {
                bi += 1;
            }
            match numeric_cmp(&a_chars[a_start..ai], &b_chars[b_start..bi]) {
                Ordering::Equal => continue,
                other => return other,
            }
        }
        let ak = char_sort_key(ac);
        let bk = char_sort_key(bc);
        match ak.cmp(&bk).then_with(|| ac.cmp(&bc)) {
            Ordering::Equal => {
                ai += 1;
                bi += 1;
            }
            other => return other,
        }
    }
    a_chars.len().cmp(&b_chars.len())
}

fn dir_ord(value: Ordering, desc: bool) -> Ordering {
    if desc {
        value.reverse()
    } else {
        value
    }
}

fn compare_sort_keys(a: &SortKey, b: &SortKey, sort: &str, direction: &str) -> Ordering {
    let desc = direction == "desc";
    match sort {
        "name" => dir_ord(natural_cmp(&a.name, &b.name), desc)
            .then_with(|| b.modified_at.cmp(&a.modified_at))
            .then_with(|| a.doc_id.cmp(&b.doc_id)),
        "modified" => {
            dir_ord(a.modified_at.cmp(&b.modified_at), desc).then_with(|| a.doc_id.cmp(&b.doc_id))
        }
        "session" => {
            let source_ord = b.has_source.cmp(&a.has_source);
            source_ord
                .then_with(|| dir_ord(natural_cmp(&a.source_label, &b.source_label), desc))
                .then_with(|| natural_cmp(&a.source_identity, &b.source_identity))
                .then_with(|| b.modified_at.cmp(&a.modified_at))
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        }
        _ => {
            // viewed（默认）：未查看排最后；同值按修改时间降序。
            let presence = match (a.last_viewed_at.is_some(), b.last_viewed_at.is_some()) {
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                _ => Ordering::Equal,
            };
            presence
                .then_with(|| {
                    dir_ord(
                        a.last_viewed_at
                            .unwrap_or(0)
                            .cmp(&b.last_viewed_at.unwrap_or(0)),
                        desc,
                    )
                })
                .then_with(|| b.modified_at.cmp(&a.modified_at))
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        }
    }
}

fn effective_direction(sort: &str, direction: &str) -> String {
    if matches!(direction, "asc" | "desc") {
        return direction.to_string();
    }
    match sort {
        "name" | "session" => "asc".to_string(),
        _ => "desc".to_string(),
    }
}

fn build_item(
    session: &rclaw_store::SessionStore,
    record: DocumentRecord,
    origins: Vec<DocumentOriginView>,
    edit_trusted: bool,
) -> DocumentItemDto {
    let primary = primary_origin(&origins);
    let origin_label_text = origin_label(primary, Some(session));
    let session_label = primary
        .filter(|origin| origin.session_exists && !origin.chat_id.is_empty())
        .map(|origin| origin_label(Some(origin), Some(session)))
        .unwrap_or_default();
    let ext = if record.ext.is_empty() {
        normalized_ext(&record.name)
    } else {
        record.ext.clone()
    };
    // 启发式发现（历史提及/输出目录扫描）且无任何已确认来源的文本文件不授予
    // 编辑/写回权限：先经用户或可信写入确认来源后才开放修改。敏感判据按共享
    // 政策同时看文件名与完整相对路径（codex R7 #15）。
    // 编辑权限 = 有确认来源 或 持有持久编辑信任（codex R7 #44：清空会话解除来源
    // 后，先前可信写入/保存的交付物仍可编辑，不必依赖可被删除的来源关联）。
    let provenance_confirmed = !origins.is_empty() || edit_trusted;
    let editable = record.kind == "file"
        && is_text_ext(&ext)
        && !record_is_sensitive(&record)
        && !record.file_identity.is_empty()
        && provenance_confirmed;
    let reader_kind = reader_kind_of(&ext).to_string();
    let available = record.status == "available";
    let is_file_kind = record.kind == "file";
    let is_sync_ref = record.kind == "sync_ref";
    DocumentItemDto {
        doc_id: record.doc_id,
        name: record.name,
        ext,
        kind: record.kind,
        size: record.size,
        modified_at: record.modified_at,
        created_at: record.created_at,
        last_viewed_at: record.last_viewed_at,
        favorite: record.favorite,
        status: record.status,
        version: record.version,
        root_key: record.root_key,
        rel_path: record.rel_path,
        origin_label: origin_label_text,
        session_label,
        origin: primary.map(|origin| origin_dto(origin, Some(session))),
        origins: origins
            .iter()
            .map(|origin| origin_dto(origin, Some(session)))
            .collect(),
        editable,
        readonly: !editable,
        reader_kind,
        provenance_confirmed,
        can_edit: editable && available && is_file_kind,
        can_copy: available && (is_file_kind || is_sync_ref),
        can_delete: available && (is_file_kind || is_sync_ref),
        can_forward: available && (is_file_kind || is_sync_ref),
        can_download: available && (is_file_kind || is_sync_ref),
    }
}

fn path_has_redirect(root: &Path, target: &Path) -> bool {
    if super::same_path_key(root, target) {
        return false;
    }
    let Some(rel) = strip_root_lexical(target, root) else {
        return true;
    };
    let mut cur = root.to_path_buf();
    for component in rel.components() {
        cur.push(component);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if is_redirect_meta(&meta) => return true,
            Ok(_) => {}
            Err(_) => return true,
        }
    }
    false
}

enum FileOpenCheckError {
    IdentityChanged,
    Failed(String),
}

impl From<FileOpenCheckError> for String {
    fn from(value: FileOpenCheckError) -> String {
        match value {
            FileOpenCheckError::IdentityChanged => "文件对象已被替换，请重新扫描后再试".to_string(),
            FileOpenCheckError::Failed(error) => error,
        }
    }
}

fn open_regular_checked(
    full: &Path,
    root: &Path,
    expected_identity: &str,
) -> Result<(std::fs::File, String), FileOpenCheckError> {
    let canon = full.canonicalize().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            FileOpenCheckError::Failed(format!("文件已删除或移动: {e}"))
        } else {
            FileOpenCheckError::Failed(format!("读取文档失败: {e}"))
        }
    })?;
    if !canon.starts_with(root) {
        return Err(FileOpenCheckError::Failed("文件越出授权根".to_string()));
    }
    if path_has_redirect(root, &canon) {
        return Err(FileOpenCheckError::Failed(
            "文件路径包含符号链接/重解析点".to_string(),
        ));
    }
    let file = rclaw_tools::files::open_regular_file(&canon)
        .map_err(|e| FileOpenCheckError::Failed(format!("打开文件失败: {e}")))?;
    let real = super::handle_path(&file)
        .map(super::normalize_handle_path)
        .ok_or_else(|| FileOpenCheckError::Failed("无法核对文档真实路径".to_string()))?;
    if !super::same_path_key(&real, &canon) {
        return Err(FileOpenCheckError::Failed(
            "文件在读取前发生变化，请重试".to_string(),
        ));
    }
    let meta = file
        .metadata()
        .map_err(|e| FileOpenCheckError::Failed(e.to_string()))?;
    if !meta.is_file() || is_redirect_meta(&meta) {
        return Err(FileOpenCheckError::Failed(
            "文档路径不是普通文件".to_string(),
        ));
    }
    let identity = rclaw_store::document::file_object_identity_from_handle(&file);
    if identity.is_empty() {
        return Err(FileOpenCheckError::Failed(
            "无法核对文档对象身份".to_string(),
        ));
    }
    if !expected_identity.is_empty() && identity != expected_identity {
        return Err(FileOpenCheckError::IdentityChanged);
    }
    Ok((file, identity))
}

fn facts_from_open_file(
    mut file: std::fs::File,
    identity: String,
) -> Result<(String, i64, i64, String), String> {
    let meta = file.metadata().map_err(|e| e.to_string())?;
    let modified_at = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total: i64 = 0;
    loop {
        let read = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total.saturating_add(read as i64);
    }
    let version = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((version, total, modified_at, identity))
}

/// 校验路径无重解析点/越界，并从打开的同一句柄计算版本与事实；返回打开句柄的
/// 对象身份，调用方用它做条件更新（绝不在路径上二次采样身份）。
fn verified_file_facts_checked(
    full: &Path,
    root: &Path,
    expected_identity: &str,
) -> Result<(String, i64, i64, String), FileOpenCheckError> {
    let (file, identity) = open_regular_checked(full, root, expected_identity)?;
    facts_from_open_file(file, identity).map_err(FileOpenCheckError::Failed)
}

fn verified_file_facts(full: &Path, root: &Path) -> Result<(String, i64, i64, String), String> {
    verified_file_facts_checked(full, root, "").map_err(String::from)
}

fn same_file_object(canon: &Path, record: &DocumentRecord) -> bool {
    if record.kind != "file" || record.file_identity.is_empty() {
        return true;
    }
    let actual = file_identity_at(canon);
    actual.is_empty() || actual == record.file_identity
}

/// 文档记录是否已有可信来源或持久编辑信任（codex R9 #23）。
fn record_is_trusted_document(
    docs: &rclaw_store::document::DocumentStore,
    record: &DocumentRecord,
) -> Result<bool, String> {
    if !docs
        .list_origins(&record.doc_id)
        .map_err(|e| format!("读取文档来源失败: {e}"))?
        .is_empty()
    {
        return Ok(true);
    }
    docs.edit_trusted(&record.doc_id)
        .map_err(|e| format!("读取文档编辑信任失败: {e}"))
}

type DocumentHashCache = std::collections::HashMap<String, ((String, i64, i64, String), u64, u64)>;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DocumentsScanState {
    #[serde(default)]
    initialized: bool,
    #[serde(default)]
    at: i64,
    #[serde(default)]
    result: DocumentScanDto,
    #[serde(default)]
    checkpoint_cursor: i64,
    #[serde(default)]
    checkpoint_pending: bool,
    #[serde(default)]
    verify_after: String,
    #[serde(default)]
    verify_pending: bool,
    #[serde(default)]
    history_cursor: i64,
    #[serde(default)]
    history_pending: bool,
    /// 旧版只读助手正文，升级后从头补一次成功工具回执。
    #[serde(default)]
    receipts_started: bool,
    #[serde(default)]
    output_stack: Option<Vec<(String, usize, usize)>>,
    #[serde(default)]
    output_pending: bool,
    #[serde(default)]
    sync_cursor: i64,
    #[serde(default)]
    sync_pending: bool,
    /// 当前扫描是否已识别到同步引擎可用（引擎临时关闭时复位，重新启用后恢复扫描）。
    #[serde(default)]
    sync_enabled_seen: bool,
    /// 历史/输出扫描的文件事实缓存（路径+对象身份 → 版本/大小/修改时间），
    /// 同一文件被多条历史记录引用时只哈希一次。
    #[serde(default)]
    hash_cache: DocumentHashCache,
    #[serde(default)]
    hash_budget_spent: u64,
    /// 历史消息多候选在预算耗尽时的消息内候选偏移（避免多文件消息反复卡在同一行）。
    #[serde(default)]
    history_offset_message: i64,
    #[serde(default)]
    history_offset: usize,
}

fn load_scan_state(session: &rclaw_store::SessionStore) -> DocumentsScanState {
    let mut state = session
        .journal()
        .kv_get(DOCUMENTS_SCAN_KV)
        .ok()
        .flatten()
        .and_then(|value| serde_json::from_value::<DocumentsScanState>(value).ok())
        .unwrap_or_default();
    if !state.receipts_started {
        state.history_cursor = 0;
        state.history_offset_message = 0;
        state.history_offset = 0;
        state.history_pending = true;
    }
    state
}

fn new_document_history(session: &rclaw_store::SessionStore, cursor: i64) -> bool {
    session
        .db()
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM message WHERE id > ?1 AND role = 'assistant')",
                [cursor],
                |row| row.get(0),
            )?)
        })
        .unwrap_or(false)
}

fn save_scan_state(session: &rclaw_store::SessionStore, state: &DocumentsScanState) {
    if let Ok(value) = serde_json::to_value(state) {
        let _ = session.journal().kv_set(DOCUMENTS_SCAN_KV, &value);
    }
}

fn scan_state_pending(state: &DocumentsScanState) -> bool {
    !state.initialized
        || state.verify_pending
        || state.checkpoint_pending
        || state.history_pending
        || state.output_pending
        || state.sync_pending
        || state
            .output_stack
            .as_ref()
            .is_some_and(|stack| !stack.is_empty())
}

static SCAN_BG_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SCAN_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 文档列表排序快照：按数据库变更代次 + 授权根 + 视图/排序键复用，分页只做
/// 二分游标切片，不再为每页读取、派生来源标题并排序整个索引。
struct DocumentListSnapshot {
    key: String,
    items: Vec<DocumentItemDto>,
    keys: Vec<SortKey>,
}

static DOCUMENT_LIST_SNAPSHOT: std::sync::Mutex<Option<DocumentListSnapshot>> =
    std::sync::Mutex::new(None);

fn document_list_snapshot_key(
    session: &rclaw_store::SessionStore,
    roots: &[(PathBuf, String)],
    view: &str,
    sort: &str,
    direction: &str,
) -> Result<String, String> {
    let db = session.documents().db();
    // codex R8 #44：逐项组件拼接后再参与键，绝不把多个计数/时间戳相加成一个
    // 整数（available→missing 这类迁移会让相加结果互相抵消、快照滞留旧状态）。
    // - DocumentStore 的每个列表相关事务都递增 kv `document-list-revision`，
    //   覆盖同连接写入（`PRAGMA data_version` 只反映其他连接的提交）；
    // - 会话标题存于 kv 的 `session-title/%`，一并纳入指纹；会话/消息表、
    //   document 各状态数与最大时间戳逐项列出；
    // - 指纹读取失败直接返回 Err，调用方不得缓存（不能把失败值当成常量键）。
    let rows_sig = db
        .with(|conn| -> rclaw_store::Result<String> {
            let mut stmt = conn.prepare(
                "SELECT \
                   CAST(COALESCE((SELECT value FROM kv WHERE key = 'document-list-revision'), '0') AS TEXT), \
                   CAST((SELECT count(*) FROM document) AS TEXT), \
                   CAST((SELECT count(*) FROM document WHERE status = 'available') AS TEXT), \
                   CAST((SELECT count(*) FROM document WHERE status = 'missing') AS TEXT), \
                   CAST((SELECT count(*) FROM document WHERE status = 'unverified') AS TEXT), \
                   CAST((SELECT count(*) FROM document WHERE status NOT IN ('available','missing','unverified')) AS TEXT), \
                   CAST((SELECT count(*) FROM document WHERE favorite = 1) AS TEXT), \
                   CAST((SELECT count(*) FROM document WHERE hidden = 1) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(modified_at) FROM document), 0) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(last_viewed_at) FROM document), 0) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(created_at) FROM document), 0) AS TEXT), \
                   CAST((SELECT count(*) FROM document_tombstone) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(deleted_at) FROM document_tombstone), 0) AS TEXT), \
                   CAST((SELECT count(*) FROM document_origin) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(id) FROM document_origin), 0) AS TEXT), \
                   CAST((SELECT count(*) FROM document_open_event) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(viewed_at) FROM document_open_event), 0) AS TEXT), \
                   CAST((SELECT count(*) FROM kv WHERE key LIKE 'document-edit-trust/%') AS TEXT), \
                   CAST(COALESCE((SELECT MAX(updated_at) FROM kv WHERE key LIKE 'document-edit-trust/%'), 0) AS TEXT), \
                   CAST((SELECT count(*) FROM kv WHERE key LIKE 'session-title/%') AS TEXT), \
                   CAST(COALESCE((SELECT MAX(updated_at) FROM kv WHERE key LIKE 'session-title/%'), 0) AS TEXT), \
                   COALESCE((SELECT MAX(key) FROM kv WHERE key LIKE 'session-title/%'), ''), \
                   CAST((SELECT count(*) FROM session) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(id) FROM session), 0) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(updated_at) FROM session), 0) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(archived_at) FROM session), 0) AS TEXT), \
                   CAST((SELECT count(*) FROM message) AS TEXT), \
                   CAST(COALESCE((SELECT MAX(id) FROM message), 0) AS TEXT), \
                   CAST((SELECT COALESCE(SUM(length(doc_id) + length(rel_path) + length(name) + length(version) + length(file_identity) + length(ext) + favorite * 2 + hidden * 3 + length(status)), 0) FROM document) AS TEXT), \
                   CAST(COALESCE((SELECT SUM(length(value)) FROM kv WHERE key LIKE 'session-title/%'), 0) AS TEXT)",
            )?;
            // 上方 SELECT 列数固定为 30（逐项组件，绝不求和成单个整数）。
            const FINGERPRINT_COLUMNS: usize = 30;
            let joined = stmt.query_row([], |row| {
                let mut parts: Vec<String> = Vec::with_capacity(FINGERPRINT_COLUMNS);
                for index in 0..FINGERPRINT_COLUMNS {
                    parts.push(row.get::<_, String>(index)?);
                }
                Ok(parts.join("\u{1f}"))
            })?;
            let data_version: i64 =
                conn.query_row("PRAGMA data_version", [], |row| row.get(0))?;
            Ok(format!("{joined}\u{1f}{data_version}"))
        })
        .map_err(|e| format!("读取文档列表快照指纹失败: {e}"))?;
    let roots_sig = roots
        .iter()
        .map(|(_, key)| key.as_str())
        .collect::<Vec<_>>()
        .join("\u{1f}");
    Ok(format!(
        "{}\u{1e}{rows_sig}\u{1e}{roots_sig}\u{1e}{view}\u{1e}{sort}\u{1e}{direction}",
        db.path().to_string_lossy()
    ))
}

/// 列表页（元数据 + 来源摘要 + 操作能力 + 下一页游标）；首次打开立即返回已索引
/// 元数据，历史补录/输出目录扫描在后台分批推进（可恢复、不阻塞聊天/首屏）。
#[tauri::command]
pub async fn documents_list(
    state: State<'_, AppState>,
    view: Option<String>,
    sort: Option<String>,
    direction: Option<String>,
    cursor: Option<String>,
    limit: Option<u32>,
) -> Result<DocumentListPageDto, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let layout = layout_of(&state);
    let roots = authorized_roots(&state);
    let sync = state.sync();
    let sync_available = sync.is_some();
    let scan_pending = {
        let st = load_scan_state(&session);
        scan_state_pending(&st)
            || (sync_available && !st.sync_enabled_seen)
            || SCAN_BG_RUNNING.load(std::sync::atomic::Ordering::SeqCst)
            || new_document_history(&session, st.history_cursor)
    };
    if scan_pending && !SCAN_BG_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        let session_bg = session.clone();
        let layout_bg = layout.clone();
        let roots_bg = roots.clone();
        tauri::async_runtime::spawn_blocking(move || {
            for _ in 0..200 {
                let _guard = SCAN_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let mut st = load_scan_state(&session_bg);
                let needs_work = scan_state_pending(&st)
                    || (sync_available && !st.sync_enabled_seen)
                    || new_document_history(&session_bg, st.history_cursor);
                if st.at > 0 && !needs_work {
                    break;
                }
                st.initialized = true;
                if let Err(error) =
                    scan_documents_batch(&session_bg, &layout_bg, &roots_bg, sync.as_ref(), &mut st)
                {
                    tracing::warn!("文档索引后台补录失败: {error}");
                    break;
                }
                st.at = chrono::Utc::now().timestamp_millis();
                save_scan_state(&session_bg, &st);
                if !scan_state_pending(&st) && (!sync_available || st.sync_enabled_seen) {
                    break;
                }
            }
            SCAN_BG_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }
    let view = view.unwrap_or_else(|| "all".to_string());
    let sort = sort.unwrap_or_else(|| "viewed".to_string());
    let sort = match sort.as_str() {
        "name" | "modified" | "session" | "viewed" => sort,
        _ => "viewed".to_string(),
    };
    let direction = effective_direction(&sort, &direction.unwrap_or_default());
    let limit = limit.unwrap_or(100).clamp(1, 500) as usize;
    let session_scan = session.clone();
    run_blocking("读取文档列表", move || {
        process_pending_document_reconciliations(&session_scan);
        let fingerprint =
            match document_list_snapshot_key(&session_scan, &roots, &view, &sort, &direction) {
                Ok(key) => Some(key),
                Err(error) => {
                    // 指纹读取失败不缓存（codex R8 #44）：绝不能把失败值当常量键
                    // 命中旧快照；本次直接构建新响应。
                    tracing::warn!("文档列表快照指纹读取失败，跳过缓存: {error}");
                    None
                }
            };
        let mut guard = DOCUMENT_LIST_SNAPSHOT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cache_hit = fingerprint.as_deref().is_some_and(|key| {
            guard
                .as_ref()
                .is_some_and(|snapshot| snapshot.key.as_str() == key)
        });
        let mut uncached_snapshot: Option<DocumentListSnapshot> = None;
        if !cache_hit {
            let records = session_scan
                .documents()
                .list_records(false, false)
                .map_err(|e| e.to_string())?;
            // codex R9 #51：来源/编辑信任查询的瞬态失败不得用空集合伪装成功并
            // 缓存成「有效指纹」下的不完整快照——直接传播错误，本次不缓存。
            let mut origins_map = session_scan
                .documents()
                .list_all_origins()
                .map_err(|e| format!("读取文档来源失败: {e}"))?;
            let mut display_sources = session_scan
                .documents()
                .list_display_sources()
                .map_err(|e| format!("读取工具产出会话失败: {e}"))?;
            // codex R7 #44 / R8 #17：持久编辑信任按 doc_id（文档代次）一次性
            // 载入，清空会话后仍生效，但不会跨同路径替换文件传承。
            let edit_trust_set: std::collections::HashSet<String> = session_scan
                .documents()
                .list_edit_trusted()
                .map_err(|e| format!("读取文档编辑信任失败: {e}"))?
                .into_iter()
                .collect();
            // 派生会话标题按 (channel, chat) 缓存：构建快照时一次性补齐，避免同一未命名
            // 会话的多个文档重复查询首条用户消息。
            let mut title_cache: std::collections::HashMap<(String, String), String> =
                std::collections::HashMap::new();
            for origins in origins_map.values_mut() {
                for origin in origins.iter_mut() {
                    let missing_title = origin
                        .session_title
                        .as_deref()
                        .map(|title| title.trim().is_empty())
                        .unwrap_or(true);
                    if missing_title && origin.session_exists && !origin.chat_id.is_empty() {
                        let cache_key = (origin.channel.clone(), origin.chat_id.clone());
                        // codex R10 #62：派生标题读取失败必须让本次列表快照构建失败
                        // （不缓存以「未命名会话」填充的不完整快照）；只有查询成功返回
                        // 空标题时才使用占位文案。
                        let derived = match title_cache.entry(cache_key) {
                            std::collections::hash_map::Entry::Occupied(entry) => {
                                entry.get().clone()
                            }
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                let title = session_scan
                                    .session_first_user_title_checked(
                                        &origin.channel,
                                        &origin.chat_id,
                                    )
                                    .map_err(|e| format!("读取会话标题失败: {e}"))?;
                                entry.insert(title.clone());
                                title
                            }
                        };
                        if !derived.trim().is_empty() {
                            origin.session_title = Some(derived);
                        } else {
                            origin.session_title = Some("未命名会话".to_string());
                        }
                    }
                }
            }
            let mut rows: Vec<(DocumentRecord, Vec<DocumentOriginView>, SortKey)> = records
                .into_iter()
                .filter(|record| !record_is_sensitive(record))
                .filter(|record| {
                    record.kind == "sync_ref" || root_is_authorized(&roots, &record.root_key)
                })
                .filter(|record| match view.as_str() {
                    "favorites" => record.favorite,
                    _ => true,
                })
                .map(|record| {
                    let origins = origins_map.remove(&record.doc_id).unwrap_or_default();
                    let primary = primary_origin(&origins);
                    let session_origin = primary
                        .filter(|origin| origin.session_exists && !origin.chat_id.is_empty());
                    let mut source_label = session_origin
                        .map(|origin| origin_label(Some(origin), None))
                        .unwrap_or_default();
                    let mut source_identity = primary
                        .map(|origin| {
                            format!(
                                "{}:{}:{}",
                                origin.channel,
                                origin.chat_id,
                                origin.record_id.unwrap_or(0)
                            )
                        })
                        .unwrap_or_default();
                    if origins.is_empty() && record.status == "available" {
                        if let Some(source) = display_sources.remove(&record.display_source_key()) {
                            (source_label, source_identity) = source;
                        }
                    }
                    let has_source = !source_label.is_empty();
                    let key = SortKey {
                        name: record.name.clone(),
                        modified_at: record.modified_at,
                        last_viewed_at: record.last_viewed_at,
                        has_source,
                        source_label,
                        source_identity,
                        doc_id: record.doc_id.clone(),
                    };
                    (record, origins, key)
                })
                .collect();
            rows.sort_by(|a, b| compare_sort_keys(&a.2, &b.2, &sort, &direction));
            let mut items = Vec::with_capacity(rows.len());
            let mut keys = Vec::with_capacity(rows.len());
            for (record, origins, sort_key) in rows {
                let edit_trusted = edit_trust_set.contains(&record.doc_id);
                let mut item = build_item(&session_scan, record, origins, edit_trusted);
                // 仅补展示和排序。权限、消息绑定和删除确认仍使用原始可信来源。
                if item.origins.is_empty() && sort_key.has_source {
                    item.origin_label.clone_from(&sort_key.source_label);
                    item.session_label.clone_from(&sort_key.source_label);
                }
                keys.push(sort_key);
                items.push(item);
            }
            match fingerprint {
                Some(key) => {
                    *guard = Some(DocumentListSnapshot { key, items, keys });
                }
                None => {
                    *guard = None;
                    uncached_snapshot = Some(DocumentListSnapshot {
                        key: String::new(),
                        items,
                        keys,
                    });
                }
            }
        }
        let snapshot: &DocumentListSnapshot = match uncached_snapshot.as_ref() {
            Some(snapshot) => snapshot,
            None => guard
                .as_ref()
                .ok_or_else(|| "文档列表快照不可用".to_string())?,
        };
        let cursor_key = cursor
            .as_deref()
            .and_then(|raw| serde_json::from_str::<DocumentCursor>(raw).ok())
            .filter(|parsed| parsed.sort == sort && parsed.direction == direction)
            .map(|parsed| SortKey::from_cursor(&parsed));
        // keys 按 compare_sort_keys 升序；二分找到第一个严格大于游标的位置。
        let start = match cursor_key.as_ref() {
            Some(cursor_key) => snapshot.keys.partition_point(|key| {
                compare_sort_keys(key, cursor_key, &sort, &direction) != Ordering::Greater
            }),
            None => 0,
        };
        let end = start.saturating_add(limit).min(snapshot.items.len());
        let items = snapshot
            .items
            .get(start..end)
            .map(|slice| slice.to_vec())
            .unwrap_or_default();
        let next_cursor = if end < snapshot.items.len() {
            snapshot.keys.get(end.saturating_sub(1)).map(|key| {
                serde_json::to_string(&DocumentCursor {
                    sort: sort.clone(),
                    direction: direction.clone(),
                    name: key.name.clone(),
                    modified_at: key.modified_at,
                    last_viewed_at: key.last_viewed_at,
                    has_source: key.has_source,
                    source_label: key.source_label.clone(),
                    source_identity: key.source_identity.clone(),
                    doc_id: key.doc_id.clone(),
                })
                .unwrap_or_default()
            })
        } else {
            None
        };
        Ok(DocumentListPageDto {
            items,
            next_cursor,
            scanning: scan_pending || SCAN_BG_RUNNING.load(std::sync::atomic::Ordering::SeqCst),
        })
    })
    .await
}

/// 手动重新扫描：更新文件事实、标记缺失、补录历史/输出目录/同步只读引用（幂等，
/// 不改星标/查看时间）。分批执行；仍有大量历史时返回 pending，可由再次扫描继续。
#[tauri::command]
pub async fn documents_scan(state: State<'_, AppState>) -> Result<DocumentScanDto, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let layout = layout_of(&state);
    let roots = authorized_roots(&state);
    let sync = state.sync();
    run_blocking("重新扫描文档", {
        let session = session.clone();
        let layout = layout.clone();
        move || {
            let _guard = SCAN_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut st = load_scan_state(&session);
            let sync_available = sync.is_some();
            let resuming = st.initialized
                && (scan_state_pending(&st) || (sync_available && !st.sync_enabled_seen));
            st.initialized = true;
            if !resuming {
                st.result = DocumentScanDto::default();
                st.verify_after.clear();
                st.verify_pending = true;
                st.checkpoint_cursor = 0;
                st.checkpoint_pending = true;
                st.history_cursor = 0;
                st.history_pending = true;
                st.output_stack = None;
                st.output_pending = true;
                st.sync_cursor = 0;
                st.sync_pending = sync.is_some();
                st.sync_enabled_seen = false;
                st.hash_cache.clear();
                st.hash_budget_spent = 0;
                st.history_offset_message = 0;
                st.history_offset = 0;
            }
            for _ in 0..8 {
                scan_documents_batch(&session, &layout, &roots, sync.as_ref(), &mut st)?;
                if !scan_state_pending(&st) && (!sync_available || st.sync_enabled_seen) {
                    break;
                }
            }
            st.at = chrono::Utc::now().timestamp_millis();
            st.result.pending = scan_state_pending(&st);
            save_scan_state(&session, &st);
            Ok::<_, String>(st.result)
        }
    })
    .await
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
pub struct DocumentScanDto {
    pub scanned: usize,
    pub indexed: usize,
    pub unknown_origin: usize,
    pub missing: usize,
    pub skipped: usize,
    #[serde(default)]
    pub ambiguous: usize,
    #[serde(default)]
    pub pending: bool,
}

const DOCUMENT_OUTPUT_DIRS: &[&str] = &[
    "reports",
    "output",
    "outputs",
    "exports",
    "docx_output",
    "xlsx_output",
    "pptx_output",
    "pdf_output",
    "gold_analysis_output",
];

/// 敏感配置/凭据文件名：统一委托 rclaw_store::path_util 的共享清单
/// （codex R7 #15——本文件原有一份更窄的本地清单，会让 service-account.json、
/// api_keys.txt 等运行时已排除的文件从浏览器发现一侧漏进来；两端共用同一份
/// 判据后不会再漂移）。
fn is_sensitive_doc_name(name: &str) -> bool {
    rclaw_store::path_util::is_sensitive_document_name(name)
}

/// 敏感相对路径（敏感目录段或敏感文件名）：与文件名同一份共享判据。
fn is_sensitive_doc_rel(rel: &str) -> bool {
    rclaw_store::path_util::is_sensitive_document_rel(rel)
}

/// 任意来源路径/标识路径（含绝对路径、Windows 反斜杠/verbatim 前缀）的敏感判据
/// （codex R9 #25）：作用于实际解析后的源路径与全部标识路径。
fn is_sensitive_doc_path(path: &str) -> bool {
    rclaw_store::path_util::is_sensitive_document_path(path)
}

/// 同步附件条目的所有标识路径（展示路径、实际相对落点、本地绝对落点）任一命中
/// 敏感政策即拒绝（codex R9 #25：不能只查存储展示路径而漏掉 item.rel_path）。
fn sync_ref_item_is_sensitive(
    item_path: &str,
    item_rel_path: Option<&str>,
    item_local_path: Option<&str>,
) -> bool {
    is_sensitive_doc_path(item_path)
        || item_rel_path.is_some_and(is_sensitive_doc_path)
        || item_local_path.is_some_and(is_sensitive_doc_path)
}

/// 文档记录（本地文件或只读同步引用）是否命中敏感配置/凭据政策（codex R8 #19）：
/// 同时检查记录名、完整相对路径与同步引用的原始来源路径。所有按记录执行的
/// 读取/编辑/删除/复制/转发/下载/分享/系统打开动作都走这一判据，不能只看
/// kind == "file" 而让既有 sync_ref 记录绕过列表/打开过滤。
fn record_is_sensitive(record: &DocumentRecord) -> bool {
    if is_sensitive_doc_name(&record.name) {
        return true;
    }
    if record.kind == "file" {
        // 对实际源路径（root + rel）应用共享敏感政策（codex R8 #19/#25 / R10 #34）：
        // 根目录自身及其祖先目录、相对路径段任一命中敏感目录名都拒绝；可解析时
        // 按完整 canonical 路径再核对一次（解析符号链接后的真实祖先目录）。
        let trimmed_root = record.root_key.trim_end_matches(['/', '\\']);
        let full_path = format!("{trimmed_root}/{}", record.rel_path);
        if is_sensitive_doc_path(&full_path) {
            return true;
        }
        let joined = Path::new(&record.root_key).join(&record.rel_path);
        if let Ok(canon) = joined.canonicalize() {
            if is_sensitive_doc_path(&canon.to_string_lossy()) {
                return true;
            }
        }
        return false;
    }
    if is_sensitive_doc_path(&record.rel_path) {
        return true;
    }
    if record.kind == "sync_ref" {
        if let Some(sync_path) = record.sync_path.as_deref() {
            if is_sensitive_doc_path(sync_path) {
                return true;
            }
            let tail = sync_path.rsplit('\u{1f}').next().unwrap_or(sync_path);
            if is_sensitive_doc_name(tail) || is_sensitive_doc_path(tail) {
                return true;
            }
        }
    }
    false
}

/// 内部/临时/源码/配置/项目普通文件：没有正面的交付物证据就不进入文档索引。
fn is_internal_rel_path(rel: &str) -> bool {
    let segments: Vec<&str> = rel.split('/').collect();
    if segments.is_empty()
        || segments.iter().any(|segment| {
            segment.is_empty() || *segment == "." || *segment == ".." || segment.starts_with('.')
        })
    {
        return true;
    }
    // 敏感配置/凭据路径与运行时注册同口径排除（codex R7 #15：secrets/ 等敏感
    // 目录段、service-account.json 等共享清单名一律不进文档索引）。
    if is_sensitive_doc_rel(rel) {
        return true;
    }
    let first = segments.first().copied().unwrap_or("");
    if matches!(
        first,
        "uploads"
            | "media"
            | "cache"
            | "artifacts"
            | "doc_task"
            | "bots"
            | "memory"
            | "logs"
            | "config"
            | "agent"
            | "state"
    ) {
        return true;
    }
    if segments.iter().any(|segment| {
        matches!(
            *segment,
            "node_modules" | "target" | "dist" | "build" | "src" | "lib" | "tests" | "test"
        )
    }) {
        return true;
    }
    let name_lower = segments.last().copied().unwrap_or("").to_lowercase();
    if matches!(
        name_lower.as_str(),
        "package.json"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "tsconfig.json"
            | "jsconfig.json"
            | "cargo.toml"
            | "cargo.lock"
            | "pyproject.toml"
            | "requirements.txt"
            | "readme.md"
            | "license"
            | "license.md"
            | "changelog.md"
            | "contributing.md"
            | "agents.md"
            | "claude.md"
            | "cron.json"
            | "heartbeat.md"
            | "state.sqlite"
            | "state.sqlite-wal"
            | "state.sqlite-shm"
    ) || name_lower.starts_with("tsconfig.")
        || name_lower.starts_with("vite.config.")
        || name_lower.starts_with("next.config.")
        || is_sensitive_doc_name(&name_lower)
        || name_lower.ends_with(".pem")
        || name_lower.ends_with(".key")
        || name_lower.ends_with(".p12")
        || name_lower.ends_with(".pfx")
    {
        return true;
    }
    if first == "skills" {
        // 技能包内只收约定输出目录（skills/<技能>/<输出目录>/...）；技能源码/模板/脚本不入库。
        return !(segments.len() >= 4 && DOCUMENT_OUTPUT_DIRS.contains(&segments[2]));
    }
    // JSON/JSONL 不再在“显式已验证交付物”口径里一刀切排除：目录启发式发现
    // 仍由 is_registered_deliverable_rel 要求输出位置，已知配置文件已在上面按
    // 名称排除；项目根显式生成且带 checkpoint/write 证据的 sales.json 可收录。
    false
}

/// 约定输出位置：根级输出目录，或 `skills/<技能>/<输出目录>/...`。不能是任意
/// 一段同名目录（如 `notes/reports/private.md` 只是普通笔记目录里的文件）。
fn is_output_location_rel(rel: &str) -> bool {
    let segments: Vec<&str> = rel.split('/').collect();
    if segments
        .first()
        .is_some_and(|segment| DOCUMENT_OUTPUT_DIRS.contains(segment))
    {
        return true;
    }
    segments.first() == Some(&"skills")
        && segments.len() >= 4
        && DOCUMENT_OUTPUT_DIRS.contains(&segments[2])
}

/// 已验证的显式生成（文件工具 write/edit/checkpoint）可登记的交付物：不要求落在
/// 约定输出目录（如项目根 proposal.docx）。
fn is_deliverable_rel_anywhere(rel: &str) -> bool {
    !is_internal_rel_path(rel) && is_deliverable_ext(&normalized_ext(rel))
}

/// 启发式发现（历史文本提及 / 输出目录扫描）只认约定输出位置。
fn is_registered_deliverable_rel(rel: &str) -> bool {
    is_deliverable_rel_anywhere(rel) && is_output_location_rel(rel)
}

fn extract_document_candidates(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |raw: &str| {
        let mut s = raw.trim().trim_matches(|c: char| {
            matches!(
                c,
                '<' | '>' | '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '“' | '”'
            )
        });
        if s.is_empty() || s.len() > 2048 || s.contains('\n') || s.contains('\r') {
            return;
        }
        if let Some(rest) = s.strip_prefix("file://") {
            s = rest;
        }
        if s.starts_with("http://")
            || s.starts_with("https://")
            || s.starts_with("mailto:")
            || s.starts_with("data:")
            || s.contains("://")
        {
            return;
        }
        if let Some((head, tail)) = s.split_once(char::is_whitespace) {
            let tail = tail.trim_start();
            if tail.starts_with('"') || tail.starts_with('\'') {
                s = head;
            }
        }
        let s = s.trim_end_matches(|c: char| {
            matches!(c, ',' | ';' | ')' | ']' | '}' | '。' | '，' | '；')
        });
        let s = s.strip_prefix("./").unwrap_or(s);
        if s.is_empty() || !is_deliverable_ext(&normalized_ext(s)) {
            return;
        }
        if !out.iter().any(|existing| existing == s) {
            out.push(s.to_string());
        }
    };
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b']' && bytes[i + 1] == b'(' {
            let start = i + 2;
            let mut end = start;
            while end < bytes.len() && bytes[end] != b')' {
                end += 1;
            }
            if let Some(raw) = text.get(start..end) {
                push(raw);
            }
            i = end.saturating_add(1);
            continue;
        }
        if bytes[i] == b'`' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end] != b'`' {
                end += 1;
            }
            if end > start {
                if let Some(raw) = text.get(start..end) {
                    push(raw);
                }
            }
            i = end.saturating_add(1);
            continue;
        }
        i += 1;
    }
    for token in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '"'
                    | '\''
                    | '，'
                    | '。'
                    | '；'
                    | '：'
                    | '！'
                    | '？'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '<'
                    | '>'
                    | '|'
                    | '('
                    | ')'
            )
    }) {
        push(token);
    }
    out
}

fn delivery_context_accepts(text: &str, raw: &str) -> bool {
    let needle = raw.to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let clauses: Vec<&str> = text
        .split(|c: char| {
            matches!(
                c,
                '\n' | '\r' | '。' | '！' | '!' | '？' | '?' | '；' | ';' | '，' | ','
            )
        })
        .collect();
    for clause in clauses {
        let lower = clause.to_lowercase();
        if !lower.contains(&needle) {
            continue;
        }
        let negative = [
            "不要",
            "勿",
            "禁止",
            "不能",
            "别",
            "避免",
            "无需",
            "不需要",
            "不发送",
            "不交付",
            "do not",
            "don't",
            "never",
            "avoid",
            "not send",
            "not deliver",
        ]
        .iter()
        .any(|word| lower.contains(word));
        if negative {
            continue;
        }
        let explicit_link =
            lower.contains(&format!("]({}", needle)) || lower.contains(&format!("`{}`", needle));
        let delivery_verb = [
            "生成",
            "保存",
            "输出",
            "导出",
            "交付",
            "写入",
            "创建",
            "制作",
            "下载",
            "附件",
            "报告",
            "文件",
            "见",
            "已生成",
            "已保存",
            "已写入",
            "已输出",
            "created",
            "generated",
            "saved",
            "wrote",
            "written",
            "exported",
            "output",
            "downloaded",
            "attached",
            "delivered",
            "report",
            "file",
        ]
        .iter()
        .any(|word| lower.contains(word));
        let question = ["如何", "怎么", "是否", "吗", "呢"]
            .iter()
            .any(|word| lower.contains(word));
        if explicit_link || (delivery_verb && !question) {
            return true;
        }
    }
    false
}

fn extract_delivery_document_candidates(text: &str) -> Vec<String> {
    extract_document_candidates(text)
        .into_iter()
        .filter(|raw| delivery_context_accepts(text, raw))
        .collect()
}

enum CandidateResolution {
    Unique(PathBuf, String, PathBuf, String),
    Ambiguous,
    Missing,
}

fn resolve_historical_candidate(
    raw: &str,
    roots: &[(PathBuf, String)],
    allow_non_output: bool,
) -> CandidateResolution {
    let rel_allowed = |rel: &str| -> bool {
        if allow_non_output {
            is_deliverable_rel_anywhere(rel)
        } else {
            is_registered_deliverable_rel(rel)
        }
    };
    let path = Path::new(raw);
    if path.is_absolute() {
        // 先做纯词法授权根检查（Windows 统一 verbatim/普通形态），绝不先对未授权
        // 绝对路径（可能是网络路径）做文件系统访问。
        for (root, key) in roots {
            let Some(lex_rel) = strip_root_lexical(path, root) else {
                continue;
            };
            let Some(rel_lex) = host_rel_string(&lex_rel) else {
                continue;
            };
            if rel_lex.is_empty()
                || rel_lex
                    .split('/')
                    .any(|segment| segment == ".." || segment.is_empty())
                || !rel_allowed(&rel_lex)
            {
                continue;
            }
            if path_has_redirect(root, path) {
                continue;
            }
            let Ok(canon) = path.canonicalize() else {
                continue;
            };
            if !canon.starts_with(root)
                || path_has_redirect(root, &canon)
                || is_sensitive_doc_path(&canon.to_string_lossy())
            {
                continue;
            }
            let Some(rel) = rel_string_under(root, &canon) else {
                continue;
            };
            if rel_allowed(&rel) {
                return CandidateResolution::Unique(root.clone(), key.clone(), canon, rel);
            }
        }
        return CandidateResolution::Missing;
    }
    // 相对候选禁止 `..` 等父目录/根组件：词法拒绝后再触碰文件系统，
    // 防止 root.join("../...") 在 canonicalize/path_has_redirect 时访问根外路径。
    if path.components().any(|component| {
        matches!(
            component,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        return CandidateResolution::Missing;
    }
    let mut direct: Vec<(PathBuf, String, PathBuf, String)> = Vec::new();
    for (root, key) in roots {
        let candidate = root.join(path);
        if path_has_redirect(root, &candidate) {
            continue;
        }
        if let Ok(canon) = candidate.canonicalize() {
            if canon.is_file()
                && canon.starts_with(root)
                && !path_has_redirect(root, &canon)
                && !is_sensitive_doc_path(&canon.to_string_lossy())
            {
                if let Some(rel) = rel_string_under(root, &canon) {
                    if rel_allowed(&rel) {
                        direct.push((root.clone(), key.clone(), canon, rel));
                    }
                }
            }
        }
    }
    if direct.len() == 1 {
        let (root, key, canon, rel) = direct.remove(0);
        return CandidateResolution::Unique(root, key, canon, rel);
    }
    if direct.len() > 1 {
        return CandidateResolution::Ambiguous;
    }
    // 旧版技能短路径：例如 reports/x.md / docx_output/x.docx 仅在唯一命中技能包时绑定。
    let mut skill_matches: Vec<(PathBuf, String, PathBuf, String)> = Vec::new();
    for (root, key) in roots {
        let skills = root.join("skills");
        if path_has_redirect(root, &skills) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&skills) else {
            continue;
        };
        for entry in entries.flatten() {
            let skill_dir = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&skill_dir) else {
                continue;
            };
            if is_redirect_meta(&meta) || !meta.is_dir() {
                continue;
            }
            let candidate = skill_dir.join(path);
            if path_has_redirect(root, &candidate) {
                continue;
            }
            let Ok(canon) = candidate.canonicalize() else {
                continue;
            };
            if !canon.is_file()
                || !canon.starts_with(root)
                || path_has_redirect(root, &canon)
                || is_sensitive_doc_path(&canon.to_string_lossy())
            {
                continue;
            }
            if let Some(rel) = rel_string_under(root, &canon) {
                if rel_allowed(&rel) {
                    skill_matches.push((root.clone(), key.clone(), canon, rel));
                }
            }
        }
    }
    if skill_matches.len() == 1 {
        let (root, key, canon, rel) = skill_matches.remove(0);
        CandidateResolution::Unique(root, key, canon, rel)
    } else if skill_matches.len() > 1 {
        CandidateResolution::Ambiguous
    } else {
        CandidateResolution::Missing
    }
}

/// 某个会话在历史/checkpoint 补录里允许解析的根：共享存储根 + 该会话当前
/// 所属项目根（不能让会话 A 的旧文本把项目 B 里的同名文件认领为它的交付物）。
fn session_allowed_roots(
    layout: &Layout,
    roots: &[(PathBuf, String)],
    session: &rclaw_store::SessionStore,
    channel: &str,
    chat_id: &str,
) -> Vec<(PathBuf, String)> {
    let storage_canon = layout
        .base
        .canonicalize()
        .unwrap_or_else(|_| layout.base.clone());
    let project_root = match session.projects().project_dir_source(channel, chat_id) {
        Ok(rclaw_store::project::DirSource::Project(dir)) => Path::new(&dir).canonicalize().ok(),
        _ => None,
    };
    roots
        .iter()
        .filter(|(root, _)| {
            *root == storage_canon || project_root.as_ref().is_some_and(|project| project == root)
        })
        .cloned()
        .collect()
}

/// 只从成功工具的实际落点补展示归属。模型输入、最终回复和目录差异均不能证明生产者。
struct OutputReceipt {
    path: String,
    digest: Option<String>,
    started: i64,
    finished: i64,
}

const REPORT_VERDICT: &str = "skill__ai_berkshire__report_verdict";

fn output_receipts(
    session: &rclaw_store::SessionStore,
    channel: &str,
    chat_id: &str,
    record_id: i64,
    message_id: i64,
    message: &rclaw_core::Message,
) -> rclaw_store::Result<Vec<OutputReceipt>> {
    use rclaw_core::ContentBlock;
    let mut receipts = Vec::new();
    let calls = message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolUse { id, name, .. }
            if matches!(name.as_str(), "write" | "edit" | REPORT_VERDICT) =>
        {
            Some((id, name.as_str()))
        }
        _ => None,
    });
    let mut calls = calls.peekable();
    if calls.peek().is_none() {
        return Ok(receipts);
    }
    let Some(carrier) = session.local_document_tool_result(record_id, message_id)? else {
        return Ok(receipts);
    };
    let mut by_message = session.load_tool_call_metas(channel, chat_id, message_id, message_id)?;
    let Some(metas) = by_message.remove(&message_id) else {
        return Ok(receipts);
    };
    for (id, name) in calls {
        let mut results = carrier.content.iter().filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } if tool_use_id == id => Some((content.as_str(), *is_error)),
            _ => None,
        });
        let Some((text, false)) = results.next() else {
            continue;
        };
        if results.next().is_some() {
            continue;
        }
        let Some(meta) = metas.iter().find(|m| m.tool_use_id == *id) else {
            continue;
        };
        let (Some(started), Some(duration)) = (meta.started_ms, meta.duration_ms) else {
            continue;
        };
        if meta.is_error || meta.aborted || started <= 0 {
            continue;
        }
        let Some(finished) = i64::try_from(duration)
            .ok()
            .and_then(|ms| started.checked_add(ms))
        else {
            continue;
        };
        let (path, digest) = if name == REPORT_VERDICT {
            // 只认准出工具实际写出的旁路凭证，不把被审计的旧报告认作这次生成。
            if meta.skill.as_deref() != Some("ai-berkshire") {
                continue;
            }
            let mut paths = text
                .lines()
                .filter_map(|line| line.strip_prefix("准出凭证："));
            let Some(path) = paths.next() else { continue };
            if paths.next().is_some() || !path.ends_with(".md.audit-pass.json") {
                continue;
            }
            (path, None)
        } else {
            let parsed = if name == "write" {
                text.strip_prefix("OK: 已写入 ")
                    .and_then(|s| s.split_once(" 字节到 "))
                    .and_then(|(_, s)| s.rsplit_once("; sha256="))
            } else {
                text.strip_prefix("OK: 已编辑 ")
                    .and_then(|s| s.rsplit_once("）；sha256="))
                    .and_then(|(s, hash)| s.rsplit_once("（替换 ").map(|(path, _)| (path, hash)))
            };
            let Some((path, hash)) = parsed else { continue };
            if !is_sha256_hex(hash) {
                continue;
            }
            (path, Some(hash.to_owned()))
        };
        if Path::new(path).is_absolute() && !path.contains(['\r', '\n']) {
            receipts.push(OutputReceipt {
                path: path.to_string(),
                digest,
                started,
                finished,
            });
        }
    }
    Ok(receipts)
}

/// 子代理 transcript 的 chat_id 是执行 ID。只按运行时注入的来源和执行创建边界
/// 回查发起会话，拒绝清空后重建的同名会话、缺失的执行快照和分叉复制的旧回执。
fn receipt_owner(
    session: &rclaw_store::SessionStore,
    channel: &str,
    chat_id: &str,
    record_id: i64,
    started: i64,
) -> rclaw_store::Result<Option<rclaw_store::SessionSummary>> {
    let Some(owner) = session.session_summary(channel, chat_id)? else {
        return Ok(None);
    };
    if owner.row_id != record_id || owner.created_at > started {
        return Ok(None);
    }
    if channel != rclaw_runtime::agent_tools::SUBAGENT_CHANNEL {
        return Ok(Some(owner));
    }
    let Some(event) = session
        .journal()
        .latest(rclaw_store::JOURNAL_EXEC_LOG, chat_id)?
    else {
        return Ok(None);
    };
    let snapshot = &event["snapshot"];
    let spec = &snapshot["spec"];
    let (Some(source), Some(chat), Some(created)) = (
        spec["source_channel"].as_str(),
        spec["origin_chat_id"].as_str(),
        snapshot["created_at"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()),
    ) else {
        return Ok(None);
    };
    let created = created.timestamp_millis();
    if snapshot["agent_id"] != chat_id || source.is_empty() || chat.is_empty() || created > started
    {
        return Ok(None);
    }
    Ok(session
        .session_summary(source, chat)?
        .filter(|parent| parent.row_id < record_id && parent.created_at < created))
}

fn matches_output_receipt(
    receipt: &OutputReceipt,
    root: &Path,
    canon: &Path,
    version: &str,
    modified_at: i64,
    identity: &str,
) -> bool {
    // 时间只用于排除后续重写；归属必须有精确路径和写入摘要或结构化准出凭证。
    if !super::same_path_key(Path::new(&receipt.path), canon)
        || !(receipt.started..=receipt.finished.saturating_add(1)).contains(&modified_at)
    {
        return false;
    }
    if let Some(digest) = &receipt.digest {
        return digest == version;
    }
    let Ok((file, _)) = open_regular_checked(canon, root, identity) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(16 * 1024).read_to_end(&mut bytes).is_err()
        || rclaw_store::document::sha256_hex(&bytes) != version
    {
        return false;
    }
    let Ok(data) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let path = super::path_key(canon);
    let Some(report) = path.strip_suffix(".audit-pass.json") else {
        return false;
    };
    let hash_matches =
        |s: &str| data["report_path_sha256"] == rclaw_store::document::sha256_hex(s.as_bytes());
    let path_matches = hash_matches(report);
    // Python realpath 会保留输入已有的 Windows 长路径前缀。只兼容同一规范路径的两种表示。
    #[cfg(windows)]
    let path_matches = path_matches
        || canon
            .to_string_lossy()
            .to_lowercase()
            .strip_suffix(".audit-pass.json")
            .is_some_and(hash_matches);
    data["verdict"] == "PASS"
        && path_matches
        && data["issued_at_unix"].as_i64().is_some_and(|issued| {
            (receipt.started / 1000..=receipt.finished.saturating_add(1) / 1000).contains(&issued)
        })
}

const SCAN_HASH_BUDGET_BYTES: u64 = 256 * 1024 * 1024;

fn file_stat_generation(path: &Path) -> (u64, u64) {
    std::fs::symlink_metadata(path)
        .map(|meta| {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos().min(u64::MAX as u128) as u64)
                .unwrap_or(0);
            (meta.len(), mtime_ns)
        })
        .unwrap_or((0, 0))
}

/// 带批次共享缓存与字节预算的文件事实核对：同内容/同一对象被多条历史记录
/// 引用时只哈希一次；缓存绑定路径+对象身份+元数据代次（大小/mtime），命中时
/// 重新核对当前元数据代次，原位改写导致的代次变化会重新哈希；超过预算返回
/// Ok(None) 由调用方暂停游标待下批重试。
fn scan_facts_cached(
    _cache: &mut DocumentHashCache,
    spent: &mut u64,
    canon: &Path,
    root: &Path,
) -> Result<Option<(String, i64, i64, String)>, String> {
    // 路径 + 对象身份 + (size, mtime) 不足以证明内容未变（原位改写可以保持长度和
    // mtime 不变，缓存命中会把旧摘要挂到新内容上造成错误来源归属）。建立来源/
    // 证据前必须重新按同一句柄哈希当前内容。
    let size_hint = file_stat_generation(canon).0;
    // 每个工作切片在批首重置预算；切片内即使首个候选超过 256 MiB 也允许处理
    // 一个（有界流式哈希），保证超大文件不会永远被跳过。
    if *spent > 0 && spent.saturating_add(size_hint) > SCAN_HASH_BUDGET_BYTES {
        return Ok(None);
    }
    let facts = verified_file_facts(canon, root)?;
    *spent = spent.saturating_add(facts.1.max(0) as u64);
    Ok(Some(facts))
}

fn collect_initial_output_dirs(roots: &[(PathBuf, String)]) -> Vec<(String, usize, usize)> {
    let mut stack: Vec<(String, usize, usize)> = Vec::new();
    for (root, _) in roots {
        for dir in ["output", "exports", "reports"] {
            let candidate = root.join(dir);
            if candidate.is_dir() && !path_has_redirect(root, &candidate) {
                stack.push((candidate.to_string_lossy().into_owned(), 0, 0));
            }
        }
        let skills = root.join("skills");
        if skills.is_dir() && !path_has_redirect(root, &skills) {
            if let Ok(entries) = std::fs::read_dir(&skills) {
                for entry in entries.flatten() {
                    let skill_dir = entry.path();
                    let Ok(meta) = std::fs::symlink_metadata(&skill_dir) else {
                        continue;
                    };
                    if is_redirect_meta(&meta) || !meta.is_dir() {
                        continue;
                    }
                    for dir in DOCUMENT_OUTPUT_DIRS {
                        let candidate = skill_dir.join(dir);
                        if candidate.is_dir() && !path_has_redirect(root, &candidate) {
                            stack.push((candidate.to_string_lossy().into_owned(), 0, 0));
                        }
                    }
                }
            }
        }
    }
    stack
}

fn scan_documents_batch(
    session: &rclaw_store::SessionStore,
    layout: &Layout,
    roots: &[(PathBuf, String)],
    sync: Option<&rclaw_sync::SyncEngine>,
    state: &mut DocumentsScanState,
) -> Result<(), String> {
    let documents = session.documents();
    let result = &mut state.result;
    // 字节预算只约束当前批次切片；每批重新计量，配合未处理游标保留实现可持续推进。
    state.hash_budget_spent = 0;
    process_pending_document_reconciliations(session);
    // codex R8 #11：重放后仍留在队列里的路径（瞬时失败待重试）不得在本次扫描里
    // 被墓碑化/退役；队列本身读不可靠时暂停一切退役，避免把可信替换误判成
    // 外部替换而销毁可重试的身份转换。
    let pending_reconcile = read_pending_reconcile_state(session);
    let mut allowed_roots_cache: std::collections::HashMap<
        (String, String),
        Vec<(PathBuf, String)>,
    > = std::collections::HashMap::new();

    // 1) 维护既有登记：按 doc_id 游标分批核对文件事实（每批最多 40 条，避免
    // 大库每次扫描批都全库哈希）；文件缺失 → missing；外部改写 → 更新事实。
    let verify_rows = documents
        .list_records_page_after(&state.verify_after, 40)
        .map_err(|e| e.to_string())?;
    let more_verify = verify_rows.len() >= 40;
    if let Some(last) = verify_rows.last() {
        state.verify_after = last.doc_id.clone();
    }
    state.verify_pending = more_verify;
    for record in &verify_rows {
        if record.kind == "sync_ref" {
            continue;
        }
        if record.status != "available" {
            if record.status == "missing" && root_is_authorized(roots, &record.root_key) {
                if let Ok(full) = resolve_doc_file(record) {
                    if let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) {
                        if let Ok((version, size, modified_at, identity)) =
                            verified_file_facts(&full, root)
                        {
                            let identity_ok =
                                record.file_identity.is_empty() || identity == record.file_identity;
                            // codex R10 #31：缺失记录缺少对象身份时，历史 checkpoint 的
                            // 同路径 + 同内容摘要无法区分原件与同内容替换件；可信记录不得
                            // 靠该证据复活到旧 doc_id（让扫描为它分配全新代次），只有
                            // 本就没有可信来源/编辑信任的无身份记录才允许采纳观察身份。
                            let generation_ok = if record.file_identity.is_empty() {
                                match record_is_trusted_document(&documents, record) {
                                    Ok(false) => true,
                                    Ok(true) | Err(_) => false,
                                }
                            } else {
                                true
                            };
                            if version == record.version
                                && size == record.size
                                && identity_ok
                                && generation_ok
                            {
                                let lock = rclaw_tools::files::workspace_file_mutation_lock(
                                    &full.to_string_lossy(),
                                );
                                let _guard = lock.blocking_lock();
                                if read_pending_reconcile_state(session)
                                    .blocks_retirement(&record.root_key, &record.rel_path)
                                {
                                    result.skipped += 1;
                                    continue;
                                }
                                if documents
                                    .update_facts(
                                        &record.doc_id,
                                        size,
                                        &version,
                                        modified_at,
                                        &identity,
                                    )
                                    .is_err()
                                {
                                    result.skipped += 1;
                                }
                                continue;
                            }
                        }
                    }
                }
            }
            if record.status == "missing" {
                result.missing += 1;
            }
            continue;
        }
        if !root_is_authorized(roots, &record.root_key) {
            continue;
        }
        let resolve_result = resolve_doc_file(record);
        if let Ok(full) = &resolve_result {
            if let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) {
                let full = full.clone();
                // codex R10 #31：既有记录缺少对象身份时，历史 checkpoint 的同路径 +
                // 同内容摘要不能证明是同一代对象（同内容替换件无法区分）。可信记录
                // 一律退役旧 doc_id 并以新对象身份重建全新代次（不继承旧来源/编辑
                // 信任）；无身份且本就不可信的记录才采纳观察身份。
                if record.kind == "file" && record.file_identity.is_empty() {
                    let trusted = match record_is_trusted_document(&documents, record) {
                        Ok(trusted) => trusted,
                        Err(_) => {
                            result.skipped += 1;
                            continue;
                        }
                    };
                    let lock =
                        rclaw_tools::files::workspace_file_mutation_lock(&full.to_string_lossy());
                    let _guard = lock.blocking_lock();
                    if read_pending_reconcile_state(session)
                        .blocks_retirement(&record.root_key, &record.rel_path)
                    {
                        result.skipped += 1;
                        continue;
                    }
                    let current = match documents.get(&record.doc_id) {
                        Ok(Some(current)) => current,
                        Ok(None) => continue,
                        Err(_) => {
                            result.skipped += 1;
                            continue;
                        }
                    };
                    if current.file_identity != record.file_identity
                        || current.root_key != record.root_key
                        || current.rel_path != record.rel_path
                        || current.status != "available"
                        || !current.file_identity.is_empty()
                    {
                        continue;
                    }
                    let facts = match verified_file_facts(&full, root) {
                        Ok(facts) => facts,
                        Err(error) => {
                            if is_confirmed_missing_error(&error) {
                                let still_missing = resolve_doc_file(&current)
                                    .err()
                                    .is_some_and(|e| is_confirmed_missing_error(&e));
                                if still_missing
                                    && matches!(
                                        documents.set_status_if_identity(
                                            &current.doc_id,
                                            &current.file_identity,
                                            "missing",
                                        ),
                                        Ok(true)
                                    )
                                {
                                    result.missing += 1;
                                } else {
                                    result.skipped += 1;
                                }
                            } else {
                                result.skipped += 1;
                            }
                            continue;
                        }
                    };
                    let (version, size, modified_at, observed_identity) = facts;
                    if trusted {
                        // 旧可信记录未持对象身份：退役旧代次并分配全新（不可信）代次。
                        match documents.tombstone_if_identity(&current) {
                            Ok(true) => {
                                let name = current.name.clone();
                                let ext = if current.ext.is_empty() {
                                    normalized_ext(&current.rel_path)
                                } else {
                                    current.ext.clone()
                                };
                                match documents.upsert_file_with_identity(
                                    &current.root_key,
                                    &current.rel_path,
                                    &name,
                                    &ext,
                                    size,
                                    &version,
                                    modified_at,
                                    &observed_identity,
                                    None,
                                    true,
                                ) {
                                    Ok(_) => {
                                        result.scanned += 1;
                                        result.indexed += 1;
                                    }
                                    Err(_) => result.skipped += 1,
                                }
                            }
                            Ok(false) | Err(_) => result.skipped += 1,
                        }
                    } else {
                        match documents.update_facts(
                            &current.doc_id,
                            size,
                            &version,
                            modified_at,
                            &observed_identity,
                        ) {
                            Ok(true) => result.indexed += 1,
                            _ => result.skipped += 1,
                        }
                    }
                    continue;
                }
                if !same_file_object(&full, record) {
                    if pending_reconcile.blocks_retirement(&record.root_key, &record.rel_path) {
                        // 该路径仍有待重试的可信身份转换：本轮不做外部替换判定，
                        // 保留原记录/收藏/来源等下一次重放核对后再定。
                        result.skipped += 1;
                        continue;
                    }
                    // 与可信保存串行：拿文件锁后复核数据库记录仍与本次观察到的身份
                    // 一致，再由 store 条件墓碑化；保存已刷新身份的记录绝不误删。
                    let lock =
                        rclaw_tools::files::workspace_file_mutation_lock(&full.to_string_lossy());
                    let _guard = lock.blocking_lock();
                    // codex R9 #16：取得路径锁后重查 pending 队列快照；等待锁期间
                    // 并发保存可能已装入新对象并排队转换，旧快照不得授权退役。
                    if read_pending_reconcile_state(session)
                        .blocks_retirement(&record.root_key, &record.rel_path)
                    {
                        result.skipped += 1;
                        continue;
                    }
                    let current = documents.get(&record.doc_id).ok().flatten();
                    let Some(current) = current else {
                        continue;
                    };
                    if current.file_identity != record.file_identity
                        || current.root_key != record.root_key
                        || current.rel_path != record.rel_path
                    {
                        continue;
                    }
                    if same_file_object(&full, &current) {
                        continue;
                    }
                    match documents.tombstone_if_identity(&current) {
                        Ok(true) => result.scanned += 1,
                        Ok(false) | Err(_) => result.skipped += 1,
                    }
                    continue;
                }
                match verified_file_facts_checked(&full, root, &record.file_identity) {
                    Ok((version, size, modified_at, observed_identity)) => {
                        if version != record.version
                            || size != record.size
                            || record.file_identity != observed_identity
                        {
                            match documents.update_facts_if_identity(
                                &record.doc_id,
                                &record.file_identity,
                                &observed_identity,
                                size,
                                &version,
                                modified_at,
                            ) {
                                Ok(true) => result.indexed += 1,
                                Ok(false) | Err(_) => result.skipped += 1,
                            }
                        }
                    }
                    Err(FileOpenCheckError::IdentityChanged) => {
                        result.skipped += 1;
                    }
                    Err(FileOpenCheckError::Failed(error)) => {
                        if is_confirmed_missing_error(&error) {
                            // codex R10 #24：缺席观察可能已过期；在 file-path 变更锁内
                            // 重新解析当前记录、文件与队列后再退役。
                            if retire_missing_document_locked(
                                session,
                                &record.doc_id,
                                &record.root_key,
                                &record.rel_path,
                            ) {
                                result.missing += 1;
                            } else {
                                result.skipped += 1;
                            }
                        } else {
                            result.skipped += 1;
                        }
                    }
                }
            }
        } else if record.status == "available" {
            let resolve_error = resolve_result.as_ref().err().cloned().unwrap_or_default();
            if is_confirmed_missing_error(&resolve_error) {
                // codex R10 #24：此前误锁根目录且依赖锁前缺席观察；改为在
                // file-path 变更锁内重新核对当前记录、文件与队列后条件退役。
                if retire_missing_document_locked(
                    session,
                    &record.doc_id,
                    &record.root_key,
                    &record.rel_path,
                ) {
                    result.missing += 1;
                } else {
                    result.skipped += 1;
                }
            } else {
                result.skipped += 1;
            }
        }
    }

    // 2) 生成证据补录：file_checkpoint（按行号断点续扫；核对当前文件版本与 after_hash）。
    let rows = session
        .scan_file_checkpoint_batch(state.checkpoint_cursor, 400)
        .map_err(|e| e.to_string())?;
    let more_checkpoints = rows.len() >= 400;
    let mut stopped_checkpoint_budget = false;
    for (row_id, path, after_hash, message_id, channel, chat_id, record_id) in rows {
        'row: {
            let Some(after_hash) = after_hash else {
                break 'row;
            };
            // 历史 checkpoint 路径先做授权根词法检查（Windows 普通/verbatim 归一），
            // 且只在该会话可用的根（共享存储 + 其所属项目）里解析；checkpoint 是
            // 文件工具写入的已验证生成证据，不要求落在约定输出目录。
            let allowed = allowed_roots_cache
                .entry((channel.clone(), chat_id.clone()))
                .or_insert_with(|| {
                    session_allowed_roots(layout, roots, session, &channel, &chat_id)
                })
                .clone();
            let (root, root_key, canon, rel) =
                match resolve_historical_candidate(&path, &allowed, true) {
                    CandidateResolution::Unique(root, root_key, canon, rel) => {
                        (root, root_key, canon, rel)
                    }
                    CandidateResolution::Ambiguous | CandidateResolution::Missing => {
                        result.skipped += 1;
                        break 'row;
                    }
                };
            let lock = rclaw_tools::files::workspace_file_mutation_lock(&canon.to_string_lossy());
            let _guard = lock.blocking_lock();
            // 历史生成边界（codex R8 #14）：路径上有任何历史墓碑（即使同路径
            // 后来出现活跃替换记录）时，旧 checkpoint 不得把当前代次认领为
            // 旧会话生成；仍待重试的可信转换路径也不在此处改动索引（R8 #11）。
            if documents
                .tombstone_any_for_path(&root_key, &rel)
                .unwrap_or(true)
                || read_pending_reconcile_state(session).blocks_retirement(&root_key, &rel)
            {
                result.skipped += 1;
                break 'row;
            }
            let (version, size, modified_at, observed_identity) = match scan_facts_cached(
                &mut state.hash_cache,
                &mut state.hash_budget_spent,
                &canon,
                &root,
            ) {
                Ok(Some(facts)) => facts,
                Ok(None) => {
                    // 预算耗尽：不前进游标，下一批重置预算后从本行继续。
                    stopped_checkpoint_budget = true;
                    break 'row;
                }
                Err(_) => {
                    result.skipped += 1;
                    break 'row;
                }
            };
            if version != after_hash.trim().to_ascii_lowercase() {
                // 历史 checkpoint 与当前文件版本不符：文件已被替换，不能把替换件
                // 归到旧会话产出上。
                result.ambiguous += 1;
                break 'row;
            }
            let origin = rclaw_store::document::NewDocumentOrigin::conversation(
                &channel,
                &chat_id,
                Some(record_id),
                message_id,
            );
            // codex R10 #30：索引读取失败必须 fail-closed（不得折叠成「无记录」后
            // 经 upsert 退役旧记录并把历史来源挂到同路径替换件）。
            let current = match documents.find_by_path(&root_key, &rel) {
                Ok(current) => current,
                Err(_) => {
                    result.skipped += 1;
                    break 'row;
                }
            };
            if let Some(current) = current {
                // codex R10 #31：既有记录缺少对象身份时无法确认代次，历史来源不得
                // 绑定到该记录（也不得把其身份采纳为旧 doc_id）。
                if current.file_identity.is_empty() {
                    result.skipped += 1;
                    break 'row;
                }
                // codex R9 #20：活跃索引对象身份与观察对象不一致时，历史
                // checkpoint 绝不能经 upsert 退役旧记录并把历史来源授予替换件。
                if current.file_identity != observed_identity {
                    result.skipped += 1;
                    break 'row;
                }
                if current.status == "available" && current.version == version {
                    let _ = documents.add_origin(&current.doc_id, &origin);
                    break 'row;
                }
                if current.status == "missing" && current.version != version {
                    result.skipped += 1;
                    break 'row;
                }
            }
            let name = canon
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| rel.clone());
            let ext = normalized_ext(&rel);
            result.scanned += 1;
            match documents.upsert_historical_file_with_identity(
                &root_key,
                &rel,
                &name,
                &ext,
                size,
                &version,
                modified_at,
                &observed_identity,
                &origin,
            ) {
                Ok(_) => result.indexed += 1,
                Err(_) => result.skipped += 1,
            }
        }
        if stopped_checkpoint_budget {
            break;
        }
        state.checkpoint_cursor = row_id;
    }
    state.checkpoint_pending = more_checkpoints || stopped_checkpoint_budget;

    // 3) 外置输出目录补录（按目录栈断点续扫；每批最多 20 个目录 / 200 个文件）。
    if state.output_stack.is_none() {
        state.output_stack = Some(collect_initial_output_dirs(roots));
    }
    let mut processed_dirs = 0usize;
    let mut processed_files = 0usize;
    while processed_dirs < 20 && processed_files < 200 {
        let Some((dir_str, depth, skip)) =
            state.output_stack.as_mut().and_then(|stack| stack.pop())
        else {
            break;
        };
        if depth > 6 {
            continue;
        }
        processed_dirs += 1;
        let dir = PathBuf::from(&dir_str);
        let Some((root_ref, _)) = roots.iter().find(|(root, _)| dir.starts_with(root)) else {
            continue;
        };
        if path_has_redirect(root_ref, &dir) || !dir.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut consumed = skip;
        let mut exhausted = true;
        let mut iter = entries.skip(skip);
        while processed_files < 200 {
            let Some(entry) = iter.next() else {
                exhausted = true;
                break;
            };
            exhausted = false;
            let Ok(entry) = entry else {
                consumed += 1;
                continue;
            };
            consumed += 1;
            processed_files += 1;
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if is_redirect_meta(&meta) {
                continue;
            }
            if meta.is_dir() {
                if let Some(stack) = state.output_stack.as_mut() {
                    stack.push((path.to_string_lossy().into_owned(), depth + 1, 0));
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let Ok(canon) = path.canonicalize() else {
                continue;
            };
            let Some((root, root_key)) = roots.iter().find_map(|(root, key)| {
                canon.starts_with(root).then(|| (root.clone(), key.clone()))
            }) else {
                result.skipped += 1;
                continue;
            };
            if path_has_redirect(&root, &canon) {
                result.skipped += 1;
                continue;
            }
            let Some(rel) = rel_string_under(&root, &canon) else {
                result.skipped += 1;
                continue;
            };
            if !is_registered_deliverable_rel(&rel) {
                continue;
            }
            // codex R10 #34：敏感策略按完整 canonical 路径（含祖先目录）应用于
            // 输出目录补录，项目根位于 secrets 等敏感目录下时不得登记交付物。
            if is_sensitive_doc_path(&canon.to_string_lossy()) {
                continue;
            }
            let lock = rclaw_tools::files::workspace_file_mutation_lock(&canon.to_string_lossy());
            let _guard = lock.blocking_lock();
            let Ok((version, size, modified_at, observed_identity)) =
                verified_file_facts(&canon, &root)
            else {
                result.skipped += 1;
                continue;
            };
            let existing = match documents.find_by_path(&root_key, &rel) {
                Ok(existing) => existing,
                Err(_) => {
                    result.skipped += 1;
                    continue;
                }
            };
            if let Some(current) = &existing {
                if current.version == version
                    && current.status == "available"
                    && current.file_identity == observed_identity
                {
                    continue;
                }
            }
            if read_pending_reconcile_state(session).blocks_retirement(&root_key, &rel) {
                // 待重试的可信身份转换路径（锁内重查，codex R9 #16）：本轮发现不改动
                // 索引（避免把原记录当外部替换退役），等重放核对完成后再由扫描处理。
                result.skipped += 1;
                continue;
            }
            let name = canon
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| rel.clone());
            result.scanned += 1;
            match documents.upsert_file_with_identity(
                &root_key,
                &rel,
                &name,
                &normalized_ext(&rel),
                size,
                &version,
                modified_at,
                &observed_identity,
                None,
                true,
            ) {
                Ok(_) => {
                    result.indexed += 1;
                    if existing.is_none() {
                        result.unknown_origin += 1;
                    }
                }
                Err(_) => result.skipped += 1,
            }
        }
        if !exhausted {
            if let Some(stack) = state.output_stack.as_mut() {
                stack.push((dir_str, depth, consumed));
            }
            break;
        }
    }

    state.output_pending = state
        .output_stack
        .as_ref()
        .is_some_and(|stack| !stack.is_empty());

    // 4) 历史交付链接和工具回执按同一消息游标分批补录，纯工具调用也可能没有正文。
    state.receipts_started = true;
    let history_rows = session
        .scan_assistant_messages_batch(state.history_cursor, 300)
        .map_err(|e| e.to_string())?;
    let more_history = history_rows.len() >= 300;
    let mut stopped_history_budget = false;
    for (message_id, data, channel, chat_id, record_id) in history_rows {
        'row: {
            let Ok(message) = serde_json::from_str::<rclaw_core::Message>(&data) else {
                break 'row;
            };
            let mut text = String::new();
            for block in &message.content {
                if let Some(part) = block.as_text() {
                    text.push_str(part);
                    text.push('\n');
                }
            }
            let receipts =
                output_receipts(session, &channel, &chat_id, record_id, message_id, &message)
                    .map_err(|e| e.to_string())?;
            if text.is_empty() && receipts.is_empty() {
                break 'row;
            }
            let links = extract_delivery_document_candidates(&text);
            let candidates = links.iter().map(|path| (path, None)).chain(
                receipts
                    .iter()
                    .map(|receipt| (&receipt.path, Some(receipt))),
            );
            let start_offset = if state.history_offset_message == message_id {
                state.history_offset
            } else {
                0
            };
            for (candidate_index, (raw, receipt)) in candidates.enumerate() {
                if candidate_index < start_offset {
                    continue;
                }
                let owner = if let Some(receipt) = receipt {
                    let Some(source) =
                        receipt_owner(session, &channel, &chat_id, record_id, receipt.started)
                            .map_err(|e| e.to_string())?
                    else {
                        continue;
                    };
                    Some(source)
                } else {
                    None
                };
                let (source_channel, source_chat) = owner
                    .as_ref()
                    .map(|source| (&source.channel, &source.chat_id))
                    .unwrap_or((&channel, &chat_id));
                let allowed = allowed_roots_cache
                    .entry((source_channel.clone(), source_chat.clone()))
                    .or_insert_with(|| {
                        session_allowed_roots(layout, roots, session, source_channel, source_chat)
                    });
                // 只认约定输出位置，且只在该会话的根里解析。
                match resolve_historical_candidate(raw, allowed, false) {
                    CandidateResolution::Ambiguous => {
                        result.ambiguous += 1;
                    }
                    CandidateResolution::Missing => {}
                    CandidateResolution::Unique(root, root_key, canon, rel) => {
                        let lock = rclaw_tools::files::workspace_file_mutation_lock(
                            &canon.to_string_lossy(),
                        );
                        let _guard = lock.blocking_lock();
                        // 历史提及只是启发式：路径上有任何历史墓碑（含活跃替换
                        // 记录）或仍待重试的身份转换时，不把旧消息绑定到当前
                        // 文件代次（codex R8 #14/#11）。
                        if documents
                            .tombstone_any_for_path(&root_key, &rel)
                            .unwrap_or(true)
                            || read_pending_reconcile_state(session)
                                .blocks_retirement(&root_key, &rel)
                        {
                            continue;
                        }
                        let (version, size, modified_at, observed_identity) =
                            match scan_facts_cached(
                                &mut state.hash_cache,
                                &mut state.hash_budget_spent,
                                &canon,
                                &root,
                            ) {
                                Ok(Some(facts)) => facts,
                                Ok(None) => {
                                    stopped_history_budget = true;
                                    state.history_offset_message = message_id;
                                    state.history_offset = candidate_index;
                                    break 'row;
                                }
                                Err(_) => continue,
                            };
                        let name = canon
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| rel.clone());
                        // 历史文本只有在同一会话、同一条消息存在绑定该版本的
                        // 已核对该写入记录时才能作为来源（codex R8 #14：按具体
                        // 消息核对，不能用会话内任意时间点的 checkpoint 把当前
                        // 文件代次挂到旧消息上）；否则只做无来源发现，避免把
                        // 随口提及/警告或后来被替换的当前文件挂到旧会话名下。
                        if let Some(receipt) = receipt {
                            if !matches_output_receipt(
                                receipt,
                                &root,
                                &canon,
                                &version,
                                modified_at,
                                &observed_identity,
                            ) {
                                continue;
                            }
                        }
                        let verified = receipt.is_none()
                            && session
                                .checkpoint_verified_for_message(
                                    record_id, message_id, &version, &root_key, &rel,
                                )
                                .unwrap_or(false);
                        let origin = verified.then(|| {
                            rclaw_store::document::NewDocumentOrigin::conversation(
                                &channel,
                                &chat_id,
                                Some(record_id),
                                Some(message_id),
                            )
                        });
                        // codex R10 #30：索引读取失败必须 fail-closed，不得折叠成
                        // 「无记录」后经 upsert 退役旧记录并把历史来源给替换件。
                        let current = match documents.find_by_path(&root_key, &rel) {
                            Ok(current) => current,
                            Err(_) => {
                                result.skipped += 1;
                                continue;
                            }
                        };
                        if let Some(current) = current {
                            // codex R10 #31：既有记录缺少对象身份时无法确认代次，
                            // 历史来源不得绑定到该记录，也不得采纳身份到旧 doc_id。
                            if current.file_identity.is_empty() {
                                result.skipped += 1;
                                continue;
                            }
                            // codex R9 #20：活跃索引身份与观察对象不同：拒绝历史
                            // 来源并跳过，不得 upsert 退役旧记录后把来源给替换件。
                            if current.file_identity != observed_identity {
                                result.skipped += 1;
                                continue;
                            }
                            if current.status == "available"
                                && current.version == version
                                && (owner.is_none() || current.modified_at == modified_at)
                            {
                                if let Some(origin) = origin.as_ref() {
                                    let _ = documents.add_origin(&current.doc_id, origin);
                                } else if let Some(source) = owner.as_ref() {
                                    documents
                                        .note_display_source(&current, source.row_id)
                                        .map_err(|e| e.to_string())?;
                                }
                                continue;
                            }
                            if current.status == "missing" {
                                continue;
                            }
                        }
                        result.scanned += 1;
                        let upserted = match origin.as_ref() {
                            Some(origin) => documents.upsert_historical_file_with_identity(
                                &root_key,
                                &rel,
                                &name,
                                &normalized_ext(&rel),
                                size,
                                &version,
                                modified_at,
                                &observed_identity,
                                origin,
                            ),
                            None => documents.upsert_file_with_identity(
                                &root_key,
                                &rel,
                                &name,
                                &normalized_ext(&rel),
                                size,
                                &version,
                                modified_at,
                                &observed_identity,
                                None,
                                true,
                            ),
                        };
                        match upserted {
                            Ok(record) => {
                                if let Some(source) = owner.as_ref() {
                                    documents
                                        .note_display_source(&record, source.row_id)
                                        .map_err(|e| e.to_string())?;
                                }
                                result.indexed += 1;
                            }
                            Err(_) => result.skipped += 1,
                        }
                    }
                }
            }
        }
        if stopped_history_budget {
            break;
        }
        state.history_offset_message = 0;
        state.history_offset = 0;
        state.history_cursor = message_id;
    }
    if !stopped_history_budget && !more_history {
        state.history_offset_message = 0;
        state.history_offset = 0;
    }
    state.history_pending = more_history || stopped_history_budget;

    // 5) 同步附件只读引用（仅助手消息交付的文档类附件；按来源会话/记录/消息/原始
    //    路径与对象 blob 建键，避免把同一 blob 的不同引用混为一条，也避免同步附件
    //    从 remote 变 local 换落点后身份变化导致隐藏记录复活）。
    if let Some(engine) = sync {
        if !state.sync_enabled_seen {
            state.sync_enabled_seen = true;
            state.sync_pending = true;
        }
        let session_rows = session
            .scan_sessions_batch(state.sync_cursor, 8)
            .map_err(|e| e.to_string())?;
        if let Some(last) = session_rows.last() {
            state.sync_cursor = last.0;
        }
        state.sync_pending = session_rows.len() >= 8;
        for (sid, channel, chat_id) in session_rows {
            let Ok(items) = engine.attachments(&channel, &chat_id) else {
                continue;
            };
            for item in items {
                if item.kind != "file" {
                    continue;
                }
                let ext = normalized_ext(&item.path);
                if !is_deliverable_ext(&ext) {
                    continue;
                }
                let role_row = session.message_role_ts(item.message_id).ok().flatten();
                let Some((role, ts)) = role_row else {
                    continue;
                };
                if role != "assistant" {
                    continue;
                }
                let name = Path::new(&item.path)
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_else(|| item.path.clone());
                // 敏感判据按共享政策同时看文件名与全部标识路径（codex R7 #15 / R9 #25）：
                // 实际本地落点 item.rel_path / item.local_path 同样不能绕过。
                if is_sensitive_doc_name(&name)
                    || sync_ref_item_is_sensitive(
                        &item.path,
                        item.rel_path.as_deref(),
                        item.local_path.as_deref(),
                    )
                {
                    continue;
                }
                // 不可变来源身份：会话行 + 原始附件路径 + 消息行；不随本机是否已下载
                //（rel_path/local 落点变化）改变。
                let sync_path = format!("{}\u{1f}{}\u{1f}{}", sid, item.message_id, item.path);
                let origin = rclaw_store::document::NewDocumentOrigin::conversation(
                    &channel,
                    &chat_id,
                    Some(sid),
                    Some(item.message_id),
                );
                if documents
                    .upsert_sync_ref(
                        &item.blob,
                        &name,
                        &ext,
                        item.size as i64,
                        ts.saturating_mul(1000),
                        &channel,
                        &chat_id,
                        &sync_path,
                        Some(&origin),
                    )
                    .is_ok()
                {
                    result.indexed += 1;
                }
            }
        }
    } else {
        // 同步引擎未启用：清掉可能残留的 sync_pending（否则后台扫描永远认为还有
        // 工作、轮询空转）；引擎重新启用后由 sync_enabled_seen=false 触发恢复。
        state.sync_enabled_seen = false;
        state.sync_pending = false;
    }

    state.result.pending =
        scan_state_pending(state) || (sync.is_some() && !state.sync_enabled_seen);
    Ok(())
}

#[derive(Debug, serde::Serialize)]
pub struct DocumentOpenDto {
    pub doc_id: String,
    pub name: String,
    pub ext: String,
    pub kind: String,
    pub size: i64,
    pub version: String,
    pub editable: bool,
    pub readonly: bool,
    pub open_id: String,
    pub rel_path: String,
    pub root_key: String,
    pub reader_kind: String,
    pub origin_label: String,
    pub favorite: bool,
}

struct SyncRefParts {
    blob: String,
    channel: String,
    chat: String,
    path: String,
    message_id: Option<i64>,
}

fn sync_ref_parts(record: &DocumentRecord) -> Result<SyncRefParts, String> {
    let blob = record
        .sync_blob
        .clone()
        .filter(|value| !value.is_empty())
        .or_else(|| (record.kind == "sync_ref").then(|| record.rel_path.clone()))
        .ok_or_else(|| "同步引用缺少对象标识".to_string())?;
    let channel = record
        .sync_channel
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "desktop".to_string());
    let chat = record
        .sync_chat
        .clone()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "同步引用缺少来源会话".to_string())?;
    let raw_path = record
        .sync_path
        .clone()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| record.name.clone());
    let mut fields = raw_path.splitn(3, '\u{1f}');
    let (path, message_id) = match (fields.next(), fields.next(), fields.next()) {
        (Some(_sid), Some(mid), Some(path)) if !path.is_empty() => {
            (path.to_string(), mid.parse::<i64>().ok())
        }
        _ => (raw_path, None),
    };
    Ok(SyncRefParts {
        blob,
        channel,
        chat,
        path,
        message_id,
    })
}

struct SyncRefTarget {
    blob: String,
    channel: String,
    chat: String,
    path: String,
    rel_path: Option<String>,
    state: String,
    size: u64,
}

fn resolve_sync_ref_target(
    engine: &rclaw_sync::SyncEngine,
    record: &DocumentRecord,
) -> Result<SyncRefTarget, String> {
    // codex R9 #25：同步引用操作必须同时校验存储标识路径与实际解析出的
    // item.path / item.rel_path / item.local_path，任一命中敏感政策即拒绝。
    if record_is_sensitive(record) {
        return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
    }
    let parts = sync_ref_parts(record)?;
    if is_sensitive_doc_path(&parts.path) {
        return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
    }
    let items = engine
        .attachments_of(&parts.channel, &parts.chat, &parts.blob)
        .map_err(|e| format!("读取同步附件清单失败: {e}"))?;
    // 必须精确匹配同一来源路径 + 同一对象 blob（有消息行绑定时再核对消息 id）；
    // 不得回退到任意 blob 或首项，否则同名/同字节的不同附件会被张冠李戴。
    let matches: Vec<_> = items
        .iter()
        .filter(|item| {
            (item.kind == "file" || item.kind == "artifact")
                && item.blob == parts.blob
                && (item.path == parts.path
                    || item.rel_path.as_deref() == Some(parts.path.as_str()))
                && parts
                    .message_id
                    .is_none_or(|message_id| item.message_id == message_id)
        })
        .collect();
    if matches.is_empty() {
        return Err("同步附件登记不存在或已过期".to_string());
    }
    if matches.iter().any(|item| {
        sync_ref_item_is_sensitive(
            &item.path,
            item.rel_path.as_deref(),
            item.local_path.as_deref(),
        )
    }) {
        return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
    }
    let item = matches
        .into_iter()
        .next()
        .cloned()
        .ok_or_else(|| "同步附件登记不存在或已过期".to_string())?;
    Ok(SyncRefTarget {
        blob: parts.blob,
        channel: parts.channel,
        chat: parts.chat,
        path: item.path.clone(),
        rel_path: item.rel_path.clone(),
        state: item.state.to_string(),
        size: item.size,
    })
}

fn sync_ref_state_error(state: &str) -> String {
    match state {
        "remote" | "asked" => "同步附件尚未下载到本机，请先在会话附件区下载后再打开".to_string(),
        "gone" | "lost" => "同步空间已无法提供该附件".to_string(),
        "missing" => "同步附件已丢失".to_string(),
        "changed" => "本机同名文件已被改写，不能作为只读同步引用打开".to_string(),
        _ => "同步附件当前状态不可用".to_string(),
    }
}

fn stream_sync_ref_to_writer(
    engine: &rclaw_sync::SyncEngine,
    record: &DocumentRecord,
    limit: u64,
    writer: &mut dyn std::io::Write,
) -> Result<(), String> {
    let target = resolve_sync_ref_target(engine, record)?;
    if target.size > limit {
        return Err("同步附件超过大小上限".to_string());
    }
    match target.state.as_str() {
        "local" => {
            let rel = target
                .rel_path
                .clone()
                .unwrap_or_else(|| target.path.clone());
            // codex R9 #25：真正交给引擎读取的本地落点（rel_path，缺省为 path）
            // 必须在流式读取前再按共享敏感政策核对一遍。
            if is_sensitive_doc_path(&rel) || is_sensitive_doc_path(&target.path) {
                return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
            }
            engine.stream_attachment_to_writer(
                &target.channel,
                &target.chat,
                &target.blob,
                &rel,
                limit,
                writer,
            )
        }
        "cached" => engine.stream_cached_blob_to_writer(&target.blob, limit, writer),
        other => Err(sync_ref_state_error(other)),
    }
}

struct SyncHashWriter<'a> {
    inner: &'a mut std::fs::File,
    hasher: Sha256,
    total: u64,
}

impl std::io::Write for SyncHashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.total = self.total.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

const SYNC_STREAM_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// 流式写入已打开的独占目标文件并同步；成功返回 (sha256 hex, bytes)。
fn stream_sync_ref_into_file(
    engine: &rclaw_sync::SyncEngine,
    record: &DocumentRecord,
    limit: u64,
    file: &mut std::fs::File,
) -> Result<(String, u64), String> {
    let (streamed, total, digest) = {
        let mut writer = SyncHashWriter {
            inner: file,
            hasher: Sha256::new(),
            total: 0,
        };
        let streamed = stream_sync_ref_to_writer(engine, record, limit, &mut writer);
        let total = writer.total;
        let digest: String = writer
            .hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        (streamed, total, digest)
    };
    streamed?;
    file.sync_all()
        .map_err(|e| format!("同步目标文件失败: {e}"))?;
    Ok((digest, total))
}

fn read_sync_ref_bytes_with_engine(
    engine: Option<&rclaw_sync::SyncEngine>,
    record: &DocumentRecord,
    limit: u64,
) -> Result<Vec<u8>, String> {
    let engine = engine.ok_or("多端同步未启用，无法读取同步引用")?;
    let target = resolve_sync_ref_target(engine, record)?;
    if target.size > limit {
        return Err("同步附件超过读取大小上限".to_string());
    }
    let from_bytes = |bytes: rclaw_sync::AttachmentBytes| -> Result<Vec<u8>, String> {
        match bytes {
            rclaw_sync::AttachmentBytes::Bytes(bytes) => Ok(bytes),
            rclaw_sync::AttachmentBytes::TooLarge => Err("同步附件超过读取大小上限".to_string()),
            rclaw_sync::AttachmentBytes::Rejected => {
                Err("同步附件内容与登记不一致（可能已被改写或路径不安全）".to_string())
            }
            rclaw_sync::AttachmentBytes::Failed => Err("同步附件暂时不可读取".to_string()),
            rclaw_sync::AttachmentBytes::Unverifiable => {
                Err("无法核对同步附件内容，已拒绝读取".to_string())
            }
        }
    };
    match target.state.as_str() {
        "local" => {
            let rel = target
                .rel_path
                .clone()
                .unwrap_or_else(|| target.path.clone());
            if is_sensitive_doc_path(&rel) || is_sensitive_doc_path(&target.path) {
                return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
            }
            from_bytes(engine.read_attachment_bytes(
                &target.channel,
                &target.chat,
                &target.blob,
                &rel,
                limit,
            ))
        }
        "cached" => from_bytes(engine.read_cached_blob_bytes(&target.blob, limit)),
        other => Err(sync_ref_state_error(other)),
    }
}

fn read_sync_ref_bytes(
    state: &AppState,
    record: &DocumentRecord,
    limit: u64,
) -> Result<Vec<u8>, String> {
    let engine = state.sync();
    read_sync_ref_bytes_with_engine(engine.as_ref(), record, limit)
}

/// 从同一打开句柄读取并计算版本（读取上限 + 句柄路径/对象身份核对）。
fn read_verified_file_bytes_checked(
    full: &Path,
    root: &Path,
    limit: u64,
    expected_identity: &str,
) -> Result<(Vec<u8>, String, i64, i64, String), FileOpenCheckError> {
    let (file, identity) = open_regular_checked(full, root, expected_identity)?;
    let meta = file
        .metadata()
        .map_err(|e| FileOpenCheckError::Failed(e.to_string()))?;
    if meta.len() > limit {
        return Err(FileOpenCheckError::Failed(
            "文档超过内置读取大小上限".to_string(),
        ));
    }
    let modified_at = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let mut reader = file.take(limit.saturating_add(1));
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .map_err(|e| FileOpenCheckError::Failed(e.to_string()))?;
    if bytes.len() as u64 > limit {
        return Err(FileOpenCheckError::Failed(
            "文档超过内置读取大小上限".to_string(),
        ));
    }
    let version = super::doc_sha256_hex(&bytes);
    let size = bytes.len() as i64;
    Ok((bytes, version, size, modified_at, identity))
}

fn hash_regular_handle(file: &std::fs::File) -> Result<String, String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut clone = file.try_clone().map_err(|e| e.to_string())?;
    clone.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = clone.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(windows)]
fn delete_verified_file(
    root: &Path,
    rel_path: &str,
    expected_version: &str,
    expected_identity: &str,
) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn SetFileInformationByHandle(
            handle: *mut core::ffi::c_void,
            class: u32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
    }
    let canon = revalidate_locked_path(root, rel_path, expected_identity)?;
    let wide: Vec<u16> = canon
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0x8000_0000 | 0x0001_0000, // GENERIC_READ | DELETE
            0x0000_0001,               // FILE_SHARE_READ：拒绝并发写者/删除者
            std::ptr::null_mut(),
            3,           // OPEN_EXISTING
            0x0020_0000, // FILE_FLAG_OPEN_REPARSE_POINT
            std::ptr::null_mut(),
        )
    };
    if handle == (-1isize) as *mut core::ffi::c_void {
        return Err("无法打开待删除文件（可能正被写入或被替换）".to_string());
    }
    let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || is_redirect_meta(&meta) {
        return Err("删除目标不是普通文件".to_string());
    }
    let real = super::handle_path(&file)
        .map(super::normalize_handle_path)
        .ok_or_else(|| "无法核对删除目标真实路径".to_string())?;
    if !super::same_path_key(&real, &canon) {
        return Err("删除目标在确认前被替换，已取消".to_string());
    }
    if expected_identity.is_empty()
        || rclaw_store::document::file_object_identity_from_handle(&file) != expected_identity
    {
        return Err("无法核对原文件身份，已取消删除".to_string());
    }
    if hash_regular_handle(&file)? != expected_version.trim().to_ascii_lowercase() {
        return Err("文件版本已变化，请重新打开后再确认删除".to_string());
    }
    #[repr(C)]
    struct FileDispositionInfo {
        delete_file: u8,
    }
    let info = FileDispositionInfo { delete_file: 1 };
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as _,
            4, // FileDispositionInfo
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<FileDispositionInfo>() as u32,
        )
    };
    if ok == 0 {
        return Err("删除源文件失败（索引与收藏已保留）".to_string());
    }
    drop(file);
    Ok(())
}

/// 身份核对通过后经独占隔离目录删除（codex R8 #1）：不再把随机名隔离文件
/// 放在用户可写目录里再做 stat+unlink；具体移入私有隔离目录、隔离内核对身份
/// 与删除由 unlink_owned_handle_bound 完成，无法确立独占所有权时保留对象。
fn quarantine_and_delete_owned(path: &Path, expected_identity: &str) {
    if expected_identity.is_empty() || file_identity_at(path) != expected_identity {
        return;
    }
    let _ = unlink_owned_handle_bound(path, expected_identity);
}

#[cfg(not(windows))]
fn delete_verified_file(
    root: &Path,
    rel_path: &str,
    expected_version: &str,
    expected_identity: &str,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let canon = revalidate_locked_path(root, rel_path, expected_identity)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    use std::os::unix::fs::OpenOptionsExt as _;
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options
        .open(&canon)
        .map_err(|e| format!("打开待删除文件失败: {e}"))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || is_redirect_meta(&meta) {
        return Err("删除目标不是普通文件".to_string());
    }
    let real = super::handle_path(&file)
        .map(super::normalize_handle_path)
        .ok_or_else(|| "无法核对删除目标真实路径".to_string())?;
    if !super::same_path_key(&real, &canon) {
        return Err("删除目标在确认前被替换，已取消".to_string());
    }
    let dev_ino = format!("{}:{}", meta.dev(), meta.ino());
    if expected_identity != dev_ino {
        return Err("文件对象已被替换，已取消删除".to_string());
    }
    let expected = expected_version.trim().to_ascii_lowercase();
    if hash_regular_handle(&file)? != expected {
        return Err("文件版本已变化，请重新打开后再确认删除".to_string());
    }
    // 保持核验句柄存活至隔离完成，防止原对象释放后 inode 被复用。
    quarantine_delete_verified(&canon, &dev_ino, Some(&expected)).map_err(|error| {
        if error.contains("修改或替换") {
            "删除目标在确认期间被修改或替换，已取消删除并保留原对象".to_string()
        } else if error.contains("身份与核对值不符") {
            "文件对象已被替换，已取消删除".to_string()
        } else {
            format!("{error}（索引与收藏已保留）")
        }
    })
}

#[cfg(not(target_os = "android"))]
fn open_external_platform(path: &Path) -> Result<(), String> {
    let mut command;
    #[cfg(target_os = "windows")]
    {
        let shell_path = path.to_string_lossy().to_string();
        command = std::process::Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", &shell_path]);
    }
    #[cfg(target_os = "macos")]
    {
        command = std::process::Command::new("open");
        command.arg(path);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        command = std::process::Command::new("xdg-open");
        command.arg(path);
    }
    let mut child = command.spawn().map_err(|e| format!("打开文档失败: {e}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "系统打开程序拒绝了该文件（退出状态 {}）",
                    status
                        .code()
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "signal".to_string())
                ));
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Ok(None) => {
                // 某些平台的启动器会与查看器同生命周期驻留（xdg-open 等）：超过
                // 等待窗口仍存活说明请求已受理，不能 kill 掉它并删除快照；保留
                // 快照，由用户显式清理。
                return Ok(());
            }
            Err(error) => return Err(format!("等待系统打开结果失败: {error}")),
        }
    }
}

static ISSUED_STAGING_DIRS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, (String, String)>>,
> = std::sync::OnceLock::new();

fn issued_staging_dirs(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, (String, String)>> {
    ISSUED_STAGING_DIRS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

struct StagingDirGuard {
    dir: Option<PathBuf>,
    identity: String,
    /// 已确认归属本次操作的暂存文件（路径 + 对象身份）：Drop 只按身份逐个删除
    /// 仍属于我们的文件，绝不 remove_dir_all 整个目录（目录里可能已被换入他方
    /// 对象，所有权核对失败时保留它）。
    owned_files: Vec<(PathBuf, String)>,
}

impl StagingDirGuard {
    fn new(dir: PathBuf) -> Self {
        let identity = rclaw_store::document::directory_object_identity(&dir);
        Self {
            dir: Some(dir),
            identity,
            owned_files: Vec::new(),
        }
    }
    fn track_file(&mut self, path: &Path, identity: &str) {
        if !identity.is_empty() {
            self.owned_files
                .push((path.to_path_buf(), identity.to_string()));
        }
    }
    fn disarm(&mut self) {
        self.dir = None;
        self.owned_files.clear();
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            for (path, identity) in std::mem::take(&mut self.owned_files) {
                quarantine_and_delete_owned(&path, &identity);
            }
            // 只移除仍是我们创建且已经空掉的目录；尚有未验证/他方对象时 remove_dir
            // 失败并保留现场，绝不递归删除。
            if !self.identity.is_empty()
                && rclaw_store::document::directory_object_identity(&dir) == self.identity
            {
                let _ = std::fs::remove_dir(&dir);
            }
        }
    }
}

enum DocReconcileOutcome {
    Updated(Box<DocumentRecord>),
    Removed(String),
}

/// 打开/读取遇到对象身份不符时，按与可信保存/扫描相同的规范路径锁串行复核：
/// 重新读取记录；保存已刷新身份则用新记录重试；仍确认外部替换才条件墓碑化。
/// 存储错误直接向上传播（不伪装成 Updated 造成无限重试）；只有观察到记录实际
/// 变化才返回 Updated 让调用方重试。
async fn reconcile_doc_identity(
    session: rclaw_store::SessionStore,
    roots: Vec<(PathBuf, String)>,
    id: String,
    snapshot: DocumentRecord,
    lock_path: PathBuf,
) -> Result<DocReconcileOutcome, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<DocReconcileOutcome, String> {
        let lock = rclaw_tools::files::workspace_file_mutation_lock(&lock_path.to_string_lossy());
        let _guard = lock.blocking_lock();
        let docs = session.documents();
        let pending_reconcile = read_pending_reconcile_state(&session);
        let Some(current) = docs.get(&id).map_err(|e| e.to_string())? else {
            return Ok(DocReconcileOutcome::Removed("文档不存在".to_string()));
        };
        if current.status != "available" {
            return Ok(DocReconcileOutcome::Removed(
                "文档已删除或待核对，请在文档页重新扫描".to_string(),
            ));
        }
        if current.file_identity != snapshot.file_identity
            || current.root_key != snapshot.root_key
            || current.rel_path != snapshot.rel_path
        {
            // 可信保存/扫描已刷新同一条记录：用新身份重试，绝不拿旧快照删它。
            return Ok(DocReconcileOutcome::Updated(Box::new(current)));
        }
        let Some((root, _)) = roots.iter().find(|(_, key)| key == &current.root_key) else {
            return Err("文档所在项目目录未授权或已失效".to_string());
        };
        match resolve_doc_file(&current) {
            Ok(full) => match open_regular_checked(&full, root, &current.file_identity) {
                Ok(_) => Ok(DocReconcileOutcome::Updated(Box::new(current))),
                Err(FileOpenCheckError::IdentityChanged) => {
                    if pending_reconcile.blocks_retirement(&current.root_key, &current.rel_path) {
                        return Err("文档索引仍有待核对的身份更新，请稍后重试".to_string());
                    }
                    match docs.tombstone_if_identity(&current) {
                        Ok(true) => Ok(DocReconcileOutcome::Removed(
                            "文件对象已被外部替换，旧文档身份已失效；请重新扫描文档列表"
                                .to_string(),
                        )),
                        Ok(false) => {
                            let next = docs.get(&id).map_err(|e| e.to_string())?;
                            match next {
                                Some(next) if next.status == "available" => {
                                    let changed = next.file_identity != current.file_identity
                                        || next.root_key != current.root_key
                                        || next.rel_path != current.rel_path;
                                    if changed {
                                        Ok(DocReconcileOutcome::Updated(Box::new(next)))
                                    } else {
                                        Err("文档身份核对冲突，请稍后重试".to_string())
                                    }
                                }
                                _ => Ok(DocReconcileOutcome::Removed(
                                    "文档已删除或待核对，请在文档页重新扫描".to_string(),
                                )),
                            }
                        }
                        Err(error) => Err(format!("更新文档索引失败: {error}")),
                    }
                }
                Err(FileOpenCheckError::Failed(error)) => {
                    if is_confirmed_missing_error(&error) {
                        if pending_reconcile.blocks_retirement(&current.root_key, &current.rel_path)
                        {
                            return Err("文档索引仍有待核对的身份更新，请稍后重试".to_string());
                        }
                        match docs.set_status_if_identity(&id, &current.file_identity, "missing") {
                            Ok(true) => Ok(DocReconcileOutcome::Removed(error)),
                            Ok(false) => {
                                let next = docs.get(&id).map_err(|e| e.to_string())?;
                                match next {
                                    Some(next) if next.status == "available" => {
                                        let changed = next.file_identity != current.file_identity
                                            || next.root_key != current.root_key
                                            || next.rel_path != current.rel_path;
                                        if changed {
                                            Ok(DocReconcileOutcome::Updated(Box::new(next)))
                                        } else {
                                            Err(error)
                                        }
                                    }
                                    _ => Ok(DocReconcileOutcome::Removed(error)),
                                }
                            }
                            Err(error) => Err(format!("更新文档索引失败: {error}")),
                        }
                    } else {
                        Err(error)
                    }
                }
            },
            Err(error) => {
                if is_confirmed_missing_error(&error) {
                    if pending_reconcile.blocks_retirement(&current.root_key, &current.rel_path) {
                        return Err("文档索引仍有待核对的身份更新，请稍后重试".to_string());
                    }
                    match docs.set_status_if_identity(&id, &current.file_identity, "missing") {
                        Ok(true) => Ok(DocReconcileOutcome::Removed(error)),
                        Ok(false) => {
                            let next = docs.get(&id).map_err(|e| e.to_string())?;
                            match next {
                                Some(next) if next.status == "available" => {
                                    let changed = next.file_identity != current.file_identity
                                        || next.root_key != current.root_key
                                        || next.rel_path != current.rel_path;
                                    if changed {
                                        Ok(DocReconcileOutcome::Updated(Box::new(next)))
                                    } else {
                                        Err(error)
                                    }
                                }
                                _ => Ok(DocReconcileOutcome::Removed(error)),
                            }
                        }
                        Err(error) => Err(format!("更新文档索引失败: {error}")),
                    }
                } else {
                    Err(error)
                }
            }
        }
    })
    .await
    .map_err(|e| format!("核对文档身份任务失败: {e}"))?
}

/// 打开文档：绑定当前授权根/路径/版本，返回阅读目标与一次性打开事件 id。
#[tauri::command]
pub async fn document_open(
    state: State<'_, AppState>,
    id: String,
) -> Result<DocumentOpenDto, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    reconcile_pending_documents(session.clone()).await?;
    let roots = authorized_roots(&state);
    let docs = session.documents();
    let mut record = docs.get(&id).map_err(|e| e.to_string())?.ok_or_else(|| {
        if docs.tombstone_for_doc_id(&id).ok().flatten().is_some() {
            "文档已删除（源文件已移除）".to_string()
        } else {
            "文档不存在（可能已被移出列表）".to_string()
        }
    })?;
    if record.status != "available" {
        return Err("文档已删除或待核对，请在文档页重新扫描".to_string());
    }
    if record_is_sensitive(&record) {
        return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
    }
    let ext = if record.ext.is_empty() {
        normalized_ext(&record.name)
    } else {
        record.ext.clone()
    };
    let origins = docs.list_origins(&id).unwrap_or_default();
    if record.kind == "sync_ref" {
        // 只读同步引用：必须能取到已核对的本地/缓存快照。
        let engine = state.sync().ok_or("多端同步未启用，无法打开同步引用")?;
        let target = resolve_sync_ref_target(&engine, &record)?;
        if !matches!(target.state.as_str(), "local" | "cached") {
            return Err("同步附件尚未下载到本机，请先在会话附件区下载后再打开".to_string());
        }
        let editable = false;
        let reader_kind = if is_text_ext(&ext) && record.size as u64 > MEDIA_MAX_BYTES {
            "external".to_string()
        } else {
            reader_kind_of(&ext).to_string()
        };
        return Ok(DocumentOpenDto {
            doc_id: record.doc_id,
            name: record.name,
            ext: ext.clone(),
            kind: record.kind,
            size: record.size,
            version: record.version,
            editable,
            readonly: true,
            open_id: format!("open-{}", rclaw_sync::ids::random_hex::<10>()),
            rel_path: record.rel_path,
            root_key: record.root_key,
            reader_kind,
            origin_label: origin_label(primary_origin(&origins), Some(&session)),
            favorite: record.favorite,
        });
    }
    if record.kind != "file" {
        return Err("不支持的文档对象类型".to_string());
    }
    let resolved_full: Option<PathBuf>;
    loop {
        if record.status != "available" {
            return Err("文档已删除或待核对，请在文档页重新扫描".to_string());
        }
        if !root_is_authorized(&roots, &record.root_key) {
            return Err("文档所在项目目录未授权或已失效".to_string());
        }
        let Some(root) = roots
            .iter()
            .find(|(_, key)| key == &record.root_key)
            .map(|(root, _)| root.clone())
        else {
            return Err("文档所在项目目录未授权或已失效".to_string());
        };
        let full = match resolve_doc_file(&record) {
            Ok(full) => full,
            Err(error) => {
                if is_confirmed_missing_error(&error) {
                    // codex R10 #24：锁内重新核对当前记录、文件缺席与待核对队列后再退役。
                    let _ = retire_missing_document_locked(
                        &session,
                        &id,
                        &record.root_key,
                        &record.rel_path,
                    );
                }
                return Err(error);
            }
        };
        if !same_file_object(&full, &record) {
            match reconcile_doc_identity(
                session.clone(),
                roots.clone(),
                id.clone(),
                record.clone(),
                full,
            )
            .await?
            {
                DocReconcileOutcome::Updated(next) => {
                    record = *next;
                    continue;
                }
                DocReconcileOutcome::Removed(message) => return Err(message),
            }
        }
        let (version, size, modified_at, observed_identity) =
            match verified_file_facts_checked(&full, &root, &record.file_identity) {
                Ok(facts) => facts,
                Err(FileOpenCheckError::IdentityChanged) => {
                    match reconcile_doc_identity(
                        session.clone(),
                        roots.clone(),
                        id.clone(),
                        record.clone(),
                        full,
                    )
                    .await?
                    {
                        DocReconcileOutcome::Updated(next) => {
                            record = *next;
                            continue;
                        }
                        DocReconcileOutcome::Removed(message) => return Err(message),
                    }
                }
                Err(FileOpenCheckError::Failed(error)) => {
                    if is_confirmed_missing_error(&error) {
                        let _ = retire_missing_document_locked(
                            &session,
                            &id,
                            &record.root_key,
                            &record.rel_path,
                        );
                    }
                    return Err(error);
                }
            };
        // codex R10 #31：历史 checkpoint 的同路径 + 同内容摘要不是代次专属证据，
        // 无法区分原件与同内容替换件；既有可信记录缺少对象身份时一律 fail-closed
        // 要求重新扫描（扫描会退役旧代次并分配全新不可信身份），绝不把替换对象
        // 采纳到原 doc_id 继承旧来源/编辑信任。
        if record.file_identity.is_empty() {
            let trusted = record_is_trusted_document(&docs, &record)?;
            if trusted {
                return Err("文档对象身份尚未核对或已变化，请先重新扫描文档列表".to_string());
            }
        }
        if record.version != version
            || record.size != size
            || record.file_identity.is_empty()
            || record.file_identity != observed_identity
        {
            let updated = if record.file_identity.is_empty() {
                docs.update_facts(&id, size, &version, modified_at, &observed_identity)
            } else {
                docs.update_facts_if_identity(
                    &id,
                    &record.file_identity,
                    &observed_identity,
                    size,
                    &version,
                    modified_at,
                )
            };
            let _ = updated;
            record.version = version;
            record.size = size;
            record.modified_at = modified_at;
        }
        resolved_full = Some(full);
        break;
    }
    let reader_kind = if is_text_ext(&ext) && record.size as u64 > MEDIA_MAX_BYTES {
        "external".to_string()
    } else {
        reader_kind_of(&ext).to_string()
    };
    // 原子保存能力必须在已校验的文档父目录探测：项目根只读但子目录可写、或
    // 嵌套挂载不支持交换时，根目录探测会给出相反结论。
    let probe_dir = resolved_full
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(&record.root_key));
    let edit_trusted = docs.edit_trusted(&record.doc_id).unwrap_or(false);
    let editable = reader_kind != "external"
        && is_text_ext(&ext)
        && !record_is_sensitive(&record)
        && !record.file_identity.is_empty()
        && (!origins.is_empty() || edit_trusted)
        && platform_atomic_save_supported(&probe_dir);
    Ok(DocumentOpenDto {
        doc_id: record.doc_id,
        name: record.name,
        ext: ext.clone(),
        kind: record.kind,
        size: record.size,
        version: record.version,
        editable,
        readonly: !editable,
        open_id: format!("open-{}", rclaw_sync::ids::random_hex::<10>()),
        rel_path: record.rel_path,
        root_key: record.root_key,
        reader_kind,
        origin_label: origin_label(primary_origin(&origins), Some(&session)),
        favorite: record.favorite,
    })
}

#[derive(Debug, serde::Serialize)]
pub struct DocumentReadDto {
    pub doc_id: String,
    pub name: String,
    pub ext: String,
    pub kind: String,
    pub mime: String,
    pub base64: String,
    pub version: String,
    pub size: i64,
    pub editable: bool,
    pub readonly: bool,
    pub text: bool,
    pub newline: Option<String>,
    pub open_id: String,
    pub favorite: bool,
}

/// 读取文档内容（内置阅读器取数；文本可编辑性由字节是否为严格 UTF-8 且无 NUL 决定）。
#[tauri::command]
pub async fn document_read(
    state: State<'_, AppState>,
    id: String,
) -> Result<DocumentReadDto, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    reconcile_pending_documents(session.clone()).await?;
    let roots = authorized_roots(&state);
    let docs = session.documents();
    let mut record = docs
        .get(&id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "文档不存在".to_string())?;
    if record.status != "available" {
        return Err("文档已删除或待核对".to_string());
    }
    if record_is_sensitive(&record) {
        return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
    }
    let ext = if record.ext.is_empty() {
        normalized_ext(&record.name)
    } else {
        record.ext.clone()
    };
    let reader_kind = reader_kind_of(&ext);
    if reader_kind == "external" {
        return Err("该格式暂不支持内置预览，请使用系统打开".to_string());
    }
    let (bytes, version, size, modified_at, editable, newline) = if record.kind == "sync_ref" {
        let bytes = read_sync_ref_bytes(&state, &record, MEDIA_MAX_BYTES)?;
        let text = reader_kind == "text";
        let newline = text.then(|| {
            if bytes.windows(2).any(|pair| pair == b"\r\n") {
                "crlf".to_string()
            } else {
                "lf".to_string()
            }
        });
        (
            bytes.clone(),
            record.version.clone(),
            bytes.len() as i64,
            record.modified_at,
            false,
            newline,
        )
    } else {
        if record.kind != "file" {
            return Err("不支持的文档对象类型".to_string());
        }
        loop {
            if record.status != "available" {
                return Err("文档已删除或待核对".to_string());
            }
            if !root_is_authorized(&roots, &record.root_key) {
                return Err("文档所在项目目录未授权或已失效".to_string());
            }
            let Some(root) = roots
                .iter()
                .find(|(_, key)| key == &record.root_key)
                .map(|(root, _)| root.clone())
            else {
                return Err("文档所在项目目录未授权或已失效".to_string());
            };
            let full = match resolve_doc_file(&record) {
                Ok(full) => full,
                Err(error) => {
                    if is_confirmed_missing_error(&error) {
                        let _ = retire_missing_document_locked(
                            &session,
                            &id,
                            &record.root_key,
                            &record.rel_path,
                        );
                    }
                    return Err(error);
                }
            };
            if !same_file_object(&full, &record) {
                match reconcile_doc_identity(
                    session.clone(),
                    roots.clone(),
                    id.clone(),
                    record.clone(),
                    full,
                )
                .await?
                {
                    DocReconcileOutcome::Updated(next) => {
                        record = *next;
                        continue;
                    }
                    DocReconcileOutcome::Removed(message) => return Err(message),
                }
            }
            let (bytes, version, size, modified_at, observed_identity) =
                match read_verified_file_bytes_checked(
                    &full,
                    &root,
                    MEDIA_MAX_BYTES,
                    &record.file_identity,
                ) {
                    Ok(result) => result,
                    Err(FileOpenCheckError::IdentityChanged) => {
                        match reconcile_doc_identity(
                            session.clone(),
                            roots.clone(),
                            id.clone(),
                            record.clone(),
                            full,
                        )
                        .await?
                        {
                            DocReconcileOutcome::Updated(next) => {
                                record = *next;
                                continue;
                            }
                            DocReconcileOutcome::Removed(message) => return Err(message),
                        }
                    }
                    Err(FileOpenCheckError::Failed(error)) => {
                        if is_confirmed_missing_error(&error) {
                            let _ = retire_missing_document_locked(
                                &session,
                                &id,
                                &record.root_key,
                                &record.rel_path,
                            );
                        }
                        return Err(error);
                    }
                };
            // codex R10 #31：与 document_open 同口径，可信记录缺少对象身份时不得
            // 凭同路径 + 同内容摘要的历史证据采纳身份；fail-closed 要求重新扫描。
            if record.file_identity.is_empty() {
                let trusted = record_is_trusted_document(&docs, &record)?;
                if trusted {
                    return Err("文档对象身份尚未核对或已变化，请先重新扫描文档列表".to_string());
                }
            }
            if version != record.version
                || size != record.size
                || record.file_identity.is_empty()
                || record.file_identity != observed_identity
            {
                let updated = if record.file_identity.is_empty() {
                    docs.update_facts(&id, size, &version, modified_at, &observed_identity)
                } else {
                    docs.update_facts_if_identity(
                        &id,
                        &record.file_identity,
                        &observed_identity,
                        size,
                        &version,
                        modified_at,
                    )
                };
                let _ = updated;
            }
            let text = reader_kind == "text";
            let utf8_ok = text && std::str::from_utf8(&bytes).is_ok() && !bytes.contains(&0);
            let has_origin = !docs.list_origins(&id).unwrap_or_default().is_empty()
                || docs.edit_trusted(&record.doc_id).unwrap_or(false);
            let editable = text
                && is_text_ext(&ext)
                && utf8_ok
                && !record_is_sensitive(&record)
                && !record.file_identity.is_empty()
                && has_origin
                && platform_atomic_save_supported(full.parent().unwrap_or(root.as_path()));
            let newline = if text {
                Some(if bytes.windows(2).any(|pair| pair == b"\r\n") {
                    "crlf".to_string()
                } else {
                    "lf".to_string()
                })
            } else {
                None
            };
            break (bytes, version, size, modified_at, editable, newline);
        }
    };
    let _ = modified_at;
    Ok(DocumentReadDto {
        doc_id: record.doc_id,
        name: record.name,
        ext: ext.clone(),
        kind: record.kind,
        mime: mime_of(&ext).to_string(),
        base64: encode_base64(&bytes),
        version,
        size,
        editable,
        readonly: !editable,
        text: reader_kind == "text",
        newline,
        open_id: format!("open-{}", rclaw_sync::ids::random_hex::<10>()),
        favorite: record.favorite,
    })
}

/// 记录一次成功展示（阅读器内容展示/重新激活后回报）；按 open_id 去重，
/// 迟到回调不倒退查看顺序（last_viewed_at 只增不减）。
#[tauri::command]
pub async fn document_viewed(
    state: State<'_, AppState>,
    id: String,
    open_id: String,
    opened_at_ms: Option<i64>,
) -> Result<bool, String> {
    if open_id.is_empty() || open_id.len() > 128 {
        return Err("非法打开事件标识".to_string());
    }
    let session = state.session().ok_or("agent 尚未启动")?;
    session
        .documents()
        .record_view(&id, &open_id, opened_at_ms.unwrap_or(0))
        .map_err(|e| e.to_string())
}

/// 聊天卡/路径入口成功展示文档后回报最近查看：按当前授权根解析到已索引文档
/// 并记一次新的打开事件（聊天卡与文档浏览器共享同一「最近查看」顺序）。
/// 同步引用匹配（codex R7 #47 / R8 #42 / R10 #57）：按「完整存储路径归一化
/// 相等 + 来源消息实例」匹配（同一 blob 在同一会话里被 a/report.md 与
/// b/report.md 各引一次、或同一路径在不同消息各引一次时不得互相吞掉查看事件，
/// 也不把 basename 相同当成相同路径）；所有提供的完整路径必须归一化一致，矛盾
/// 标识符直接拒绝，歧义候选保持静默（不误记）。
fn normalize_sync_ref_path(raw: &str) -> String {
    raw.replace('\\', "/").trim_start_matches('/').to_string()
}

/// `path` 是否为 `resolved` 的段对齐后缀（codex R11 #A1）：`path` 自身不得含
/// 空段/`.`/`..` 段，且必须与 `resolved` 相等或以 `"/" + path` 结尾。
fn sync_ref_path_is_segment_suffix(resolved: &str, path: &str) -> bool {
    if path.is_empty()
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return false;
    }
    resolved == path
        || resolved
            .strip_suffix(path)
            .is_some_and(|prefix| prefix.ends_with('/'))
}

fn sync_ref_stored_path(record: &DocumentRecord) -> Option<String> {
    let sync_path = record.sync_path.as_deref()?;
    let tail = sync_path.rsplit('\u{1f}').next().unwrap_or(sync_path);
    let normalized = normalize_sync_ref_path(tail);
    (!normalized.is_empty()).then_some(normalized)
}

fn sync_ref_record_message_id(record: &DocumentRecord) -> Option<i64> {
    let sync_path = record.sync_path.as_deref()?;
    let mut fields = sync_path.splitn(3, '\u{1f}');
    let (_sid, message_id, path) = (fields.next()?, fields.next()?, fields.next()?);
    if path.is_empty() {
        return None;
    }
    message_id.parse::<i64>().ok()
}

/// 精确匹配只认真实完整存储路径：绝不把 record.name 当完整路径（否则
/// `b/report.md` 的 name=`report.md` 会与请求 `report.md` 精确相撞）。
fn sync_ref_path_matches_exact(record: &DocumentRecord, raw: &str) -> bool {
    let raw = normalize_sync_ref_path(raw);
    if raw.is_empty() {
        return false;
    }
    sync_ref_stored_path(record).is_some_and(|stored| stored == raw)
}

/// doc_key 匹配（codex R9 #50）：索引记录 id/文件对象身份（同 sync_ref 的对象
/// blob）任一与打开时的身份提示相等；提供 doc_key 时不一致即拒绝记 viewing。
fn doc_key_matches_record(record: &DocumentRecord, key: &str) -> bool {
    let key = key.trim();
    if key.is_empty() {
        return true;
    }
    if record.doc_id == key {
        return true;
    }
    match record.kind.as_str() {
        "file" => !record.file_identity.is_empty() && record.file_identity == key,
        "sync_ref" => record.sync_blob.as_deref() == Some(key),
        _ => false,
    }
}

#[tauri::command(rename_all = "snake_case")]
#[expect(
    clippy::too_many_arguments,
    reason = "Tauri 按前端现有字段名逐项绑定命令参数，合并参数将改变 IPC 协议"
)]
pub async fn document_viewed_path(
    state: State<'_, AppState>,
    workspace: Option<String>,
    resolved_path: Option<String>,
    path: Option<String>,
    chat_id: Option<String>,
    blob: Option<String>,
    opened_at_ms: Option<i64>,
    message_id: Option<i64>,
    document_id: Option<String>,
    doc_key: Option<String>,
    file_identity: Option<String>,
) -> Result<bool, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let docs = session.documents();
    let viewed_at = opened_at_ms.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let requested_document = document_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let requested_key = doc_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let requested_identity = file_identity
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    // codex R10 #57：所有提供的完整路径归一化后必须一致；矛盾路径直接拒绝
    // 记账，绝不挑选某一侧做精确匹配或退回 basename 兜底。
    // codex R11 #A1：技能包短路径兜底打开时 App 会同时传完整 resolved_path 与
    // 相对 path（如 resolved_path="skills/<pkg>/reports/a.md"、path="reports/a.md"），
    // 非 blob 流程允许 path 是 resolved_path 的段对齐后缀；resolved_path 仍为权威目标。
    let normalize_optional = |raw: Option<&str>| -> Result<Option<String>, ()> {
        let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let normalized = normalize_sync_ref_path(raw);
        if normalized.is_empty() {
            return Err(());
        }
        Ok(Some(normalized))
    };
    let Ok(normalized_path) = normalize_optional(path.as_deref()) else {
        return Ok(false);
    };
    let Ok(normalized_resolved) = normalize_optional(resolved_path.as_deref()) else {
        return Ok(false);
    };
    let has_blob = blob
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    if let (Some(path_value), Some(resolved_value)) =
        (normalized_path.as_deref(), normalized_resolved.as_deref())
    {
        if path_value != resolved_value
            && (has_blob || !sync_ref_path_is_segment_suffix(resolved_value, path_value))
        {
            return Ok(false);
        }
    }
    let mut requested_paths: Vec<String> = Vec::new();
    if let Some(normalized) = normalized_path {
        requested_paths.push(normalized);
    }
    if let Some(normalized) = normalized_resolved {
        requested_paths.push(normalized);
    }
    // 同步附件引用必须按 blob + 来源会话定位到对应的 sync_ref 文档记录；绝不能
    // 退回本地路径解析，把同名的第一份本地文件误记为已查看。
    if let Some(blob) = blob
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if requested_identity.is_some() {
            return Ok(false);
        }
        let chat_filter = chat_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let requested_message = message_id;
        let requested_path = requested_paths.first().map(String::as_str);
        let records = docs.list_records(true, true).map_err(|e| e.to_string())?;
        // codex R9 #48/#50 / R10 #57：所有已提供的标识字段全部一致才接受——提供
        // messageId 时只允许 messageId 匹配的记录入选；document_id/doc_key/
        // 完整路径任一不匹配都先过滤，绝不回退「唯一候选」或 basename 兜底。
        let candidates: Vec<DocumentRecord> = records
            .into_iter()
            .filter(|record| {
                if record.kind != "sync_ref"
                    || record.status != "available"
                    || record_is_sensitive(record)
                    || record.sync_blob.as_deref() != Some(blob)
                    || chat_filter.is_some_and(|chat| record.sync_chat.as_deref() != Some(chat))
                    || requested_document.is_some_and(|id| record.doc_id != id)
                    || requested_key.is_some_and(|key| !doc_key_matches_record(record, key))
                    || requested_message
                        .is_some_and(|mid| sync_ref_record_message_id(record) != Some(mid))
                {
                    return false;
                }
                requested_path.is_none_or(|raw| sync_ref_path_matches_exact(record, raw))
            })
            .collect();
        let chosen = if candidates.len() == 1 {
            Some(candidates[0].clone())
        } else {
            None
        };
        let Some(record) = chosen else {
            return Ok(false);
        };
        let open_id = format!("view-{}", rclaw_sync::ids::random_hex::<10>());
        return docs
            .record_view(&record.doc_id, &open_id, viewed_at)
            .map_err(|e| e.to_string());
    }
    let roots = authorized_roots(&state);
    let target = resolved_path
        .as_deref()
        .filter(|value| !value.is_empty())
        .or(path.as_deref())
        .unwrap_or("");
    if target.is_empty() {
        return Ok(false);
    }
    let roots_for_resolve = if let Some(ws) = workspace.as_deref().filter(|value| !value.is_empty())
    {
        // 不先 canonicalize 前端传入的路径（可能是未授权/网络路径）：只按已授权
        // 根键做词法等值匹配；不匹配直接拒绝。
        let ws_path = PathBuf::from(ws);
        roots
            .iter()
            .filter(|(root, _)| *root == ws_path)
            .cloned()
            .collect::<Vec<_>>()
    } else {
        roots.clone()
    };
    if roots_for_resolve.is_empty() {
        return Ok(false);
    }
    let candidate = Path::new(target);
    let mut resolved: Option<(PathBuf, String, PathBuf)> = None;
    if candidate.is_absolute() {
        for (root, key) in &roots_for_resolve {
            let Some(lex_rel) = strip_root_lexical(candidate, root) else {
                continue;
            };
            let lex_text = lex_rel.to_string_lossy();
            if lex_text.is_empty() {
                continue;
            }
            if path_has_redirect(root, candidate) {
                continue;
            }
            let Ok(canon) = candidate.canonicalize() else {
                continue;
            };
            if !canon.starts_with(root) || path_has_redirect(root, &canon) {
                continue;
            }
            resolved = Some((root.clone(), key.clone(), canon));
            break;
        }
    } else {
        if candidate.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        }) {
            return Ok(false);
        }
        for (root, key) in &roots_for_resolve {
            let joined = root.join(candidate);
            if path_has_redirect(root, &joined) {
                continue;
            }
            let Ok(canon) = joined.canonicalize() else {
                continue;
            };
            if !canon.starts_with(root) || path_has_redirect(root, &canon) || !canon.is_file() {
                continue;
            }
            resolved = Some((root.clone(), key.clone(), canon));
            break;
        }
    }
    let Some((root, root_key, canon)) = resolved else {
        return Ok(false);
    };
    let Some(rel) = rel_string_under(&root, &canon) else {
        return Ok(false);
    };
    let Some(record) = docs
        .find_by_path(&root_key, &rel)
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    if record.kind != "file" || record.status != "available" || record_is_sensitive(&record) {
        return Ok(false);
    }
    // codex R9 #50：文档代次 ID 与打开时文件对象身份（doc_key）任一提供都必须
    // 与当前索引记录一致，替换并重新索引后的新代次不得继承旧展示事件。
    if requested_document.is_some_and(|id| record.doc_id != id) {
        return Ok(false);
    }
    if requested_key.is_some_and(|key| !doc_key_matches_record(&record, key)) {
        return Ok(false);
    }
    // codex R10 #59：读取/渲染时捕获的文件对象身份必须与当前索引记录一致，
    // 同路径替换并重新索引后迟到回调不得把展示事件记到新对象上。
    if let Some(requested) = requested_identity {
        if record.kind != "file"
            || record.file_identity.is_empty()
            || record.file_identity != requested
        {
            return Ok(false);
        }
    }
    // codex R9 #48：提供 messageId 时只接受来源消息匹配的记录。
    if let Some(requested) = message_id {
        let origins = docs
            .list_origins(&record.doc_id)
            .map_err(|e| e.to_string())?;
        if !origins
            .iter()
            .any(|origin| origin.message_id == Some(requested))
        {
            return Ok(false);
        }
    }
    let open_id = format!("view-{}", rclaw_sync::ids::random_hex::<10>());
    docs.record_view(&record.doc_id, &open_id, viewed_at)
        .map_err(|e| e.to_string())
}

/// 按分隔符校验 CSV/TSV：引号必须成对且在字段开头，闭合引号后只能接分隔符/换行，
/// 每行字段数必须与首行一致（引号内允许换行，符合 RFC 4180 风格）。
/// 流式逐字符迭代（codex R8 #45）：不再把 25 MiB ASCII 展开成约 100 MiB 的
/// `Vec<char>`，只保留前瞻一个字符。
fn validate_delimited_text(delimiter: char, content: &str) -> Result<(), String> {
    let mut chars = content.chars().peekable();
    let mut line = 1i64;
    let mut record_line = 1i64;
    let mut field_count = 1usize;
    let mut first_fields: Option<usize> = None;
    let mut record_has_content = false;
    let mut in_quotes = false;
    let mut after_quote = false;
    let mut at_field_start = true;
    let label = if delimiter == ',' { "CSV" } else { "TSV" };
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    continue;
                }
                in_quotes = false;
                after_quote = true;
                continue;
            }
            if c == '\n' {
                line += 1;
            }
            continue;
        }
        if after_quote {
            if c == delimiter {
                after_quote = false;
                at_field_start = true;
                field_count += 1;
                continue;
            }
            if c != '\n' && c != '\r' {
                return Err(format!(
                    "{label} 第 {record_line} 行引号闭合后存在多余字符，未保存"
                ));
            }
            after_quote = false;
        }
        if c == '"' {
            if !at_field_start {
                return Err(format!(
                    "{label} 第 {record_line} 行未加引号字段中出现引号，未保存"
                ));
            }
            in_quotes = true;
            at_field_start = false;
            record_has_content = true;
            continue;
        }
        if c == delimiter {
            field_count += 1;
            at_field_start = true;
            record_has_content = true;
            continue;
        }
        if c == '\n' || c == '\r' {
            if record_has_content {
                match first_fields {
                    Some(expected) if expected != field_count => {
                        return Err(format!(
                            "{label} 第 {record_line} 行字段数（{field_count}）与首行（{expected}）不一致，未保存"
                        ));
                    }
                    None => first_fields = Some(field_count),
                    _ => {}
                }
            }
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            line += 1;
            record_line = line;
            field_count = 1;
            record_has_content = false;
            at_field_start = true;
            continue;
        }
        at_field_start = false;
        record_has_content = true;
    }
    if in_quotes {
        return Err(format!("{label} 第 {record_line} 行引号未闭合，未保存"));
    }
    if record_has_content {
        if let Some(expected) = first_fields {
            if expected != field_count {
                return Err(format!(
                    "{label} 第 {record_line} 行字段数（{field_count}）与首行（{expected}）不一致，未保存"
                ));
            }
        }
    }
    Ok(())
}

fn validate_structured_text(ext: &str, content: &str) -> Result<(), String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    match ext {
        "json" => serde_json::from_str::<serde_json::Value>(content)
            .map(|_| ())
            .map_err(|e| format!("JSON 内容不合法，未保存: {e}")),
        "jsonl" => {
            for (index, line) in content.lines().enumerate() {
                let trimmed = line.trim_start_matches('\u{feff}').trim();
                if trimmed.is_empty() {
                    continue;
                }
                serde_json::from_str::<serde_json::Value>(trimmed)
                    .map_err(|e| format!("JSONL 第 {} 行不合法，未保存: {e}", index + 1))?;
            }
            Ok(())
        }
        "csv" => validate_delimited_text(',', content),
        "tsv" => validate_delimited_text('\t', content),
        _ => Ok(()),
    }
}

/// 物理行结束符种类（紧凑枚举，codex R7 #18：不再为每行分配 String + 切片）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnding {
    Lf,
    Crlf,
    Cr,
    None,
}

impl LineEnding {
    fn as_str(self) -> &'static str {
        match self {
            LineEnding::Lf => "\n",
            LineEnding::Crlf => "\r\n",
            LineEnding::Cr => "\r",
            LineEnding::None => "",
        }
    }
}

/// 行界快照：内容字节区间（不含结束符）+ 对应结束符。每物理行固定 9 字节
/// 向量存储（8 + 1），newline 稠密的 25MiB 文档也在几十 MB 内，不再有
/// GB 级向量分配；预算由调用方按「合计内存」统一拦截（codex R7 #18 / R8 #45）。
struct LineSpans<'a> {
    spans: Vec<(u32, u32)>,
    endings: Vec<LineEnding>,
    text: &'a str,
}

/// 换行重建的合计内存预算（codex R8 #45）：源文本 + 提交文本 + 输出缓冲 +
/// 原/新两份行界表 + 混合换行内容索引共用同一上限；不能对每份表各自套 64MiB
/// 预算（两份表 + 源/输出缓冲叠加会超出 Android 可用内存）。
const LINE_RECONSTRUCT_TOTAL_BUDGET_BYTES: usize = 160 * 1024 * 1024;
const LINE_SPAN_BYTES_PER_LINE: usize = 9;

/// 估算单份行界表字节数：换行数 + 1 = 行数上界；CRLF 被计数两次，上界偏保守。
fn estimate_line_table_bytes(text: &str) -> usize {
    let newline_count = text.bytes().filter(|b| *b == b'\n' || *b == b'\r').count();
    newline_count
        .saturating_add(1)
        .saturating_mul(LINE_SPAN_BYTES_PER_LINE)
}

fn line_spans(text: &str) -> Result<LineSpans<'_>, String> {
    let bytes = text.as_bytes();
    let newline_count = bytes
        .iter()
        .filter(|b| **b == b'\n' || **b == b'\r')
        .count();
    let estimated_lines = newline_count.saturating_add(1);
    let mut spans = Vec::with_capacity(estimated_lines);
    let mut endings = Vec::with_capacity(estimated_lines);
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            let content_end = i;
            let ending = if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                LineEnding::Crlf
            } else {
                i += 1;
                LineEnding::Cr
            };
            spans.push((start as u32, content_end as u32));
            endings.push(ending);
            start = i;
        } else if bytes[i] == b'\n' {
            spans.push((start as u32, i as u32));
            endings.push(LineEnding::Lf);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        spans.push((start as u32, bytes.len() as u32));
        endings.push(LineEnding::None);
    }
    Ok(LineSpans {
        spans,
        endings,
        text,
    })
}

impl<'a> LineSpans<'a> {
    fn len(&self) -> usize {
        self.spans.len()
    }
    fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
    fn line_str(&self, index: usize) -> &'a str {
        let (start, end) = self.spans[index];
        &self.text[start as usize..end as usize]
    }
    fn ending(&self, index: usize) -> LineEnding {
        self.endings[index]
    }
}

fn ending_bits(ending: LineEnding) -> u8 {
    match ending {
        LineEnding::Lf => 1,
        LineEnding::Crlf => 2,
        LineEnding::Cr => 4,
        LineEnding::None => 0,
    }
}

/// 与默认结束符不同的位集合：用于判断某条原行内容是否带有必须保留的非默认
/// 结束符（如 CSV 引号字段内的 LF）。
fn non_default_ending_bits(default: LineEnding) -> u8 {
    match default {
        LineEnding::Lf => 2 | 4,
        LineEnding::Crlf => 1 | 4,
        LineEnding::Cr => 1 | 2,
        LineEnding::None => 0,
    }
}

/// 原行内容 → 出现过的结束符位图。保留同内容不同结束符的所有可能（位图并集），
/// 不再用 `or_insert` 折叠成第一条（codex R8 #20）。
fn original_line_endings<'a>(orig: &LineSpans<'a>) -> std::collections::HashMap<&'a str, u8> {
    let mut map: std::collections::HashMap<&'a str, u8> = std::collections::HashMap::new();
    for position in 0..orig.len() {
        let bits = ending_bits(orig.ending(position));
        if bits != 0 {
            *map.entry(orig.line_str(position)).or_insert(0) |= bits;
        }
    }
    map
}

/// 未匹配（插入/无法对齐）的新行将使用默认结束符；若原文档里同内容行带非默认
/// 结束符，或混合换行文档过密无法建立内容索引，则拒绝保存而不是猜一个结束符
/// （codex R8 #20/#45）。
fn reject_ambiguous_inserted_line<'a>(
    line_text: &str,
    orig: &LineSpans<'a>,
    endings_by_content: &mut Option<std::collections::HashMap<&'a str, u8>>,
    content_index_budget_exceeded: bool,
    default: LineEnding,
) -> Result<(), String> {
    if content_index_budget_exceeded {
        return Err(
            "文档包含混合换行且行数过密/超出内存预算，无法确认换行符可无损保留，未保存；\
             请保持行结构不变或用系统应用编辑"
                .to_string(),
        );
    }
    if endings_by_content.is_none() {
        *endings_by_content = Some(original_line_endings(orig));
    }
    if let Some(map) = endings_by_content.as_ref() {
        if let Some(bits) = map.get(line_text) {
            if (*bits & non_default_ending_bits(default)) != 0 {
                return Err(
                    "文档包含混合换行（如 CSV 引号内嵌换行），本次修改使部分行的换行符\
                     无法无损保留，未保存；请保持这些行不变，或统一换行后再保存"
                        .to_string(),
                );
            }
        }
    }
    Ok(())
}

/// 编辑框提交的是归一化换行（textarea 会把 CRLF/CR 变 LF）。写回时保留原始行
/// 结束符：
/// - 非混合换行文档：逐行按默认结束符重建（等价于统一归一化）；
/// - 混合换行、非分隔符文档（codex R7 #17 / R8 #20）：先匹配未改动的前缀/后缀，
///   中间区按内容前瞻对齐（插入行用默认结束符、删除行跳过、原位改写的行沿用
///   对应原行结束符），仅当未匹配新行与原内容同文异符等无法无损确定的情形才
///   拒绝保存，不再用 `or_insert` 把重复内容的不同结束符折叠掉；
/// - 混合换行的 CSV/TSV（codex R9 #15，`delimiter` 为 `Some`）：物理行引擎会把
///   「引号字段内嵌换行」与「记录结束符」混在同一层对齐，行插入/改写时会把
///   内嵌换行张冠李戴（如 `1,"a\nb"\r\n` 前插入一行会把内嵌 LF 分给新行、把
///   CRLF 分给改写后的字段内断行，悄悄改掉字段字节）。这里改按逻辑记录对齐，
///   无法无歧义重构时拒绝保存（详见 preserve_line_endings_delimited）。
fn preserve_line_endings(
    original: &str,
    submitted: &str,
    delimiter: Option<char>,
) -> Result<Vec<u8>, String> {
    if original.is_empty()
        || (!original.contains('\r') && !original.contains('\n'))
        || submitted.is_empty()
    {
        return Ok(submitted.as_bytes().to_vec());
    }
    // 合计内存预算（codex R8 #45）：源/提交/输出缓冲 + 两份行界表的保守估计。
    let base_bytes = original
        .len()
        .saturating_add(submitted.len())
        .saturating_add(submitted.len().saturating_mul(2))
        .saturating_add(64);
    let orig_table_bytes = estimate_line_table_bytes(original);
    let new_table_bytes = estimate_line_table_bytes(submitted);
    let tables_and_base = base_bytes
        .saturating_add(orig_table_bytes)
        .saturating_add(new_table_bytes);
    if tables_and_base > LINE_RECONSTRUCT_TOTAL_BUDGET_BYTES {
        return Err(
            "文档行数过密或换行重建超出内存预算，无法安全保留原始换行符；请减少行数或用系统应用编辑"
                .to_string(),
        );
    }
    let orig = line_spans(original)?;
    let new = line_spans(submitted)?;
    if orig.is_empty() || new.is_empty() {
        return Ok(submitted.as_bytes().to_vec());
    }
    let default = if original.contains("\r\n") {
        LineEnding::Crlf
    } else if original.contains('\r') {
        LineEnding::Cr
    } else {
        LineEnding::Lf
    };
    let orig_mixed = {
        let mut kinds = (false, false, false);
        for ending in &orig.endings {
            match ending {
                LineEnding::Lf => kinds.0 = true,
                LineEnding::Crlf => kinds.1 = true,
                LineEnding::Cr => kinds.2 = true,
                LineEnding::None => {}
            }
        }
        (kinds.0 as u8) + (kinds.1 as u8) + (kinds.2 as u8) > 1
    };
    if !orig_mixed {
        // 所有实际换行都是同一种默认结束符：直接按提交内容的行内容重建，
        // 无需行对齐（也不存在混合结束符歧义）。
        let mut out =
            String::with_capacity(submitted.len().saturating_add(new.len()).saturating_add(32));
        for index in 0..new.len() {
            out.push_str(new.line_str(index));
            if new.ending(index) != LineEnding::None {
                out.push_str(default.as_str());
            }
        }
        return Ok(out.into_bytes());
    }
    let content_index_budget_exceeded = orig.len() > 500_000
        || tables_and_base.saturating_add(orig.len().saturating_mul(64))
            > LINE_RECONSTRUCT_TOTAL_BUDGET_BYTES;
    if let Some(delimiter) = delimiter {
        // codex R9 #15：CSV/TSV 按逻辑记录对齐（引号字段内嵌换行与记录结束符
        // 分层处理）；物理行引擎会把内嵌换行张冠李戴。
        return preserve_line_endings_delimited(
            delimiter,
            default,
            original,
            submitted,
            &orig,
            &new,
            content_index_budget_exceeded,
        );
    }
    preserve_line_endings_physical(default, &orig, &new, content_index_budget_exceeded)
}

/// 物理行级换行保留引擎（codex R7 #17 / R8 #20 行为，preserve_line_endings 的
/// 混合换行分支）：先匹配未改动的前缀/后缀，中间区按内容前瞻对齐（插入行用
/// 默认结束符、删除行跳过、原位改写的行沿用对应原行结束符），仅当未匹配新行
/// 与原内容同文异符等无法无损确定的情形才拒绝保存。不感知引号字段内嵌换行，
/// 分隔符文档必须走 preserve_line_endings_delimited（codex R9 #15）。
fn preserve_line_endings_physical(
    default: LineEnding,
    orig: &LineSpans<'_>,
    new: &LineSpans<'_>,
    content_index_budget_exceeded: bool,
) -> Result<Vec<u8>, String> {
    // 原行内容 → 结束符位图（惰性）：只在遇到未匹配新行时才构建。
    let mut orig_endings_by_content: Option<std::collections::HashMap<&str, u8>> = None;
    // 前缀/后缀按内容匹配（不含结束符）。
    let mut prefix = 0usize;
    while prefix < orig.len() && prefix < new.len() && orig.line_str(prefix) == new.line_str(prefix)
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < orig.len().saturating_sub(prefix)
        && suffix < new.len().saturating_sub(prefix)
        && orig.line_str(orig.len() - 1 - suffix) == new.line_str(new.len() - 1 - suffix)
    {
        suffix += 1;
    }
    let mid_end = new.len().saturating_sub(suffix);
    let orig_suffix_start = orig.len().saturating_sub(suffix);
    let mut out =
        String::with_capacity(new.text.len().saturating_add(new.len()).saturating_add(32));
    let push_line = |out: &mut String, index: usize, ending: LineEnding| {
        out.push_str(new.line_str(index));
        if new.ending(index) != LineEnding::None {
            out.push_str(if ending == LineEnding::None {
                default.as_str()
            } else {
                ending.as_str()
            });
        }
    };
    for index in 0..prefix {
        push_line(&mut out, index, orig.ending(index));
    }
    // 中间区：内容前瞻对齐（窗口内找插入/删除锚点，找不到则按 1:1 原位改写
    // 沿用对应原行结束符）。
    const ALIGN_WINDOW: usize = 16;
    let mut orig_mid = prefix;
    let orig_mid_end = orig.len().saturating_sub(suffix);
    let mut new_mid = prefix;
    while new_mid < mid_end {
        if orig_mid < orig_mid_end && orig.line_str(orig_mid) == new.line_str(new_mid) {
            push_line(&mut out, new_mid, orig.ending(orig_mid));
            orig_mid += 1;
            new_mid += 1;
            continue;
        }
        let mut new_skip: Option<usize> = None;
        if orig_mid < orig_mid_end {
            for skip in 1..=ALIGN_WINDOW {
                let candidate = new_mid + skip;
                if candidate >= mid_end {
                    break;
                }
                if new.line_str(candidate) == orig.line_str(orig_mid) {
                    new_skip = Some(skip);
                    break;
                }
            }
        }
        let mut orig_skip: Option<usize> = None;
        for skip in 1..=ALIGN_WINDOW {
            let candidate = orig_mid + skip;
            if candidate >= orig_mid_end {
                break;
            }
            if orig.line_str(candidate) == new.line_str(new_mid) {
                orig_skip = Some(skip);
                break;
            }
        }
        match (new_skip, orig_skip) {
            (Some(new_skip), None) => {
                for offset in 0..new_skip {
                    let index = new_mid + offset;
                    reject_ambiguous_inserted_line(
                        new.line_str(index),
                        orig,
                        &mut orig_endings_by_content,
                        content_index_budget_exceeded,
                        default,
                    )?;
                    push_line(&mut out, index, LineEnding::None);
                }
                new_mid += new_skip;
            }
            (None, Some(orig_skip)) => {
                orig_mid += orig_skip;
            }
            (Some(new_skip), Some(orig_skip)) => {
                if orig_skip <= new_skip {
                    orig_mid += orig_skip;
                } else {
                    for offset in 0..new_skip {
                        let index = new_mid + offset;
                        reject_ambiguous_inserted_line(
                            new.line_str(index),
                            orig,
                            &mut orig_endings_by_content,
                            content_index_budget_exceeded,
                            default,
                        )?;
                        push_line(&mut out, index, LineEnding::None);
                    }
                    new_mid += new_skip;
                }
            }
            (None, None) => {
                if orig_mid < orig_mid_end {
                    // 原位改写：沿用对应原行的结束符（含引号字段内嵌 LF）。
                    let ending = orig.ending(orig_mid);
                    push_line(&mut out, new_mid, ending);
                    orig_mid += 1;
                    new_mid += 1;
                } else {
                    reject_ambiguous_inserted_line(
                        new.line_str(new_mid),
                        orig,
                        &mut orig_endings_by_content,
                        content_index_budget_exceeded,
                        default,
                    )?;
                    push_line(&mut out, new_mid, LineEnding::None);
                    new_mid += 1;
                }
            }
        }
    }
    for offset in 0..suffix {
        let new_index = mid_end + offset;
        let orig_position = orig_suffix_start + offset;
        push_line(&mut out, new_index, orig.ending(orig_position));
    }
    Ok(out.into_bytes())
}

/// CSV/TSV 逻辑记录：可跨多个物理行（引号字段内嵌换行），first_line..=last_line
/// 为该记录占用的物理行区间（闭区间）。
#[derive(Clone, Copy)]
struct DelimitedRecord {
    first_line: usize,
    last_line: usize,
}

/// 按引号状态机把物理行聚合为 CSV/TSV 逻辑记录（codex R9 #15）。行内未成对
/// 转义的 `"` 翻转引号状态；一行结束时仍在引号内 → 该行结束符属于字段内嵌
/// 换行，记录延续到下一物理行。EOF 仍处于引号内（引号未闭合、无法可靠定界）
/// 返回 None，由调用方拒绝保存。
fn delimited_records(spans: &LineSpans<'_>) -> Option<Vec<DelimitedRecord>> {
    let mut records: Vec<DelimitedRecord> = Vec::new();
    let mut in_quotes = false;
    let mut first = 0usize;
    for index in 0..spans.len() {
        let line = spans.line_str(index);
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '"' {
                continue;
            }
            if chars.peek() == Some(&'"') {
                // "" 是转义引号，不改变状态。
                chars.next();
                continue;
            }
            in_quotes = !in_quotes;
        }
        let is_last = index + 1 == spans.len();
        if !in_quotes || (is_last && spans.ending(index) == LineEnding::None) {
            records.push(DelimitedRecord {
                first_line: first,
                last_line: index,
            });
            first = index + 1;
        }
    }
    if in_quotes {
        return None;
    }
    Some(records)
}

/// CSV/TSV 逻辑记录级换行保留（codex R9 #15）。物理行引擎对含内嵌换行的
/// CSV 会把内嵌换行与记录结束符张冠李戴（行插入/原位改写错位时悄悄改掉
/// 引号字段字节）。这里把记录作为对齐单元：
/// - 未改动的记录整段按原字节复制（含内嵌换行与原记录结束符）；
/// - 新插入的记录按提交内容（textarea 归一化的 LF 内嵌）+ 默认结束符重建；
/// - 原位改写为多物理行的记录无法无歧义映射内嵌换行 → 拒绝保存；
/// - 新插入记录与原文档中带非默认换行的记录同文 → 拒绝（同 R8 同文异符纪律）；
/// - 双方都不存在跨行记录时退回物理行引擎（纯记录结束符混合仍按 R8 行为）。
#[allow(clippy::too_many_arguments)]
fn preserve_line_endings_delimited(
    _delimiter: char,
    default: LineEnding,
    original: &str,
    submitted: &str,
    orig: &LineSpans<'_>,
    new: &LineSpans<'_>,
    content_index_budget_exceeded: bool,
) -> Result<Vec<u8>, String> {
    let reject = |reason: String| -> String {
        format!(
            "文档为混合换行的 CSV/TSV（引号字段内嵌换行），{reason}；\
             请保持这些记录不变，或统一换行后再保存"
        )
    };
    let orig_records = delimited_records(orig)
        .ok_or_else(|| reject("原始内容存在未闭合引号，无法定界逻辑记录".to_string()))?;
    let new_records = delimited_records(new)
        .ok_or_else(|| reject("提交内容存在未闭合引号，无法定界逻辑记录".to_string()))?;
    let has_multiline = |records: &[DelimitedRecord]| {
        records
            .iter()
            .any(|record| record.last_line > record.first_line)
    };
    if !has_multiline(&orig_records) && !has_multiline(&new_records) {
        // 全部记录都是单物理行：不存在内嵌换行，结束符都挂在记录层，
        // 物理行引擎足以无损处理。
        return preserve_line_endings_physical(default, orig, new, content_index_budget_exceeded);
    }
    let orig_slice = |record: &DelimitedRecord| -> &str {
        let start = orig.spans[record.first_line].0 as usize;
        let end = orig.spans[record.last_line].1 as usize;
        &original[start..end]
    };
    let new_slice = |record: &DelimitedRecord| -> &str {
        let start = new.spans[record.first_line].0 as usize;
        let end = new.spans[record.last_line].1 as usize;
        &submitted[start..end]
    };
    let canonical = |slice: &str| -> String {
        // 提交内容的内嵌换行恒为 LF（textarea 归一化）：比较前把原记录的内嵌
        // 换行归一到同一口径。
        slice.replace("\r\n", "\n").replace('\r', "\n")
    };
    let matched = |orig_record: &DelimitedRecord, new_record: &DelimitedRecord| -> bool {
        let a = orig_slice(orig_record);
        let b = new_slice(new_record);
        a == b || canonical(a) == canonical(b)
    };
    // codex R10 #22：记录边界独立于嵌入字段换行。原最后一条记录可能本来没有
    // 终止符（ending=None）；当重建输出在它之后还有记录时，必须补默认记录终止
    // 符，否则后面插入/改写的记录会直接拼接进前一条记录形成非法/错位 CSV。
    // codex R11 #A1：对应新记录补了结束符（用户仅追加单个换行）时也要补默认
    // 终止符，不能把用户新增的末尾换行静默丢弃。
    let copy_original =
        |out: &mut String, record: &DelimitedRecord, more_follows: bool, new_has_ending: bool| {
            out.push_str(orig_slice(record));
            if more_follows || new_has_ending {
                let ending = orig.ending(record.last_line);
                out.push_str(
                    if ending == LineEnding::None {
                        default
                    } else {
                        ending
                    }
                    .as_str(),
                );
            }
        };
    let rebuild_submitted = |out: &mut String, record: &DelimitedRecord| {
        out.push_str(new_slice(record));
        if new.ending(record.last_line) != LineEnding::None {
            out.push_str(default.as_str());
        }
    };
    // 原记录 canonical → 结束符位图（内嵌 + 记录结束符并集，同内容不同结束符
    // 全保留）。惰性构建；预算超限/记录过密时插入一律拒绝而不是猜结束符。
    let mut orig_endings_by_content: Option<std::collections::HashMap<String, u8>> = None;
    let mut insert_guard = |record: &DelimitedRecord| -> Result<(), String> {
        if content_index_budget_exceeded || orig_records.len() > 500_000 {
            return Err(reject("记录数过密，无法确认内嵌换行可无损保留".to_string()));
        }
        let map = orig_endings_by_content.get_or_insert_with(|| {
            let mut map = std::collections::HashMap::with_capacity(orig_records.len());
            for record in &orig_records {
                let raw = orig_slice(record);
                let mut bits = 0u8;
                let bytes = raw.as_bytes();
                let mut i = 0usize;
                while i < bytes.len() {
                    if bytes[i] == b'\r' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                            bits |= ending_bits(LineEnding::Crlf);
                            i += 2;
                            continue;
                        }
                        bits |= ending_bits(LineEnding::Cr);
                    } else if bytes[i] == b'\n' {
                        bits |= ending_bits(LineEnding::Lf);
                    }
                    i += 1;
                }
                bits |= ending_bits(orig.ending(record.last_line));
                *map.entry(canonical(raw)).or_insert(0) |= bits;
            }
            map
        });
        if let Some(bits) = map.get(&canonical(new_slice(record))) {
            if bits & non_default_ending_bits(default) != 0 {
                return Err(reject(
                    "新插入的记录与原文档中带非默认换行符的记录同文，无法确定应使用的换行符"
                        .to_string(),
                ));
            }
        }
        Ok(())
    };
    // 前缀/后缀按记录匹配（原始字节或归一化后一致）。
    let mut prefix = 0usize;
    while prefix < orig_records.len()
        && prefix < new_records.len()
        && matched(&orig_records[prefix], &new_records[prefix])
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < orig_records.len().saturating_sub(prefix)
        && suffix < new_records.len().saturating_sub(prefix)
        && matched(
            &orig_records[orig_records.len() - 1 - suffix],
            &new_records[new_records.len() - 1 - suffix],
        )
    {
        suffix += 1;
    }
    let new_mid_end = new_records.len().saturating_sub(suffix);
    let orig_mid_end = orig_records.len().saturating_sub(suffix);
    // codex R10 #23：未匹配中间区同时含跨行记录时，只有两侧的跨行记录按顺序
    // 一一对应（canonical 内容相等）才认为对应关系已确立；否则配对可能错位
    // （例如原多行记录被配上新单行记录、新多行记录被当成插入），会悄悄把字段
    // 内嵌的 CRLF 改写成 LF。此类歧义一律拒绝保存。
    let record_is_multiline = |record: &DelimitedRecord| record.last_line > record.first_line;
    let mid_orig_records = &orig_records[prefix..orig_mid_end];
    let mid_new_records = &new_records[prefix..new_mid_end];
    let orig_mid_has_multiline = mid_orig_records.iter().any(&record_is_multiline);
    let new_mid_has_multiline = mid_new_records.iter().any(&record_is_multiline);
    if (orig_mid_has_multiline || new_mid_has_multiline)
        && !mid_orig_records.is_empty()
        && !mid_new_records.is_empty()
    {
        let orig_multi: Vec<&DelimitedRecord> = mid_orig_records
            .iter()
            .filter(|record| record_is_multiline(record))
            .collect();
        let new_multi: Vec<&DelimitedRecord> = mid_new_records
            .iter()
            .filter(|record| record_is_multiline(record))
            .collect();
        let correspondence_established = orig_multi.len() == new_multi.len()
            && orig_multi
                .iter()
                .zip(new_multi.iter())
                .all(|(orig_record, new_record)| {
                    canonical(orig_slice(orig_record)) == canonical(new_slice(new_record))
                });
        if !correspondence_established {
            return Err(reject(
                "本次修改的未匹配区域包含无法一一对应的跨行记录，无法无歧义还原其内嵌换行"
                    .to_string(),
            ));
        }
    }
    let mut out = String::with_capacity(
        submitted
            .len()
            .saturating_add(new_records.len())
            .saturating_add(32),
    );
    for (offset, record) in orig_records[..prefix].iter().enumerate() {
        copy_original(
            &mut out,
            record,
            offset + 1 < new_records.len(),
            new.ending(new_records[offset].last_line) != LineEnding::None,
        );
    }
    // 中间区：记录级内容前瞻对齐（窗口内找插入/删除锚点，找不到则原位改写）。
    const ALIGN_WINDOW: usize = 16;
    let mut orig_mid = prefix;
    let mut new_mid = prefix;
    while new_mid < new_mid_end {
        if orig_mid < orig_mid_end && matched(&orig_records[orig_mid], &new_records[new_mid]) {
            copy_original(
                &mut out,
                &orig_records[orig_mid],
                new_mid + 1 < new_records.len(),
                new.ending(new_records[new_mid].last_line) != LineEnding::None,
            );
            orig_mid += 1;
            new_mid += 1;
            continue;
        }
        let mut new_skip: Option<usize> = None;
        if orig_mid < orig_mid_end {
            for skip in 1..=ALIGN_WINDOW {
                let candidate = new_mid + skip;
                if candidate >= new_mid_end {
                    break;
                }
                if matched(&orig_records[orig_mid], &new_records[candidate]) {
                    new_skip = Some(skip);
                    break;
                }
            }
        }
        let mut orig_skip: Option<usize> = None;
        for skip in 1..=ALIGN_WINDOW {
            let candidate = orig_mid + skip;
            if candidate >= orig_mid_end {
                break;
            }
            if matched(&orig_records[candidate], &new_records[new_mid]) {
                orig_skip = Some(skip);
                break;
            }
        }
        match (new_skip, orig_skip) {
            (Some(new_skip), None) => {
                for offset in 0..new_skip {
                    let record = &new_records[new_mid + offset];
                    insert_guard(record)?;
                    rebuild_submitted(&mut out, record);
                }
                new_mid += new_skip;
            }
            (None, Some(orig_skip)) => {
                orig_mid += orig_skip;
            }
            (Some(new_skip), Some(orig_skip)) => {
                if orig_skip <= new_skip {
                    orig_mid += orig_skip;
                } else {
                    for offset in 0..new_skip {
                        let record = &new_records[new_mid + offset];
                        insert_guard(record)?;
                        rebuild_submitted(&mut out, record);
                    }
                    new_mid += new_skip;
                }
            }
            (None, None) => {
                if orig_mid < orig_mid_end {
                    // 原位改写：任一侧是跨行记录（双侧或单侧替换）都拒绝——改写
                    // 多行记录或把单行记录改写成多行记录都会让内嵌换行无法无歧义
                    // 映射（codex R9 #15 / R10 #23）。
                    let orig_record = &orig_records[orig_mid];
                    let new_record = &new_records[new_mid];
                    if record_is_multiline(orig_record) || record_is_multiline(new_record) {
                        return Err(reject(
                            "本次修改改写了包含内嵌换行的记录，无法无歧义还原其内嵌换行"
                                .to_string(),
                        ));
                    }
                    rebuild_submitted(&mut out, new_record);
                    orig_mid += 1;
                    new_mid += 1;
                } else {
                    let record = &new_records[new_mid];
                    insert_guard(record)?;
                    rebuild_submitted(&mut out, record);
                    new_mid += 1;
                }
            }
        }
    }
    for (offset, record) in orig_records[orig_mid_end..].iter().enumerate() {
        copy_original(
            &mut out,
            record,
            new_mid_end + offset + 1 < new_records.len(),
            new.ending(new_records[new_mid_end + offset].last_line) != LineEnding::None,
        );
    }
    Ok(out.into_bytes())
}

/// 保存的阻塞实现（codex R8 #22 抽出）：外部快照导回需要在同一个阻塞任务里
/// 持有 EXTERNAL_SNAPSHOT_OPS_LOCK 直到保存完成，不能先释放锁再 await 保存。
#[allow(clippy::too_many_arguments)]
fn save_document_blocking(
    session: rclaw_store::SessionStore,
    roots: Vec<(PathBuf, String)>,
    home: PathBuf,
    layout: Layout,
    id: String,
    expected_version: String,
    content: String,
) -> Result<String, String> {
    let docs = session.documents();
    let content_bytes = content.into_bytes();
    let record = docs
        .get(&id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "文档不存在".to_string())?;
    if record.kind != "file" {
        return Err("只读引用不支持原地编辑，请另存副本".to_string());
    }
    if record.status != "available" {
        return Err("文档已删除或待核对，无法保存".to_string());
    }
    if record_is_sensitive(&record) {
        return Err("敏感配置/凭据文件不允许在文档浏览器中编辑".to_string());
    }
    // codex R9 #23：缺少对象身份的既有记录不能进入可信保存（写前/写后 CAS 都
    // 依赖对象身份），要求先重新扫描核对后再编辑。
    if record.file_identity.is_empty() {
        return Err("文档对象身份尚未核对，请先重新扫描文档列表后再编辑".to_string());
    }
    if !record_is_trusted_document(&docs, &record)? {
        return Err("该文档来源尚未确认，不允许在文档浏览器中编辑".to_string());
    }
    if !root_is_authorized(&roots, &record.root_key) {
        return Err("文档所在项目目录未授权或已失效，无法保存".to_string());
    }
    let ext = if record.ext.is_empty() {
        normalized_ext(&record.name)
    } else {
        record.ext.clone()
    };
    if !is_text_ext(&ext) {
        return Err("该格式暂不支持内置编辑（可另存副本或用系统应用编辑）".to_string());
    }
    if content_bytes.contains(&0) || content_bytes.len() as u64 > MEDIA_MAX_BYTES {
        return Err("内容包含 NUL 或超过大小上限，无法保存".to_string());
    }
    let expected = expected_version.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("缺少有效的文件版本，请重新打开文档".to_string());
    }
    let content_text = std::str::from_utf8(&content_bytes)
        .map_err(|_| "内容不是有效 UTF-8，无法保存".to_string())?;
    validate_structured_text(&ext, content_text)?;
    let full_pre = resolve_doc_file(&record)?;
    let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) else {
        return Err("文档所在项目目录未授权或已失效，无法保存".to_string());
    };
    let lock = rclaw_tools::files::workspace_file_mutation_lock(&full_pre.to_string_lossy());
    let _guard = lock.blocking_lock();
    // 等待文件锁期间项目授权可能已被撤销/目录已失效：锁内按当前授权重新核对。
    let fresh_roots = authorized_roots_for(&home, &layout, Some(&session));
    if !root_is_authorized(&fresh_roots, &record.root_key) {
        return Err("文档所在项目目录未授权或已失效，无法保存".to_string());
    }
    reconcile_pending_edit_transition(&session, &record.root_key, &record.rel_path)?;
    let full = revalidate_locked_path(root, &record.rel_path, &record.file_identity)?;
    let current = {
        let mut handle = open_verified_handle(&full)?;
        let mut bytes = Vec::new();
        (&mut handle)
            .take(MEDIA_MAX_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| format!("读取文档失败: {e}"))?;
        if bytes.len() as u64 > MEDIA_MAX_BYTES {
            return Err("文档超过编辑大小上限".to_string());
        }
        bytes
    };
    let current_sha = super::doc_sha256_hex(&current);
    if current_sha != expected {
        return Err("文档已被其它程序（或 agent）改写，保存被拒绝；请重新打开再编辑".to_string());
    }
    let original_text = std::str::from_utf8(&current)
        .map_err(|_| "当前文档不是有效 UTF-8，无法安全保存".to_string())?;
    let delimiter = match ext.as_str() {
        "csv" => Some(','),
        "tsv" => Some('\t'),
        _ => None,
    };
    let write_bytes = preserve_line_endings(original_text, content_text, delimiter)?;
    if write_bytes.len() as u64 > MEDIA_MAX_BYTES {
        return Err("转换换行后内容超过编辑大小上限，无法保存".to_string());
    }
    // codex R10 #22：写前校验重建结果的 CSV/TSV 结构（字段数/引号闭合/记录边界），
    // 任何换行重建错位（例如上一记录缺终止符导致记录拼接）都在落盘前拒绝。
    if let Some(delimiter) = delimiter {
        let reconstructed = std::str::from_utf8(&write_bytes)
            .map_err(|_| "重建后的表格内容不是有效 UTF-8，无法保存".to_string())?;
        validate_delimited_text(delimiter, reconstructed)
            .map_err(|e| format!("重建后的 CSV/TSV 结构校验失败，未保存：{e}"))?;
    }
    let (new_version, new_identity) = atomic_replace_verified(
        root,
        &record.rel_path,
        &record.file_identity,
        &expected,
        &write_bytes,
    )?;
    let size = write_bytes.len() as i64;
    let modified_at = std::fs::metadata(&full)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    match docs.update_trusted_existing_outcome(
        &record.root_key,
        &record.rel_path,
        size,
        &new_version,
        modified_at,
        &record.file_identity,
        &new_identity,
        None,
    ) {
        Ok(TrustedExistingUpdate::Updated) => Ok(new_version),
        // 索引行不存在（codex R7 #45）：无可核对对象，静默成功（绝不按
        // 失败入队一条永远无法解析的核对记录——例如记录刚被删除/退役）。
        Ok(TrustedExistingUpdate::NoIndexRow) => Ok(new_version),
        Ok(TrustedExistingUpdate::Rejected) => {
            let recorded = record_document_reconciliation(
                &session,
                serde_json::json!({
                    "doc_id": id,
                    "root_key": record.root_key,
                    "rel_path": record.rel_path,
                    "previous_identity": record.file_identity,
                    "new_identity": new_identity,
                    "version": new_version,
                    "size": size,
                    "modified_at": modified_at,
                }),
            );
            if recorded.is_ok() {
                Err(format!(
                    "文件已保存（新版本 {new_version}），但文档索引记录已变化，未刷新索引；已记录待核对，请稍后重新扫描文档"
                ))
            } else {
                Err(format!(
                    "文件已保存（新版本 {new_version}），但文档索引记录已变化且待核对记录写入失败；请重新扫描文档"
                ))
            }
        }
        Err(error) => {
            let recorded = record_document_reconciliation(
                &session,
                serde_json::json!({
                    "doc_id": id,
                    "root_key": record.root_key,
                    "rel_path": record.rel_path,
                    "previous_identity": record.file_identity,
                    "new_identity": new_identity,
                    "version": new_version,
                    "size": size,
                    "modified_at": modified_at,
                }),
            );
            if recorded.is_ok() {
                Err(format!(
                    "文件已保存（新版本 {new_version}），但文档索引刷新失败（{error}）；已记录待核对，请稍后重新扫描文档"
                ))
            } else {
                Err(format!(
                    "文件已保存（新版本 {new_version}），但文档索引刷新失败（{error}），且待核对记录写入失败；请重新扫描文档"
                ))
            }
        }
    }
}

/// 保存文本类文档（MD / TXT / CSV / TSV / JSON / JSONL / HTML）：精确版本校验 +
/// 文件变更锁 + 同句柄写回（拒绝校验后路径替换）；不可变来源/二进制格式只读。
#[tauri::command]
pub async fn document_save(
    state: State<'_, AppState>,
    id: String,
    expected_version: String,
    content: String,
) -> Result<String, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let roots = authorized_roots(&state);
    let home = state.home.clone();
    let layout = layout_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        save_document_blocking(session, roots, home, layout, id, expected_version, content)
    })
    .await
    .map_err(|e| format!("保存文档任务失败: {e}"))?
}

#[derive(Debug, serde::Serialize)]
pub struct DocumentCopyDto {
    pub doc_id: String,
    pub name: String,
}

/// 把已核对快照流式写入已打开的独占目标文件（边读边算 SHA-256 校验版本）。
/// 开始流式读取前先核对实际打开句柄的对象身份 == 选中记录的身份，防止
/// 字节相同的替换对象继承原文档的来源/收藏。
fn copy_verified_into_file(
    full: &Path,
    expected_version: &str,
    expected_identity: &str,
    dest_file: &mut std::fs::File,
) -> Result<(String, u64), String> {
    let mut source =
        rclaw_tools::files::open_regular_file(full).map_err(|e| format!("打开文档失败: {e}"))?;
    let real = super::handle_path(&source).ok_or_else(|| "无法核对文档真实路径".to_string())?;
    let real = super::normalize_handle_path(real);
    if !super::same_path_key(&real, full) {
        return Err("文档在复制前发生变化，请重试".to_string());
    }
    let meta = source
        .metadata()
        .map_err(|e| format!("读取文档失败: {e}"))?;
    if !meta.is_file() || is_redirect_meta(&meta) {
        return Err("文档路径不是普通文件".to_string());
    }
    let expected_identity = expected_identity.trim();
    let source_identity = rclaw_store::document::file_object_identity_from_handle(&source);
    if expected_identity.is_empty()
        || source_identity.is_empty()
        || source_identity != expected_identity
    {
        return Err("源文件对象与选中文档记录不一致或身份不可核对，已取消操作".to_string());
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = match source.read(&mut buffer) {
            Ok(read) => read,
            Err(error) => return Err(format!("读取文档失败: {error}")),
        };
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        if let Err(error) = dest_file.write_all(&buffer[..read]) {
            return Err(format!("写入副本失败: {error}"));
        }
        total = total.saturating_add(read as u64);
    }
    dest_file
        .sync_all()
        .map_err(|e| format!("同步副本失败: {e}"))?;
    let version: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if version != expected_version.trim().to_ascii_lowercase() {
        return Err("文档版本已变化，请重新打开后再操作".to_string());
    }
    Ok((version, total))
}

/// 创建独立副本：新文件与文档 ID（同名递增），不继承星标/查看时间；保留原件来源信息。
#[tauri::command]
pub async fn document_copy(
    state: State<'_, AppState>,
    id: String,
    expected_version: String,
) -> Result<DocumentCopyDto, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let roots = authorized_roots(&state);
    let home = state.home.clone();
    let sync = state.sync();
    tauri::async_runtime::spawn_blocking(move || {
        let docs = session.documents();
        let record = docs
            .get(&id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "文档不存在".to_string())?;
        if record.status != "available" {
            return Err("文档已删除或待核对，无法创建副本".to_string());
        }
        if record_is_sensitive(&record) {
            return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
        }
        if record.kind == "sync_ref" {
            let engine = sync
                .as_ref()
                .ok_or_else(|| "多端同步未启用，无法读取同步引用".to_string())?;
            let storage = storage_workspace_root(&home);
            let dir = ensure_dir_no_redirect(&storage, "output/documents")?;
            let trusted = TrustedDir::open_within(&storage, &dir)?;
            // 先写入受隐藏随机名 + 0600 权限的私有暂存文件，核对完摘要后再以
            // 不覆盖硬链接发布到最终可见名；拒绝的字节/中断的半成品不暴露。
            let (temp, mut file) = create_private_staging(&trusted, "copy")?;
            let staging_identity = rclaw_store::document::file_object_identity_from_handle(&file);
            if staging_identity.is_empty() {
                drop(file);
                return Err("复制暂存文件身份不可用".to_string());
            }
            let (version, _size) = match stream_sync_ref_into_file(
                engine,
                &record,
                SYNC_STREAM_MAX_BYTES,
                &mut file,
            ) {
                Ok(result) => result,
                Err(error) => {
                    drop(file);
                    remove_staging_if_owned(&temp, &staging_identity);
                    return Err(error);
                }
            };
            drop(file);
            trusted.verify()?;
            let expected = expected_version.trim().to_ascii_lowercase();
            if expected != record.version.to_ascii_lowercase() && expected != version {
                remove_staging_if_owned(&temp, &staging_identity);
                return Err("同步附件版本已变化，请重新打开后再操作".to_string());
            }
            let (dest, copy_identity) = match publish_private_file(
                &trusted,
                &temp,
                &staging_identity,
                &version,
                &record.name,
            ) {
                Ok(dest) => dest,
                Err(error) => {
                    remove_staging_if_owned(&temp, &staging_identity);
                    return Err(error);
                }
            };
            remove_staging_if_owned(&temp, &staging_identity);
            let new_name = dest
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| record.name.clone());
            let (version_now, size_now, modified_at, copy_identity_now) =
                verified_file_facts_checked(&dest, &storage, &copy_identity)
                    .map_err(|e| format!("核对副本失败: {}", String::from(e)))?;
            if version_now != version {
                return Err("副本发布后内容与写入版本不一致，已取消登记".to_string());
            }
            let rel_new = format!("output/documents/{new_name}");
            let root_key = storage.to_string_lossy().into_owned();
            let ext = normalized_ext(&new_name);
            let created = docs
                .upsert_copy_with_identity(
                    &record.doc_id,
                    &root_key,
                    &rel_new,
                    &new_name,
                    &ext,
                    size_now,
                    &version_now,
                    modified_at,
                    &copy_identity_now,
                    true,
                )
                .map_err(|e| e.to_string())?;
            return Ok(DocumentCopyDto {
                doc_id: created.doc_id,
                name: created.name,
            });
        }

        if record.kind != "file" {
            return Err("只读引用不支持创建副本".to_string());
        }
        if !root_is_authorized(&roots, &record.root_key) {
            return Err("文档所在项目目录未授权或已失效".to_string());
        }
        let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) else {
            return Err("文档所在项目目录未授权或已失效".to_string());
        };
        let full = resolve_doc_file(&record)?;
        let dir = full
            .parent()
            .ok_or_else(|| "文档目录不可用".to_string())?
            .to_path_buf();
        let base_name = full
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| record.name.clone());
        let canon_full = full.canonicalize().map_err(|e| e.to_string())?;
        let trusted = TrustedDir::open_within(root, &dir)?;
        // 私有暂存（0600）+ 摘要核对后再发布可见文件名；默认权限不放宽私有源文件。
        let (temp, mut dest_file) = create_private_staging(&trusted, "copy")?;
        let staging_identity = rclaw_store::document::file_object_identity_from_handle(&dest_file);
        if staging_identity.is_empty() {
            drop(dest_file);
            return Err("复制暂存文件身份不可用".to_string());
        }
        let copied = copy_verified_into_file(
            &canon_full,
            &expected_version,
            &record.file_identity,
            &mut dest_file,
        );
        drop(dest_file);
        let (version, _) = match copied {
            Ok(result) => result,
            Err(error) => {
                remove_staging_if_owned(&temp, &staging_identity);
                return Err(error);
            }
        };
        trusted.verify()?;
        let (dest, copy_identity) =
            match publish_private_file(&trusted, &temp, &staging_identity, &version, &base_name) {
                Ok(dest) => dest,
                Err(error) => {
                    remove_staging_if_owned(&temp, &staging_identity);
                    return Err(error);
                }
            };
        remove_staging_if_owned(&temp, &staging_identity);
        let new_name = dest
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or(base_name);
        let (version_now, size, modified_at, copy_identity_now) =
            verified_file_facts_checked(&dest, root, &copy_identity)
                .map_err(|e| format!("核对副本失败: {}", String::from(e)))?;
        if version_now != version {
            return Err("副本发布后内容与写入版本不一致，已取消登记".to_string());
        }
        let copy_identity = copy_identity_now;
        let version = version_now;
        let rel_new = record
            .rel_path
            .rsplit_once('/')
            .map(|(prefix, _)| format!("{prefix}/{new_name}"))
            .unwrap_or_else(|| new_name.clone());
        let ext = normalized_ext(&new_name);
        let created = docs
            .upsert_copy_with_identity(
                &record.doc_id,
                &record.root_key,
                &rel_new,
                &new_name,
                &ext,
                size,
                &version,
                modified_at,
                &copy_identity,
                true,
            )
            .map_err(|e| e.to_string())?;
        Ok(DocumentCopyDto {
            doc_id: created.doc_id,
            name: created.name,
        })
    })
    .await
    .map_err(|e| format!("创建副本任务失败: {e}"))?
}

/// 只恢复文档索引的可见性，不修改源文件或编辑授权。
#[tauri::command]
pub async fn document_hidden(
    state: State<'_, AppState>,
    restore: Option<String>,
) -> Result<Vec<(String, String)>, String> {
    let docs = state.session().ok_or("agent 尚未启动")?.documents();
    let roots = authorized_roots(&state);
    run_blocking("读取已隐藏文档", move || {
        let records = docs.list_records(true, false).map_err(|e| e.to_string())?;
        let mut remaining = Vec::new();
        let mut found = false;
        for doc in records {
            if !doc.hidden
                || record_is_sensitive(&doc)
                || (doc.kind != "sync_ref" && !root_is_authorized(&roots, &doc.root_key))
            {
                continue;
            }
            if restore.as_ref() == Some(&doc.doc_id) {
                found = docs
                    .set_hidden(&doc.doc_id, false)
                    .map_err(|e| e.to_string())?;
            } else {
                remaining.push((doc.doc_id, doc.name));
            }
        }
        if restore.is_some() && !found {
            return Err("文档已变化，请重新打开隐藏列表".to_string());
        }
        Ok(remaining)
    })
    .await
}

/// 设置收藏状态（重复请求幂等；不改源文件）。
#[tauri::command]
pub async fn document_favorite(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<bool, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let existed = session
        .documents()
        .set_favorite(&id, enabled)
        .map_err(|e| e.to_string())?;
    if !existed {
        return Err("文档不存在（可能已被移出列表）".to_string());
    }
    Ok(true)
}

/// 删除结果（codex R7 #19）：「退役索引记录」与「源文件已核验删除」是两种
/// 不同的结局——UI 只能在后者成立时宣告源删除/关闭草稿。
#[derive(Debug, serde::Serialize)]
pub struct DocumentDeleteOutcome {
    /// 源文件已按句柄核验删除（仅 delete_source=true 且删除成功）。
    pub source_deleted: bool,
    /// 仅退役索引记录/移出列表（记录缺失、只隐藏），源文件未验证删除。
    pub retired: bool,
}

/// 删除文档：确认源文件版本后删除源文件并移除两个入口的索引；文件删除失败保留索引与星标。
/// 只读同步引用仅隐藏记录（移出列表），不动同步对象。
#[tauri::command]
pub async fn document_delete(
    state: State<'_, AppState>,
    id: String,
    expected_version: String,
    delete_source: Option<bool>,
) -> Result<DocumentDeleteOutcome, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let roots = authorized_roots(&state);
    let home = state.home.clone();
    let layout = layout_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let docs = session.documents();
        let record = docs
            .get(&id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "文档不存在".to_string())?;
        // 敏感配置/凭据文件（含只读同步引用）拒绝任何删除/移出操作（codex R8 #19）。
        if record_is_sensitive(&record) {
            return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
        }
        // codex R8 #18 / R9 #24：未确认来源的启发式发现不得永久删除源文件；只能
        // 移出列表或先核对来源（与编辑权限同一判据：已确认来源或持久编辑信任）。
        // 缺少对象身份的记录也不能物理删除（无法保证删的是被确认的那个对象）。
        if record.kind == "file" && delete_source.unwrap_or(false) {
            if record.file_identity.is_empty() {
                return Err(
                    "该文档对象身份尚未核对，不允许永久删除源文件；请先重新扫描文档".to_string(),
                );
            }
            if !record_is_trusted_document(&docs, &record)? {
                return Err(
                    "该文档来源尚未确认，不允许永久删除源文件；可改为「移出列表」或先核对来源"
                        .to_string(),
                );
            }
        }
        if record.kind != "file" {
            // 只读引用：移出列表（保留隐藏记录，扫描不重新出现）。
            docs.set_hidden(&id, true).map_err(|e| e.to_string())?;
            return Ok(DocumentDeleteOutcome {
                source_deleted: false,
                retired: true,
            });
        }
        if record.status != "available" {
            // 退役缺失/待核对记录时也必须留下墓碑：否则同路径重建的文件会复用
            // 确定性原始 ID，旧链接/旧来源保护全部失效。这是「记录退役」，不是
            // 「源文件已验证删除」（文件可能早已回归）——UI 不得据此宣告源删除。
            match docs.tombstone_if_identity(&record) {
                Ok(true) => {
                    return Ok(DocumentDeleteOutcome {
                        source_deleted: false,
                        retired: true,
                    })
                }
                Ok(false) => {
                    let current = docs.get(&id).map_err(|e| e.to_string())?;
                    return match current {
                        None => Ok(DocumentDeleteOutcome {
                            source_deleted: false,
                            retired: true,
                        }),
                        Some(_) => Err("文档索引记录已变化，请重新扫描核对后再删除".to_string()),
                    };
                }
                Err(error) => return Err(format!("删除文档索引失败: {error}")),
            }
        }
        if !root_is_authorized(&roots, &record.root_key) {
            if delete_source.unwrap_or(false) {
                return Err("文档所在项目目录未授权或已失效，无法删除源文件".to_string());
            }
            docs.set_hidden(&id, true).map_err(|e| e.to_string())?;
            return Ok(DocumentDeleteOutcome {
                source_deleted: false,
                retired: true,
            });
        }
        // 本地文件默认「移出列表」只隐藏索引，不删除源文件；只有显式同意删除源文件
        // （delete_source=true）才走确认版本/对象身份后的源文件删除。
        if !delete_source.unwrap_or(false) {
            docs.set_hidden(&id, true).map_err(|e| e.to_string())?;
            return Ok(DocumentDeleteOutcome {
                source_deleted: false,
                retired: true,
            });
        }
        let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) else {
            return Err("文档所在项目目录未授权或已失效，无法删除".to_string());
        };
        let full = match resolve_doc_file(&record) {
            Ok(full) => full,
            Err(error) => {
                if is_confirmed_missing_error(&error) {
                    // 源文件确认已不在盘上：只能退役记录（不是本次验证的删除）。
                    match docs.tombstone_if_identity(&record) {
                        Ok(true) => {
                            return Ok(DocumentDeleteOutcome {
                                source_deleted: false,
                                retired: true,
                            })
                        }
                        Ok(false) => {
                            let current = docs.get(&id).map_err(|e| e.to_string())?;
                            return match current {
                                None => Ok(DocumentDeleteOutcome {
                                    source_deleted: false,
                                    retired: true,
                                }),
                                Some(_) => {
                                    Err("文档索引记录已变化，请重新扫描核对后再删除".to_string())
                                }
                            };
                        }
                        Err(error) => return Err(format!("删除文档索引失败: {error}")),
                    }
                }
                return Err(error);
            }
        };
        let lock = rclaw_tools::files::workspace_file_mutation_lock(&full.to_string_lossy());
        let _guard = lock.blocking_lock();
        // 等待文件锁期间项目授权可能已被撤销/目录已失效：锁内按当前授权重新核对。
        let fresh_roots = authorized_roots_for(&home, &layout, Some(&session));
        if !root_is_authorized(&fresh_roots, &record.root_key) {
            return Err("文档所在项目目录未授权或已失效，无法删除".to_string());
        }
        delete_verified_file(
            root,
            &record.rel_path,
            &expected_version,
            &record.file_identity,
        )?;
        match docs.tombstone_if_identity(&record) {
            Ok(true) => Ok(DocumentDeleteOutcome {
                source_deleted: true,
                retired: false,
            }),
            Ok(false) => Err(
                "文件已删除，但文档索引记录已变化且未写入删除标记；请重新扫描文档核对".to_string(),
            ),
            Err(error) => Err(format!("文件已删除但写入删除标记失败: {error}")),
        }
    })
    .await
    .map_err(|e| format!("删除文档任务失败: {e}"))?
}

#[derive(Debug, serde::Serialize)]
pub struct DocumentForwardDto {
    pub staged_rel: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub sha256: String,
}

/// 准备转发快照：核验当前版本后流式复制到工作区暂存
/// （media/cache/export/<rand>/<name>），返回可直接作为会话附件/系统分享源的相对路径。
/// 仅「转发到会话」应用 20 MiB 附件上限；系统分享/另存快照不套聊天附件限制。
#[tauri::command]
pub async fn document_forward(
    state: State<'_, AppState>,
    id: String,
    expected_version: String,
    target: Option<String>,
) -> Result<DocumentForwardDto, String> {
    const ATTACHMENT_MAX_BYTES: u64 = 20 * 1024 * 1024;
    let session = state.session().ok_or("agent 尚未启动")?;
    let roots = authorized_roots(&state);
    let home = state.home.clone();
    let is_session_target = target.as_deref() != Some("system");
    let sync = state.sync();
    tauri::async_runtime::spawn_blocking(move || {
        let docs = session.documents();
        let record = docs
            .get(&id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "文档不存在".to_string())?;
        if record.status != "available" {
            return Err("文档已删除或待核对，无法转发".to_string());
        }
        if record_is_sensitive(&record) {
            return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
        }
        if is_session_target && record.size as u64 > ATTACHMENT_MAX_BYTES {
            return Err("单个附件不能超过 20 MiB，请改用下载后手动发送".to_string());
        }
        // 转发附件可能长时间留在草稿/排队消息里：放独立的 uploads/forward（不参与
        // 导出缓存清扫），只有用户取消转发时才按签发记录显式丢弃。
        let (forward_dir, workspace_root) = super::ensure_workspace_dir(&home, "uploads/forward")
            .map_err(|e| format!("暂存目录不可用: {e}"))?;
        let staging_id = rclaw_sync::ids::random_hex::<6>();
        let dir = forward_dir.join(&staging_id);
        std::fs::create_dir(&dir).map_err(|e| format!("创建暂存目录失败: {e}"))?;
        let mut guard = StagingDirGuard::new(dir.clone());
        let name = if record.kind == "sync_ref" {
            Path::new(&record.name)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .ok_or_else(|| "同步附件名称非法".to_string())?
        } else {
            if record.kind != "file" {
                return Err("不支持的文档对象类型".to_string());
            }
            if !root_is_authorized(&roots, &record.root_key) {
                return Err("文档所在项目目录未授权或已失效".to_string());
            }
            let full = resolve_doc_file(&record)?;
            full.file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| record.name.clone())
        };
        let trusted_stage = TrustedDir::open_within(&workspace_root, &dir)?;
        let (staged, mut stage_file) = trusted_stage
            .create_unique(&name)
            .map_err(|e| format!("创建转发快照失败: {e}"))?;
        let staged_identity = rclaw_store::document::file_object_identity_from_handle(&stage_file);
        let dir_identity = rclaw_store::document::directory_object_identity(&dir);
        if staged_identity.is_empty() || dir_identity.is_empty() {
            drop(stage_file);
            return Err("转发暂存身份不可用".to_string());
        }
        guard.track_file(&staged, &staged_identity);
        let (sha256, size) = if record.kind == "sync_ref" {
            let engine = sync
                .as_ref()
                .ok_or_else(|| "多端同步未启用，无法读取同步引用".to_string())?;
            let limit = if is_session_target {
                ATTACHMENT_MAX_BYTES
            } else {
                SYNC_STREAM_MAX_BYTES
            };
            let (sha256, size) =
                match stream_sync_ref_into_file(engine, &record, limit, &mut stage_file) {
                    Ok(result) => result,
                    Err(error) => {
                        drop(stage_file);
                        remove_staging_if_owned(&staged, &staged_identity);
                        return Err(error);
                    }
                };
            drop(stage_file);
            let expected = expected_version.trim().to_ascii_lowercase();
            if expected != record.version.to_ascii_lowercase() && expected != sha256 {
                remove_staging_if_owned(&staged, &staged_identity);
                return Err("同步附件版本已变化，请重新打开后再操作".to_string());
            }
            (sha256, size)
        } else {
            let full = resolve_doc_file(&record)?;
            let canon = full.canonicalize().map_err(|e| e.to_string())?;
            let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) else {
                return Err("文档所在项目目录未授权或已失效".to_string());
            };
            if !canon.starts_with(root) || path_has_redirect(root, &canon) {
                return Err("文档路径越界或包含重解析点".to_string());
            }
            let copied = copy_verified_into_file(
                &canon,
                &expected_version,
                &record.file_identity,
                &mut stage_file,
            );
            drop(stage_file);
            match copied {
                Ok(result) => result,
                Err(error) => {
                    remove_staging_if_owned(&staged, &staged_identity);
                    return Err(error);
                }
            }
        };
        trusted_stage.verify()?;
        // 发布前复核暂存文件身份与摘要（同一句柄被外部改写/路径被替换都拒绝签发）。
        {
            let handle = open_verified_handle(&staged)?;
            let actual_identity = rclaw_store::document::file_object_identity_from_handle(&handle);
            let actual_digest = hash_regular_handle(&handle)?;
            if actual_identity != staged_identity || actual_digest != sha256 {
                return Err("转发快照在签发前发生变化，已取消".to_string());
            }
        }
        let rel =
            rel_string_under(&workspace_root, &staged).ok_or_else(|| "暂存路径异常".to_string())?;
        issued_staging_dirs()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(rel.clone(), (dir_identity, staged_identity));
        guard.disarm();
        let ext = normalized_ext(&name);
        Ok(DocumentForwardDto {
            staged_rel: rel,
            name,
            mime: mime_of(&ext).to_string(),
            size,
            sha256,
        })
    })
    .await
    .map_err(|e| format!("转发准备失败: {e}"))?
}

/// 私有下载暂存文件（工作区 media/cache/download 下随机名 0600）：先核对版本
/// 再发布到公开下载目录，未通过校验的字节不进入用户可见目录。
#[cfg(not(target_os = "android"))]
fn create_private_download_staging(home: &Path) -> Result<(PathBuf, std::fs::File), String> {
    let (dir, workspace_root) = super::ensure_workspace_dir(home, "media/cache/download")
        .map_err(|e| format!("暂存目录不可用: {e}"))?;
    let trusted = TrustedDir::open_within(&workspace_root, &dir)?;
    create_private_staging(&trusted, "dl")
}

/// 把已通过版本校验的暂存内容发布到下载目录：从仍打开的暂存句柄复制到目标
/// 目录内的私有临时文件，边复制边核对摘要；完成后以 hard_link 原子、不覆盖地
/// 占住最终文件名，并核验已发布对象的身份与内容摘要。发布的是本次重新核对过的
/// 私有副本，后续对暂存路径的替换/改写不会改变已发布字节。
#[cfg(not(target_os = "android"))]
fn publish_verified_download(
    _staging_path: &Path,
    staging_file: &mut std::fs::File,
    expected_digest: &str,
    dir: &Path,
    base_name: &str,
) -> Result<PathBuf, String> {
    use std::io::{Seek as _, SeekFrom};
    let wanted = expected_digest.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return Err("发布下载文件缺少校验摘要".to_string());
    }
    let trusted = TrustedDir::open(dir)?;
    let (temp, mut out) = create_private_staging(&trusted, "dl-pub")?;
    let out_identity = rclaw_store::document::file_object_identity_from_handle(&out);
    if out_identity.is_empty() {
        return Err("发布下载暂存文件身份不可用".to_string());
    }
    let copy_result: Result<(), String> = (|| {
        staging_file
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("读取暂存失败: {e}"))?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = staging_file
                .read(&mut buffer)
                .map_err(|e| format!("读取暂存失败: {e}"))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            out.write_all(&buffer[..read])
                .map_err(|e| format!("写入下载文件失败: {e}"))?;
        }
        out.sync_all()
            .map_err(|e| format!("同步下载文件失败: {e}"))?;
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if digest != wanted {
            return Err("发布下载文件校验失败".to_string());
        }
        Ok(())
    })();
    drop(out);
    if let Err(error) = copy_result {
        remove_staging_if_owned(&temp, &out_identity);
        return Err(error);
    }
    trusted.verify()?;
    let (dest, _) = match publish_private_file(&trusted, &temp, &out_identity, &wanted, base_name) {
        Ok(result) => result,
        Err(error) => {
            remove_staging_if_owned(&temp, &out_identity);
            return Err(error);
        }
    };
    remove_staging_if_owned(&temp, &out_identity);
    Ok(dest)
}

/// 安卓下载：把已核验/校验后的字节流入应用私有目录快照，再从同一私有快照交给
/// 系统下载桥；不经过工作区可写路径，避免校验后被工作区写者替换内容。
#[cfg(target_os = "android")]
fn android_save_private_snapshot<F>(home: &Path, name: &str, write: F) -> Result<String, String>
where
    F: FnOnce(&mut std::fs::File) -> Result<(String, u64), String>,
{
    // 私有暂存目录与分享/外部打开同一纪律（codex R7 #21）：canonical 根内
    // 无重定向创建 + 授权根内含校验打开。
    let home_canon = home
        .canonicalize()
        .map_err(|e| format!("应用数据目录不可用: {e}"))?;
    let share_root = ensure_dir_no_redirect(&home_canon, ".media_share")
        .map_err(|e| format!("创建私有暂存目录失败: {e}"))?;
    let rand = rclaw_sync::ids::random_hex::<6>();
    let dir = share_root.join(&rand);
    std::fs::create_dir(&dir).map_err(|e| format!("创建私有暂存目录失败: {e}"))?;
    let mut guard = StagingDirGuard::new(dir.clone());
    let trusted = TrustedDir::open_within(&home_canon, &dir)?;
    let (staged, mut file) = trusted.create_unique(name)?;
    let staging_identity = rclaw_store::document::file_object_identity_from_handle(&file);
    if staging_identity.is_empty() {
        return Err("私有暂存文件身份不可用".to_string());
    }
    guard.track_file(&staged, &staging_identity);
    let (digest, _) = write(&mut file)?;
    file.sync_all()
        .map_err(|e| format!("同步私有暂存失败: {e}"))?;
    drop(file);
    trusted.verify()?;
    let handle = open_verified_handle(&staged)?;
    let actual_identity = rclaw_store::document::file_object_identity_from_handle(&handle);
    let actual_digest = hash_regular_handle(&handle)?;
    if actual_identity != staging_identity || actual_digest != digest {
        return Err("私有暂存文件在交接前发生变化，已取消保存".to_string());
    }
    drop(handle);
    let outcome = rclaw_android::save_to_downloads(&staged.to_string_lossy())
        .map_err(|e| format!("保存到下载目录失败: {e}"))?;
    if let Some(reason) = outcome.strip_prefix("error:") {
        return Err(reason.to_string());
    }
    Ok(outcome)
}

/// 下载到本地（桌面 Downloads/RClaw、同名自动编号；Android MediaStore.Downloads）。
/// 下载不改变源文件、星标或查看时间；返回实际落点。
#[tauri::command]
pub async fn document_download(
    state: State<'_, AppState>,
    id: String,
    expected_version: String,
) -> Result<String, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let roots = authorized_roots(&state);
    let home = state.home.clone();
    let sync_engine = state.sync();
    tauri::async_runtime::spawn_blocking(move || {
        let docs = session.documents();
        let record = docs
            .get(&id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "文档不存在".to_string())?;
        if record.status != "available" {
            return Err("文档已删除或待核对，无法下载".to_string());
        }
        if record_is_sensitive(&record) {
            return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
        }
        if record.kind == "sync_ref" {
            let sync = sync_engine
                .as_ref()
                .ok_or_else(|| "多端同步未启用，无法读取同步引用".to_string())?;
            let name = Path::new(&record.name)
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "sync-attachment".to_string());
            #[cfg(not(target_os = "android"))]
            {
                let dir = super::downloads_dir(&home).join("RClaw");
                std::fs::create_dir_all(&dir).map_err(|e| format!("创建下载目录失败: {e}"))?;
                let (staging, mut file) = create_private_download_staging(&home)?;
                let staging_identity =
                    rclaw_store::document::file_object_identity_from_handle(&file);
                if staging_identity.is_empty() {
                    drop(file);
                    return Err("下载暂存文件身份不可用".to_string());
                }
                let downloaded =
                    stream_sync_ref_into_file(sync, &record, SYNC_STREAM_MAX_BYTES, &mut file);
                match downloaded {
                    Ok((sha256, _)) => {
                        let expected = expected_version.trim().to_ascii_lowercase();
                        if expected != record.version.to_ascii_lowercase() && expected != sha256 {
                            drop(file);
                            remove_staging_if_owned(&staging, &staging_identity);
                            return Err("同步附件版本已变化，请重新打开后再下载".to_string());
                        }
                        let dest =
                            publish_verified_download(&staging, &mut file, &sha256, &dir, &name);
                        drop(file);
                        remove_staging_if_owned(&staging, &staging_identity);
                        return Ok(dest?.to_string_lossy().into_owned());
                    }
                    Err(error) => {
                        drop(file);
                        remove_staging_if_owned(&staging, &staging_identity);
                        return Err(error);
                    }
                }
            }
            #[cfg(target_os = "android")]
            {
                let outcome = android_save_private_snapshot(&home, &name, |file| {
                    let (sha256, size) =
                        stream_sync_ref_into_file(sync, &record, SYNC_STREAM_MAX_BYTES, file)?;
                    let expected = expected_version.trim().to_ascii_lowercase();
                    if expected != record.version.to_ascii_lowercase() && expected != sha256 {
                        return Err("同步附件版本已变化，请重新打开后再下载".to_string());
                    }
                    Ok((sha256, size))
                })?;
                return match outcome {
                    result if result == "permission_requested" => {
                        Ok("permission_requested".to_string())
                    }
                    result if result == "ok" => Ok("系统「下载」目录".to_string()),
                    other => Ok(other),
                };
            }
        }
        if record.kind != "file" {
            return Err("不支持的文档对象类型".to_string());
        }
        if !root_is_authorized(&roots, &record.root_key) {
            return Err("文档所在项目目录未授权或已失效".to_string());
        }
        let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) else {
            return Err("文档所在项目目录未授权或已失效".to_string());
        };
        let full = resolve_doc_file(&record)?;
        let canon = full.canonicalize().map_err(|e| e.to_string())?;
        if !canon.starts_with(root) || path_has_redirect(root, &canon) {
            return Err("文档路径越界或包含重解析点".to_string());
        }
        let name = canon
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| record.name.clone());
        #[cfg(not(target_os = "android"))]
        {
            let dir = super::downloads_dir(&home).join("RClaw");
            std::fs::create_dir_all(&dir).map_err(|e| format!("创建下载目录失败: {e}"))?;
            let (staging, mut file) = create_private_download_staging(&home)?;
            let staging_identity = rclaw_store::document::file_object_identity_from_handle(&file);
            if staging_identity.is_empty() {
                drop(file);
                return Err("下载暂存文件身份不可用".to_string());
            }
            let copied = copy_verified_into_file(
                &canon,
                &expected_version,
                &record.file_identity,
                &mut file,
            );
            let dest = match copied {
                Ok((version, _)) => {
                    publish_verified_download(&staging, &mut file, &version, &dir, &name)
                }
                Err(error) => Err(error),
            };
            drop(file);
            remove_staging_if_owned(&staging, &staging_identity);
            Ok(dest?.to_string_lossy().into_owned())
        }
        #[cfg(target_os = "android")]
        {
            let outcome = android_save_private_snapshot(&home, &name, |file| {
                copy_verified_into_file(&canon, &expected_version, &record.file_identity, file)
            })?;
            match outcome {
                result if result == "permission_requested" => {
                    Ok("permission_requested".to_string())
                }
                result if result == "ok" => Ok("系统「下载」目录".to_string()),
                other => Ok(other),
            }
        }
    })
    .await
    .map_err(|e| format!("下载任务失败: {e}"))?
}

/// 丢弃转发暂存快照（取消选择器时清理 uploads/forward/<rand>/<name>）。
/// 只接受本进程签发过的精确相对路径；文件名必须是单一普通文件名分量（拒绝
/// 盘符/绝对路径/分隔符/冒号/点目录，防止 Windows PathBuf::join 逃出暂存目录）。
#[tauri::command]
pub async fn document_discard_staged(
    state: State<'_, AppState>,
    staged_rel: String,
) -> Result<(), String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (forward_dir, workspace_root) = super::ensure_workspace_dir(&home, "uploads/forward")
            .map_err(|e| format!("暂存目录不可用: {e}"))?;
        let cleaned = staged_rel.replace('\\', "/");
        let rel = cleaned.trim_start_matches('/');
        let parts: Vec<&str> = rel.split('/').collect();
        if parts.len() != 4
            || parts[0] != "uploads"
            || parts[1] != "forward"
            || parts[2].len() != 12
            || !parts[2].chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err("非法暂存路径".to_string());
        }
        let name = parts[3];
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.contains(':')
            || name.contains('\0')
        {
            return Err("非法暂存文件名".to_string());
        }
        {
            use std::path::Component;
            let mut components = Path::new(name).components();
            let ordinary = matches!(
                (components.next(), components.next()),
                (Some(Component::Normal(segment)), None) if segment == std::ffi::OsStr::new(name)
            );
            if !ordinary {
                return Err("非法暂存文件名".to_string());
            }
        }
        let rel_key = format!("uploads/forward/{}/{}", parts[2], name);
        let ws_canon = workspace_root
            .canonicalize()
            .map_err(|e| format!("工作区不可用: {e}"))?;
        if ws_canon != workspace_root {
            return Err("工作区身份已改变".to_string());
        }
        let issued = issued_staging_dirs()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&rel_key)
            .cloned()
            .ok_or_else(|| "暂存文件未签发或已清理".to_string())?;
        let mut dir = workspace_root.clone();
        for segment in ["uploads", "forward"] {
            dir.push(segment);
            let meta =
                std::fs::symlink_metadata(&dir).map_err(|e| format!("暂存目录不存在: {e}"))?;
            if is_redirect_meta(&meta) || !meta.is_dir() {
                return Err("暂存目录身份异常".to_string());
            }
        }
        if dir != forward_dir {
            return Err("暂存目录不匹配".to_string());
        }
        dir.push(parts[2]);
        let dir_meta =
            std::fs::symlink_metadata(&dir).map_err(|e| format!("暂存目录不存在: {e}"))?;
        if is_redirect_meta(&dir_meta) || !dir_meta.is_dir() {
            return Err("暂存目录身份异常".to_string());
        }
        if dir != forward_dir.join(parts[2]) {
            return Err("暂存目录越界".to_string());
        }
        let (registered_dir_identity, registered_file_identity) = issued;
        if rclaw_store::document::directory_object_identity(&dir) != registered_dir_identity {
            return Err("暂存目录身份与签发记录不符，已取消清理".to_string());
        }
        let file = dir.join(name);
        if file.parent() != Some(dir.as_path()) {
            return Err("非法暂存路径".to_string());
        }
        let lock = rclaw_tools::files::workspace_file_mutation_lock(&file.to_string_lossy());
        let _guard = lock.blocking_lock();
        let meta = std::fs::symlink_metadata(&file).map_err(|e| format!("暂存文件不存在: {e}"))?;
        if is_redirect_meta(&meta) || !meta.is_file() {
            return Err("暂存文件身份异常".to_string());
        }
        if file_identity_at(&file) != registered_file_identity {
            return Err("暂存文件对象已变化，已取消清理并保留签发记录".to_string());
        }
        // codex R10 #6：直接走独占隔离目录协议（原子 no-replace 移入私有 0700
        // 目录 → 核对身份 → 隔离内 unlinkat），不再先探测可覆盖 rename 候选；
        // 身份不符时按 no-replace 恢复原路径或保留隔离对象并在错误中返回位置。
        #[cfg(unix)]
        {
            quarantine_delete_verified(&file, &registered_file_identity, None)
                .map_err(|error| format!("清理暂存文件失败：{error}，已保留签发记录"))?;
        }
        #[cfg(not(unix))]
        {
            if !unlink_owned_handle_bound(&file, &registered_file_identity) {
                return Err(
                    "清理暂存文件失败：无法确立对象所有权，已保留对象并保留签发记录".to_string(),
                );
            }
        }
        issued_staging_dirs()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&rel_key);
        // 只删除空目录（非空会失败），绝不递归删除。
        let _ = std::fs::remove_dir(&dir);
        Ok(())
    })
    .await
    .map_err(|e| format!("清理暂存失败: {e}"))?
}

fn external_snapshot_base(home: &Path) -> Result<PathBuf, String> {
    let home_canon = home
        .canonicalize()
        .map_err(|e| format!("应用数据目录不可用: {e}"))?;
    ensure_dir_no_redirect(&home_canon, ".doc_open").map_err(|e| format!("打开暂存目录不可用: {e}"))
}

fn external_snapshot_single_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(':')
        && !name.contains('\0')
}

/// 读取某份外部打开快照的归属元数据，并核对快照目录/文件没有重解析点。
fn load_external_snapshot_meta(
    base: &Path,
    snapshot_id: &str,
) -> Result<(PathBuf, serde_json::Value, PathBuf), String> {
    if snapshot_id.is_empty()
        || snapshot_id.len() > 64
        || !snapshot_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("非法快照标识".to_string());
    }
    let dir = base.join(snapshot_id);
    let dir_meta = std::fs::symlink_metadata(&dir).map_err(|e| format!("快照不存在: {e}"))?;
    if is_redirect_meta(&dir_meta) || !dir_meta.is_dir() {
        return Err("快照目录身份异常".to_string());
    }
    let dir_canon = dir.canonicalize().map_err(|e| format!("快照不可用: {e}"))?;
    if !dir_canon.starts_with(base) {
        return Err("快照目录越界".to_string());
    }
    let meta_path = dir_canon.join(".rclaw-open-meta.json");
    let meta_meta =
        std::fs::symlink_metadata(&meta_path).map_err(|e| format!("快照归属元数据缺失: {e}"))?;
    if is_redirect_meta(&meta_meta) || !meta_meta.is_file() {
        return Err("快照归属元数据身份异常".to_string());
    }
    let meta_handle = open_verified_handle(&meta_path)?;
    let mut raw = Vec::new();
    meta_handle
        .take(64 * 1024)
        .read_to_end(&mut raw)
        .map_err(|e| format!("读取快照元数据失败: {e}"))?;
    let meta: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|e| format!("快照元数据解析失败: {e}"))?;
    if meta
        .get("snapshot_id")
        .and_then(|value| value.as_str())
        .is_some_and(|value| value != snapshot_id)
    {
        return Err("快照归属元数据与目录不匹配".to_string());
    }
    let snapshot_name = meta
        .get("snapshot_name")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "快照归属元数据缺少文件名".to_string())?;
    if !external_snapshot_single_file_name(snapshot_name) {
        return Err("快照文件名非法".to_string());
    }
    let file = dir_canon.join(snapshot_name);
    let file_meta = std::fs::symlink_metadata(&file).map_err(|e| format!("快照文件不存在: {e}"))?;
    if is_redirect_meta(&file_meta) || !file_meta.is_file() {
        return Err("快照文件身份异常".to_string());
    }
    let file_canon = file
        .canonicalize()
        .map_err(|e| format!("快照文件不可用: {e}"))?;
    if !file_canon.starts_with(&dir_canon) || file_canon.parent() != Some(dir_canon.as_path()) {
        return Err("快照文件越界".to_string());
    }
    Ok((dir_canon, meta, file_canon))
}

/// 稳定读取外部快照（codex R9 #14）：与流式另存同一稳定源校验——同一句柄核对
/// 对象身份/路径身份/长度/修改时间，第一遍读取边算 SHA-256，第二遍从同一句柄
/// 重读重算摘要，并绑定检查时确认的对象身份与内容版本，防止外部编辑器截断/
/// 原位改写产生「自洽但撕裂」的文本被导回覆盖原文档。
fn read_external_snapshot_bytes(
    file: &Path,
    expected_identity: &str,
    expected_version: &str,
) -> Result<Vec<u8>, String> {
    use std::io::{Seek as _, SeekFrom};
    let mut handle = open_verified_handle(file)?;
    let identity_before = rclaw_store::document::file_object_identity_from_handle(&handle);
    if identity_before.is_empty()
        || identity_before != expected_identity
        || file_identity_at(file) != identity_before
    {
        return Err("快照对象身份与检查版本不一致，已取消导回".to_string());
    }
    let meta_before = handle
        .metadata()
        .map_err(|e| format!("读取快照信息失败: {e}"))?;
    if !meta_before.is_file() || meta_before.len() > MEDIA_MAX_BYTES {
        return Err("快照文件过大或类型异常".to_string());
    }
    let size_before = meta_before.len();
    let modified_before = meta_before.modified().ok();
    let mut hasher = Sha256::new();
    let mut bytes = Vec::with_capacity(size_before.min(MEDIA_MAX_BYTES) as usize);
    let mut buffer = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = handle
            .read(&mut buffer)
            .map_err(|e| format!("读取快照失败: {e}"))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MEDIA_MAX_BYTES {
            return Err("快照文件超过大小上限".to_string());
        }
        hasher.update(&buffer[..read]);
        bytes.extend_from_slice(&buffer[..read]);
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let meta_after = handle
        .metadata()
        .map_err(|e| format!("读取快照信息失败: {e}"))?;
    if total != size_before
        || meta_after.len() != size_before
        || meta_after.modified().ok() != modified_before
        || rclaw_store::document::file_object_identity_from_handle(&handle) != identity_before
        || file_identity_at(file) != identity_before
    {
        return Err(
            "外部快照在导回读取期间发生变化（可能被外部编辑器改写），已取消导回".to_string(),
        );
    }
    if !expected_version.trim().is_empty() && digest != expected_version.trim().to_ascii_lowercase()
    {
        return Err("快照内容与检查版本不一致，已取消导回".to_string());
    }
    handle
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("重读外部快照失败: {e}"))?;
    let mut second = Sha256::new();
    let mut second_total: u64 = 0;
    loop {
        let read = handle
            .read(&mut buffer)
            .map_err(|e| format!("重读外部快照失败: {e}"))?;
        if read == 0 {
            break;
        }
        second_total = second_total.saturating_add(read as u64);
        second.update(&buffer[..read]);
    }
    let second_digest: String = second
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let meta_final = handle
        .metadata()
        .map_err(|e| format!("读取快照信息失败: {e}"))?;
    if second_total != size_before
        || second_digest != digest
        || meta_final.len() != size_before
        || meta_final.modified().ok() != modified_before
        || rclaw_store::document::file_object_identity_from_handle(&handle) != identity_before
        || file_identity_at(file) != identity_before
    {
        return Err(
            "外部快照在导回读取期间发生变化（可能被外部编辑器改写），已取消导回".to_string(),
        );
    }
    Ok(bytes)
}

/// 一次外部快照检查确认的对象身份与内容版本（codex R8 #21）：确认框展示的是
/// 这些具体对象；清理必须绑定到它们，检查之后被外部编辑器改写/替换的条目
/// 一律保留，不再只凭 snapshot_id 递归删除整个目录。
#[derive(Clone)]
struct ExternalSnapshotBinding {
    base: PathBuf,
    dir_identity: String,
    meta_identity: String,
    meta_version: String,
    file_identity: String,
    file_version: String,
}

/// 一次检查展示的快照绑定集合 + 检查令牌（codex R9 #11）：清理/导回必须携带
/// 展示时返回的令牌，只能操作该次检查确认过的对象版本；再次检查会签发新令牌
/// 并替换绑定，旧确认不能授权删除/导回第二次检查里的新版本。
#[derive(Clone)]
struct InspectedExternalSnapshots {
    token: String,
    bindings: std::collections::HashMap<String, ExternalSnapshotBinding>,
}

static EXTERNAL_SNAPSHOT_INSPECTED: std::sync::OnceLock<
    std::sync::Mutex<Option<InspectedExternalSnapshots>>,
> = std::sync::OnceLock::new();

fn inspected_external_snapshots() -> &'static std::sync::Mutex<Option<InspectedExternalSnapshots>> {
    EXTERNAL_SNAPSHOT_INSPECTED.get_or_init(|| std::sync::Mutex::new(None))
}

fn lookup_inspected_snapshot(
    base: &Path,
    token: &str,
    snapshot_id: &str,
) -> Result<ExternalSnapshotBinding, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("缺少外部快照检查令牌，请重新检查后再试".to_string());
    }
    let guard = inspected_external_snapshots()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(inspected) = guard.as_ref() else {
        return Err("外部快照检查已过期，请重新检查后再试".to_string());
    };
    if inspected.token != token {
        return Err("外部快照检查令牌已过期，请重新检查后再试".to_string());
    }
    let Some(binding) = inspected.bindings.get(snapshot_id) else {
        return Err("该快照不在本次检查结果中，已拒绝操作".to_string());
    };
    if binding.base.as_path() != base {
        return Err("快照目录已变化，请重新检查后再试".to_string());
    }
    Ok(binding.clone())
}

/// 解析并核对一份外部快照：目录身份、归属元数据与快照文件的对象身份 + 内容
/// 摘要（SHA-256）。返回 (元数据值, 目录, 元数据路径, 快照文件路径, 绑定)。
fn compute_external_snapshot_binding(
    base: &Path,
    snapshot_id: &str,
) -> Result<
    (
        serde_json::Value,
        PathBuf,
        PathBuf,
        PathBuf,
        ExternalSnapshotBinding,
    ),
    String,
> {
    let (dir_canon, meta_value, file) = load_external_snapshot_meta(base, snapshot_id)?;
    let dir_identity = rclaw_store::document::directory_object_identity(&dir_canon);
    if dir_identity.is_empty() {
        return Err("快照目录身份不可用".to_string());
    }
    let meta_path = dir_canon.join(".rclaw-open-meta.json");
    let meta_handle = open_verified_handle(&meta_path)?;
    let meta_identity = rclaw_store::document::file_object_identity_from_handle(&meta_handle);
    let meta_version = hash_regular_handle(&meta_handle)?;
    drop(meta_handle);
    let file_handle = open_verified_handle(&file)?;
    let file_identity = rclaw_store::document::file_object_identity_from_handle(&file_handle);
    let file_version = hash_regular_handle(&file_handle)?;
    drop(file_handle);
    if meta_identity.is_empty() || file_identity.is_empty() {
        return Err("快照对象身份不可用".to_string());
    }
    let binding = ExternalSnapshotBinding {
        base: base.to_path_buf(),
        dir_identity,
        meta_identity,
        meta_version,
        file_identity,
        file_version,
    };
    Ok((meta_value, dir_canon, meta_path, file, binding))
}

fn inspect_external_snapshots(home: &Path) -> Result<serde_json::Value, String> {
    let base = external_snapshot_base(home)?;
    let token = format!("inspect-{}", rclaw_sync::ids::random_hex::<16>());
    let mut snapshots = Vec::new();
    let mut bindings: std::collections::HashMap<String, ExternalSnapshotBinding> =
        std::collections::HashMap::new();
    if let Ok(entries) = std::fs::read_dir(&base) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if is_redirect_meta(&meta) || !meta.is_dir() {
                continue;
            }
            let Some(snapshot_id) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Ok((meta_value, _, _, file, binding)) =
                compute_external_snapshot_binding(&base, snapshot_id)
            else {
                continue;
            };
            bindings.insert(snapshot_id.to_string(), binding.clone());
            snapshots.push(serde_json::json!({
                "snapshot_id": snapshot_id,
                "doc_id": meta_value.get("doc_id").and_then(|v| v.as_str()),
                "name": meta_value.get("name").and_then(|v| v.as_str()).unwrap_or(snapshot_id),
                "baseline_version": meta_value.get("baseline_version").and_then(|v| v.as_str()),
                "created_at": meta_value.get("created_at").and_then(|v| v.as_i64()),
                "file": file.file_name().and_then(|v| v.to_str()),
                "dir_identity": binding.dir_identity,
                "file_identity": binding.file_identity,
                "file_version": binding.file_version,
                "meta_identity": binding.meta_identity,
                "meta_version": binding.meta_version,
            }));
        }
    }
    *inspected_external_snapshots()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(InspectedExternalSnapshots {
        token: token.clone(),
        bindings,
    });
    Ok(serde_json::json!({
        "dir": base.to_string_lossy(),
        "snapshots": snapshots,
        "inspection_token": token,
        "cleanup_supported": snapshot_cleanup_supported(),
    }))
}

/// 外部快照检查/清理/导回/另存的进程内串行锁（codex R7 #22 / R8 #22）：清理不得
/// 与导回/另存并发——否则正在被导回的快照可能被清理删除；导回持锁直到
/// document_save 完成才释放。
static EXTERNAL_SNAPSHOT_OPS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 本平台是否支持安全删除已核对的外部快照文件：Unix 无法建立排他写访问
/// （codex R10 #9），不在此处执行 unlink；非 Windows 平台一律按不支持处理。
fn snapshot_cleanup_supported() -> bool {
    cfg!(windows)
}

/// 在独占隔离/句柄绑定核验后删除一份已核验的私有快照文件（对象身份 + 摘要）。
fn delete_verified_private_file(
    path: &Path,
    expected_identity: &str,
    expected_version: &str,
) -> bool {
    #[cfg(unix)]
    {
        // codex R10 #9：Unix 无法排除外部编辑器仍持有该 inode 的可写 fd（可在
        // 摘要核对后、unlink 前继续写入，关闭描述符时才落盘）。清理不再 unlink
        // 已核对的私有快照：只做非破坏性核对并保留原路径副本，避免删除未经
        // 用户复核的外部编辑；返回 false 让清理流程记为 retained。
        if private_file_matches(path, expected_identity, expected_version) {
            tracing::info!(
                "外部快照仍在核对后保留（Unix 无法建立排他写访问）: {}",
                path.display()
            );
        } else {
            tracing::warn!("外部快照与检查绑定不一致，已保留: {}", path.display());
        }
        false
    }
    #[cfg(windows)]
    {
        // codex R9 #12：用同一个 write-exclusive + DELETE 句柄完成对象身份/路径
        // 核对、SHA-256 校验与 set-deletion-disposition，消除「关闭校验句柄后
        // 重新打开仅查身份」期间被原地改写后误删未审查版本的竞态。
        use std::os::windows::ffi::OsStrExt as _;
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
        extern "system" {
            fn CreateFileW(
                name: *const u16,
                access: u32,
                share: u32,
                security: *mut core::ffi::c_void,
                disposition: u32,
                flags: u32,
                template: *mut core::ffi::c_void,
            ) -> *mut core::ffi::c_void;
            fn SetFileInformationByHandle(
                handle: *mut core::ffi::c_void,
                class: u32,
                info: *const core::ffi::c_void,
                len: u32,
            ) -> i32;
        }
        let wanted_version = expected_version.trim().to_ascii_lowercase();
        if expected_identity.is_empty() || wanted_version.is_empty() {
            return false;
        }
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0x8000_0000 | 0x0001_0000, // GENERIC_READ | DELETE
                0x0000_0001,               // FILE_SHARE_READ：拒绝并发写者/删除者
                std::ptr::null_mut(),
                3,           // OPEN_EXISTING
                0x0020_0000, // FILE_FLAG_OPEN_REPARSE_POINT
                std::ptr::null_mut(),
            )
        };
        if handle == (-1isize) as *mut core::ffi::c_void {
            return false;
        }
        let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
        let meta = match file.metadata() {
            Ok(meta) => meta,
            Err(_) => return false,
        };
        if !meta.is_file() || is_redirect_meta(&meta) {
            return false;
        }
        let real = match super::handle_path(&file).map(super::normalize_handle_path) {
            Some(real) => real,
            None => return false,
        };
        if !super::same_path_key(&real, path) {
            return false;
        }
        if rclaw_store::document::file_object_identity_from_handle(&file) != expected_identity {
            return false;
        }
        if hash_regular_handle(&file).ok().as_deref() != Some(wanted_version.as_str()) {
            return false;
        }
        #[repr(C)]
        struct FileDispositionInfo {
            delete_file: u8,
        }
        let info = FileDispositionInfo { delete_file: 1 };
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as _,
                4, // FileDispositionInfo
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<FileDispositionInfo>() as u32,
            )
        };
        ok != 0
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, expected_identity, expected_version);
        false
    }
}

/// 以只读独占句柄核对私有文件仍是指定对象身份与内容版本（导回前复核元数据用）。
fn private_file_matches(path: &Path, expected_identity: &str, expected_version: &str) -> bool {
    let Ok(file) = open_verified_handle(path) else {
        return false;
    };
    let identity = rclaw_store::document::file_object_identity_from_handle(&file);
    if identity.is_empty() || identity != expected_identity {
        return false;
    }
    let wanted = expected_version.trim().to_ascii_lowercase();
    hash_regular_handle(&file).ok().as_deref() == Some(wanted.as_str())
}

/// 只清理「检查面板展示并获用户确认的已绑定快照」（codex R7 #22 / R8 #21 / R9 #11）：
/// 校验检查令牌只能操作该次检查确认过的对象版本；只删除仍完全一致的快照文件与
/// 归属元数据（不递归删除目录、不碰编辑器生成的兄弟/恢复文件），且先删文件、
/// 文件删除成功后才删元数据（codex R9 #13），目录仅在仍为原目录且已空时移除。
/// 返回 (已完整清理, 保留, 因平台不支持安全删除而保留的已核对快照数)；
/// 「保留」是未删除的确认快照总数（含平台不支持部分）。
fn cleanup_external_snapshots(
    home: &Path,
    inspection_token: &str,
    confirmed_ids: &[String],
) -> Result<(usize, usize, usize), String> {
    let base = external_snapshot_base(home)?;
    let inspected = {
        let guard = inspected_external_snapshots()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let token = inspection_token.trim();
        if token.is_empty() {
            return Err("缺少外部快照检查令牌，请重新检查后再试".to_string());
        }
        let Some(inspected) = guard.as_ref() else {
            return Err("外部快照检查已过期，请重新检查后再试".to_string());
        };
        if inspected.token != token {
            return Err("外部快照检查令牌已过期，请重新检查后再试".to_string());
        }
        inspected.bindings.clone()
    };
    let mut removed = 0usize;
    let mut retained = 0usize;
    let mut platform_unsupported = 0usize;
    for snapshot_id in confirmed_ids {
        let Some(expected) = inspected.get(snapshot_id) else {
            // 未经检查确认的 id 一律保留（不能只凭 id 删除未展示对象）。
            retained += 1;
            continue;
        };
        if expected.base != base {
            retained += 1;
            continue;
        }
        let Ok((_, dir_canon, meta_path, file, current)) =
            compute_external_snapshot_binding(&base, snapshot_id)
        else {
            retained += 1;
            continue;
        };
        if current.dir_identity.as_str() != expected.dir_identity.as_str()
            || current.meta_identity.as_str() != expected.meta_identity.as_str()
            || current.meta_version.as_str() != expected.meta_version.as_str()
            || current.file_identity.as_str() != expected.file_identity.as_str()
            || current.file_version.as_str() != expected.file_version.as_str()
        {
            // 检查之后被编辑/替换/目录变化：保留，不做任何删除。
            retained += 1;
            continue;
        }
        if !snapshot_cleanup_supported() {
            // codex R11 #A1：本平台无法安全删除已核对快照（Unix 无排他写访问，
            // codex R10 #9），不调用删除，单独计数以免被 UI 当成核对失败/已变化。
            platform_unsupported += 1;
            retained += 1;
            continue;
        }
        let file_deleted =
            delete_verified_private_file(&file, &expected.file_identity, &expected.file_version);
        if !file_deleted {
            // codex R9 #13：文件未删除时保留归属元数据，避免留下无法再检查/导回
            // 的孤儿快照文件。
            retained += 1;
            continue;
        }
        let meta_deleted = delete_verified_private_file(
            &meta_path,
            &expected.meta_identity,
            &expected.meta_version,
        );
        if !meta_deleted {
            retained += 1;
            continue;
        }
        // 目录只在仍是我们检查过的同一目录对象且为空时移除；编辑器兄弟/
        // 恢复文件或检查后新增文件让 remove_dir 失败并保留目录。
        if rclaw_store::document::directory_object_identity(&dir_canon) == expected.dir_identity
            && std::fs::remove_dir(&dir_canon).is_ok()
        {
            removed += 1;
        } else {
            retained += 1;
        }
    }
    Ok((removed, retained, platform_unsupported))
}

fn save_external_snapshot_as(
    home: &Path,
    session: &rclaw_store::SessionStore,
    snapshot_id: &str,
    expected_doc_id: Option<&str>,
) -> Result<serde_json::Value, String> {
    let base = external_snapshot_base(home)?;
    let (_, meta, file) = load_external_snapshot_meta(&base, snapshot_id)?;
    // codex R10 #15：doc_id 为空/空白的旧孤儿快照不可导回原文档，但仍允许经
    // 「另存副本」独立恢复为新的独立副本（不复制任何来源、不授予编辑信任）；
    // 指定了期望 doc_id 时仍必须与元数据一致。
    let source_doc_id = meta
        .get("doc_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    if let Some(expected) = expected_doc_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let Some(source) = source_doc_id.as_deref() else {
            return Err(
                "快照缺少归属文档标识，无法与指定文档核对；请重新从文档页打开后再另存".to_string(),
            );
        };
        if expected != source {
            return Err("快照归属文档不匹配".to_string());
        }
    }
    // 另存走流式复制（codex R7 #50）：外部打开允许 >25MiB 的快照，另存副本
    // 必须直接从已核对快照句柄边读边写（SHA-256 边算）；25MiB 上限只约束
    // 「内存内编辑」的导回路径，不约束另存。
    // 稳定源核验（codex R8 #46）：流式复制前后核对句柄对象身份、路径身份、
    // 文件大小与修改时间，并从同一句柄第二遍重读重算 SHA-256，防止外部编辑器
    // 在复制期间改写/截断源文件而产生「自洽的混合版本」副本。
    let mut source = open_verified_handle(&file)?;
    let source_identity = rclaw_store::document::file_object_identity_from_handle(&source);
    if source_identity.is_empty() || file_identity_at(&file) != source_identity {
        return Err("外部快照对象身份不可核对，已取消另存".to_string());
    }
    let meta_before = source
        .metadata()
        .map_err(|e| format!("读取外部快照信息失败: {e}"))?;
    if !meta_before.is_file() {
        return Err("外部快照不是普通文件".to_string());
    }
    let size_before = meta_before.len();
    let modified_before = meta_before.modified().ok();
    let base_name = meta
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|value| !value.is_empty())
        .map(|value| {
            Path::new(value)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "snapshot.bin".to_string())
        })
        .unwrap_or_else(|| "snapshot.bin".to_string());
    let storage = storage_workspace_root(home);
    let dir = ensure_dir_no_redirect(&storage, "output/documents")?;
    let trusted = TrustedDir::open_within(&storage, &dir)?;
    let (temp, mut out) = create_private_staging(&trusted, "open-save-as")?;
    let staging_identity = rclaw_store::document::file_object_identity_from_handle(&out);
    if staging_identity.is_empty() {
        drop(out);
        return Err("另存暂存身份不可用".to_string());
    }
    let stream_result: Result<(String, u64), String> = (|| {
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let read = source
                .read(&mut buffer)
                .map_err(|e| format!("读取外部快照失败: {e}"))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            out.write_all(&buffer[..read])
                .map_err(|e| format!("写入另存副本失败: {e}"))?;
            total = total.saturating_add(read as u64);
        }
        out.sync_all()
            .map_err(|e| format!("同步另存副本失败: {e}"))?;
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok((digest, total))
    })();
    drop(out);
    let (digest, total) = match stream_result {
        Ok(result) => result,
        Err(error) => {
            remove_staging_if_owned(&temp, &staging_identity);
            return Err(error);
        }
    };
    let stable_check: Result<(), String> = (|| {
        use std::io::{Seek as _, SeekFrom};
        let meta_after = source
            .metadata()
            .map_err(|e| format!("读取外部快照信息失败: {e}"))?;
        let identity_after = rclaw_store::document::file_object_identity_from_handle(&source);
        if total != size_before
            || meta_after.len() != size_before
            || meta_after.modified().ok() != modified_before
            || identity_after.as_str() != source_identity.as_str()
            || file_identity_at(&file).as_str() != source_identity.as_str()
        {
            return Err(
                "外部快照在另存期间发生变化（可能被外部编辑器改写），已取消另存".to_string(),
            );
        }
        // 第二遍从同一句柄重读重算摘要：流式读取若跨越了并发改写（即便是
        // 同大小覆盖）会得到不同摘要，绝不发布混合版本副本。
        source
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("重读外部快照失败: {e}"))?;
        let mut second = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut second_total: u64 = 0;
        loop {
            let read = source
                .read(&mut buffer)
                .map_err(|e| format!("重读外部快照失败: {e}"))?;
            if read == 0 {
                break;
            }
            second.update(&buffer[..read]);
            second_total = second_total.saturating_add(read as u64);
        }
        let second_digest: String = second
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let meta_final = source
            .metadata()
            .map_err(|e| format!("读取外部快照信息失败: {e}"))?;
        if second_total != size_before
            || second_digest.as_str() != digest.as_str()
            || meta_final.len() != size_before
            || meta_final.modified().ok() != modified_before
            || file_identity_at(&file).as_str() != source_identity.as_str()
        {
            return Err(
                "外部快照在另存期间发生变化（可能被外部编辑器改写），已取消另存".to_string(),
            );
        }
        Ok(())
    })();
    if let Err(error) = stable_check {
        remove_staging_if_owned(&temp, &staging_identity);
        return Err(error);
    }
    drop(source);
    trusted.verify()?;
    let (dest, dest_identity) =
        match publish_private_file(&trusted, &temp, &staging_identity, &digest, &base_name) {
            Ok(dest) => dest,
            Err(error) => {
                remove_staging_if_owned(&temp, &staging_identity);
                return Err(error);
            }
        };
    remove_staging_if_owned(&temp, &staging_identity);
    let (version_now, size, modified_at, identity_now) =
        verified_file_facts_checked(&dest, &storage, &dest_identity)
            .map_err(|e| format!("核对另存副本失败: {}", String::from(e)))?;
    if version_now != digest {
        return Err("另存副本发布后内容与写入版本不一致，已取消登记".to_string());
    }
    let new_name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| base_name.clone());
    let rel_new = format!("output/documents/{new_name}");
    let root_key = storage.to_string_lossy().into_owned();
    let ext = normalized_ext(&new_name);
    let docs = session.documents();
    let created = match source_doc_id.as_deref() {
        Some(source_doc_id) => docs
            .upsert_copy_with_identity(
                source_doc_id,
                &root_key,
                &rel_new,
                &new_name,
                &ext,
                size,
                &version_now,
                modified_at,
                &identity_now,
                true,
            )
            .map_err(|e| e.to_string())?,
        None => docs
            .upsert_file_with_identity(
                &root_key,
                &rel_new,
                &new_name,
                &ext,
                size,
                &version_now,
                modified_at,
                &identity_now,
                None,
                true,
            )
            .map_err(|e| e.to_string())?,
    };
    Ok(serde_json::json!({
        "ok": true,
        "doc_id": created.doc_id,
        "name": created.name,
    }))
}

/// 外部编辑快照操作：`inspect` 列出实际清理目录与快照归属、`cleanup` 按用户
/// 确认的快照集合清理暂存（codex R7 #22：必须带检查面板确认过的 snapshot_ids，
/// 缺失/损坏/检查之后新建的条目一律保留）、`import` 把外部编辑后的文本快照
/// 按基线版本导回原文档、`save_as` 另存为独立副本。清理与导回/另存共用一把
/// 进程内锁串行化，清理不会删掉正在导回的快照。
#[tauri::command]
pub async fn documents_cleanup_external_snapshots(
    state: State<'_, AppState>,
    action: Option<String>,
    snapshot_id: Option<String>,
    snapshot_ids: Option<Vec<String>>,
    doc_id: Option<String>,
    inspection_token: Option<String>,
) -> Result<serde_json::Value, String> {
    let action = action.unwrap_or_else(|| "cleanup".to_string());
    let home = state.home.clone();
    match action.as_str() {
        "inspect" => {
            let info = tauri::async_runtime::spawn_blocking(move || {
                let _ops_guard = EXTERNAL_SNAPSHOT_OPS_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                inspect_external_snapshots(&home)
            })
            .await
            .map_err(|e| format!("读取外部快照任务失败: {e}"))??;
            Ok(info)
        }
        "cleanup" => {
            let confirmed: Vec<String> = snapshot_ids
                .unwrap_or_default()
                .into_iter()
                .filter(|value| !value.trim().is_empty())
                .collect();
            if confirmed.is_empty() {
                return Err(
                    "缺少待清理快照清单；请重新打开清理面板确认要清理的副本后再试".to_string(),
                );
            }
            let token = inspection_token.unwrap_or_default();
            let (removed, retained, platform_unsupported) =
                tauri::async_runtime::spawn_blocking(move || {
                    let _ops_guard = EXTERNAL_SNAPSHOT_OPS_LOCK
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    cleanup_external_snapshots(&home, &token, &confirmed)
                })
                .await
                .map_err(|e| format!("清理打开副本任务失败: {e}"))??;
            Ok(serde_json::json!({
                "removed": removed,
                "retained": retained,
                "platform_unsupported": platform_unsupported,
            }))
        }
        "import" => {
            let snapshot_id = snapshot_id
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "缺少快照标识".to_string())?;
            let expected_doc_id = doc_id.filter(|value| !value.is_empty());
            let session = state.session().ok_or("agent 尚未启动")?;
            let roots = authorized_roots(&state);
            let home = state.home.clone();
            let layout = layout_of(&state);
            let inspection_token = inspection_token
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| "缺少外部快照检查令牌，请重新检查后再导回".to_string())?;
            // codex R8 #22 / R9 #14：导回在同一个阻塞任务内持锁完成「读快照 → 保存文档」，
            // 直到 document_save 结束才释放 EXTERNAL_SNAPSHOT_OPS_LOCK；清理不能
            // 在保存因版本冲突被拒之前删掉唯一的外部编辑副本。导回读取使用稳定源
            // 校验并绑定检查令牌确认的快照对象/版本，防止撕裂文本覆盖原文档。
            let new_version =
                tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
                    let _ops_guard = EXTERNAL_SNAPSHOT_OPS_LOCK
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let base = external_snapshot_base(&home)?;
                    let expected =
                        lookup_inspected_snapshot(&base, &inspection_token, &snapshot_id)?;
                    let (meta, _, meta_path, file, current) =
                        compute_external_snapshot_binding(&base, &snapshot_id)?;
                    if current.dir_identity != expected.dir_identity
                        || current.meta_identity != expected.meta_identity
                        || current.meta_version != expected.meta_version
                        || current.file_identity != expected.file_identity
                        || current.file_version != expected.file_version
                    {
                        return Err("快照在检查之后已变化，请重新检查后再导回原文档".to_string());
                    }
                    // codex R10 #15：doc_id 为空/全空白的快照不可导入；给出明确错误，
                    // 绝不回退按路径把内容写进不清不楚的文档（旧孤儿快照请用另存副本）。
                    let target_doc_id = meta
                        .get("doc_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| {
                            "快照缺少可导入的归属文档标识，无法导回；请重新从文档页打开，或使用「另存副本」"
                                .to_string()
                        })?
                        .to_string();
                    if let Some(expected) = expected_doc_id.as_deref() {
                        if expected.trim() != target_doc_id {
                            return Err("快照归属文档不匹配".to_string());
                        }
                    }
                    // 归属元数据与目标索引记录必须指向同一文档（防损坏元数据把内容
                    // 静默写到另一份文档上）。
                    {
                        let docs = session.documents();
                        let target = docs
                            .get(&target_doc_id)
                            .map_err(|e| format!("读取文档索引失败: {e}"))?
                            .ok_or_else(|| {
                                "快照归属文档不存在或已移出列表，无法导回；请使用「另存副本」"
                                    .to_string()
                            })?;
                        if target.kind != "file" {
                            return Err("快照归属文档不是可导回的本地文档".to_string());
                        }
                        if let Some(root_key) = meta
                            .get("root_key")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                        {
                            if root_key != target.root_key {
                                return Err(
                                    "快照归属元数据与目标文档路径不匹配，已拒绝导回".to_string(),
                                );
                            }
                        }
                        if let Some(rel_path) = meta
                            .get("rel_path")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                        {
                            if rel_path != target.rel_path {
                                return Err(
                                    "快照归属元数据与目标文档路径不匹配，已拒绝导回".to_string(),
                                );
                            }
                        }
                    }
                    // codex R10 #14：baseline_version 必须与实际复制进快照的 payload
                    // 字节对应（登记时记录的 original_sha256），且导回读取的 payload
                    // 摘要/身份已按检查绑定核对。旧 Android 登记把索引当前版本写成
                    // baseline 时两者不等，拒绝导回，避免用 A 的编辑覆盖更新的 B。
                    let baseline = meta
                        .get("baseline_version")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| "快照缺少打开时基线版本".to_string())?
                        .to_ascii_lowercase();
                    if !is_sha256_hex(&baseline) {
                        return Err("快照基线版本格式非法，已拒绝导回".to_string());
                    }
                    let original_sha = meta
                        .get("original_sha256")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| "快照缺少载荷原始摘要，无法核对基线，已拒绝导回".to_string())?
                        .to_ascii_lowercase();
                    if !is_sha256_hex(&original_sha) {
                        return Err("快照载荷原始摘要格式非法，已拒绝导回".to_string());
                    }
                    if baseline != original_sha {
                        return Err(
                            "快照基线版本与载荷原始摘要不一致（登记基线并未对应实际复制的载荷字节），已拒绝导回"
                                .to_string(),
                        );
                    }
                    let bytes = read_external_snapshot_bytes(
                        &file,
                        &expected.file_identity,
                        &expected.file_version,
                    )?;
                    if !private_file_matches(
                        &meta_path,
                        &expected.meta_identity,
                        &expected.meta_version,
                    ) {
                        return Err("快照归属元数据在导回期间发生变化，已取消导回".to_string());
                    }
                    let content = String::from_utf8(bytes).map_err(|_| {
                        "该快照不是有效 UTF-8 文本，无法导回；请使用「另存副本」".to_string()
                    })?;
                    if content.contains('\0') {
                        return Err("快照包含二进制内容，无法导回；请使用「另存副本」".to_string());
                    }
                    save_document_blocking(
                        session,
                        roots,
                        home,
                        layout,
                        target_doc_id,
                        baseline,
                        content,
                    )
                })
                .await
                .map_err(|e| format!("导回外部快照任务失败: {e}"))??;
            Ok(serde_json::json!({ "ok": true, "version": new_version }))
        }
        "save_as" => {
            let snapshot_id = snapshot_id
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "缺少快照标识".to_string())?;
            let expected_doc_id = doc_id.filter(|value| !value.is_empty());
            let session = state.session().ok_or("agent 尚未启动")?;
            let home = state.home.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                // 与清理串行（codex R7 #22）。
                let _ops_guard = EXTERNAL_SNAPSHOT_OPS_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                save_external_snapshot_as(&home, &session, &snapshot_id, expected_doc_id.as_deref())
            })
            .await
            .map_err(|e| format!("另存快照任务失败: {e}"))??;
            Ok(result)
        }
        _ => Err("不支持的外部快照操作".to_string()),
    }
}

/// 桌面系统分享交接（codex R7 #48）：桌面平台没有可从进程内直接调用的系统
/// 分享服务——资源管理器 /select 定位、Finder reveal、xdg-open 打开目录都
/// 不是系统分享，绝不伪装成功（那会同时抑制界面的「保存副本」显式回退）。
/// 一律如实报「系统分享不可用」，由界面询问改为保存独立副本。
#[cfg(not(target_os = "android"))]
fn share_snapshot_to_platform(_path: &Path) -> Result<(), String> {
    Err(
        "系统分享不可用：当前平台没有系统分享服务；可改用「下载到本地」保存副本后再手动分享"
            .to_string(),
    )
}

/// 系统分享：在应用私有 `.media_share` 下核验生成快照（Android 直接交系统分享
/// 面板；桌面交平台文件共享入口），不把可变工作区路径或丢弃 digest 的中间副本
/// 传给外部应用。平台不可用时返回「系统分享不可用」，由界面显式询问保存副本。
#[tauri::command]
pub async fn document_share_system(
    state: State<'_, AppState>,
    id: String,
    expected_version: String,
) -> Result<(), String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let roots = authorized_roots(&state);
    let home = state.home.clone();
    let sync = state.sync();
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let expected = expected_version.trim().to_ascii_lowercase();
        if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("缺少有效的文件版本，请重新打开文档后再分享".to_string());
        }
        let docs = session.documents();
        let record = docs
            .get(&id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "文档不存在".to_string())?;
        if record.status != "available" {
            return Err("文档已删除或待核对，无法分享".to_string());
        }
        if record_is_sensitive(&record) {
            return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
        }
        let name = Path::new(&record.name)
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "文档名称非法".to_string())?;
        // 分享暂存目录与外部打开快照同一纪律（codex R7 #21）：在应用数据目录
        // canonical 根内逐段无重定向创建 `.media_share`，已存在的目录必须是
        // 真实目录（拒绝链接/junction 重定向），再用授权根内含校验的可信目录
        // 句柄打开——重定向后的 `.media_share` 不得接收敏感文档快照。
        let home_canon = home
            .canonicalize()
            .map_err(|e| format!("应用数据目录不可用: {e}"))?;
        let share_root = ensure_dir_no_redirect(&home_canon, ".media_share")
            .map_err(|e| format!("创建分享目录失败: {e}"))?;
        let rand = rclaw_sync::ids::random_hex::<6>();
        let dir = share_root.join(&rand);
        std::fs::create_dir(&dir).map_err(|e| format!("创建分享目录失败: {e}"))?;
        let mut guard = StagingDirGuard::new(dir.clone());
        let trusted = TrustedDir::open_within(&home_canon, &dir)?;
        let (temp, mut temp_file) = create_private_staging(&trusted, "share")?;
        let staging_identity = rclaw_store::document::file_object_identity_from_handle(&temp_file);
        if staging_identity.is_empty() {
            return Err("分享暂存文件身份不可用".to_string());
        }
        guard.track_file(&temp, &staging_identity);
        let copied: Result<(String, u64), String> = if record.kind == "file" {
            if !root_is_authorized(&roots, &record.root_key) {
                return Err("文档所在项目目录未授权或已失效".to_string());
            }
            let full = resolve_doc_file(&record)?;
            let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) else {
                return Err("文档所在项目目录未授权或已失效".to_string());
            };
            let canon = full.canonicalize().map_err(|e| e.to_string())?;
            if !canon.starts_with(root) || path_has_redirect(root, &canon) {
                return Err("文档路径越界或包含重解析点".to_string());
            }
            let (_, size, _, _) = verified_file_facts_checked(&canon, root, &record.file_identity)
                .map_err(String::from)?;
            copy_verified_into_file(&canon, &expected, &record.file_identity, &mut temp_file)
                .map(|(version, _)| (version, size.max(0) as u64))
        } else if record.kind == "sync_ref" {
            let engine = sync
                .as_ref()
                .ok_or_else(|| "多端同步未启用，无法读取同步引用".to_string())?;
            let (sha256, size) =
                stream_sync_ref_into_file(engine, &record, SYNC_STREAM_MAX_BYTES, &mut temp_file)?;
            if expected != record.version.to_ascii_lowercase() && expected != sha256 {
                return Err("同步附件版本已变化，请重新打开后再分享".to_string());
            }
            Ok((sha256, size))
        } else {
            return Err("不支持的文档对象类型".to_string());
        };
        let (digest, _) = match copied {
            Ok(result) => result,
            Err(error) => {
                drop(temp_file);
                remove_staging_if_owned(&temp, &staging_identity);
                return Err(error);
            }
        };
        if digest != expected
            && !(record.kind == "sync_ref" && expected == record.version.to_ascii_lowercase())
        {
            drop(temp_file);
            remove_staging_if_owned(&temp, &staging_identity);
            return Err("分享快照内容校验失败，已取消".to_string());
        }
        temp_file
            .sync_all()
            .map_err(|e| format!("同步分享快照失败: {e}"))?;
        drop(temp_file);
        trusted.verify()?;
        let (dest, dest_identity) =
            match publish_private_file(&trusted, &temp, &staging_identity, &digest, &name) {
                Ok(dest) => dest,
                Err(error) => {
                    remove_staging_if_owned(&temp, &staging_identity);
                    return Err(error);
                }
            };
        // 发布返回 Ok 前已核对候选身份与摘要；此后失败才可按身份清理它。
        guard.track_file(&dest, &dest_identity);
        remove_staging_if_owned(&temp, &staging_identity);
        let dest_name = dest
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.clone());
        #[cfg(target_os = "android")]
        {
            let rel = format!(".media_share/{rand}/{dest_name}");
            rclaw_android::share_file_under_files(&rel).map_err(|e| format!("转发失败: {e}"))?;
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (&dest_name, &rand);
            // 桌面没有真实系统分享服务（codex R7 #48）：如实报不可用并触发
            // guard 的身份核验清理（codex R7 #49：桌面不再发生「成功交接」，
            // 暂存副本不会永久滞留——失败时 StagingDirGuard 按已核对身份逐个
            // 删除本次创建的文件与空目录）。
            share_snapshot_to_platform(&dest)?;
        }
        // 仅 Android 真实系统分享交接成功后解除守卫（接收方需要消费副本）；
        // 桌面恒不解除。
        guard.disarm();
        Ok(())
    })
    .await
    .map_err(|e| format!("系统分享任务失败: {e}"))?
}

/// 系统打开当前文档（桌面受控快照副本 / Android 受控副本）：不把可编辑原件直接交给
/// 外部应用，打开前按 expected_version 复核版本；快照放应用私有 `.doc_open` 并
/// 在交接前复核对象身份与内容摘要；不改星标/查看时间。
#[tauri::command]
pub async fn document_open_external(
    state: State<'_, AppState>,
    id: String,
    expected_version: Option<String>,
) -> Result<(), String> {
    let session = state.session().ok_or("agent 尚未启动")?;
    let roots = authorized_roots(&state);
    let home = state.home.clone();
    let record = session
        .documents()
        .get(&id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "文档不存在".to_string())?;
    if record.status != "available" {
        return Err("文档已删除或待核对".to_string());
    }
    if record_is_sensitive(&record) {
        return Err("敏感配置/凭据文件不在文档浏览器范围内".to_string());
    }
    // 系统打开必须携带打开时核对的版本，不能静默接受已经变化的文件。
    let expected = expected_version
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "缺少文件版本，请重新打开文档后再确认系统打开".to_string())?;
    let name = Path::new(&record.name)
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "文档名称非法".to_string())?;
    let home_canon = home
        .canonicalize()
        .map_err(|e| format!("应用数据目录不可用: {e}"))?;
    let dir_base = ensure_dir_no_redirect(&home_canon, ".doc_open")
        .map_err(|e| format!("打开暂存目录不可用: {e}"))?;
    let snapshot_id = rclaw_sync::ids::random_hex::<6>();
    let dir = dir_base.join(&snapshot_id);
    std::fs::create_dir(&dir).map_err(|e| format!("创建打开暂存失败: {e}"))?;
    let mut guard = StagingDirGuard::new(dir.clone());
    // 用可信目录句柄创建/核对目标：目录位于工作区之外的应用私有数据目录，
    // 目标文件由经核对的目录独占创建（0600），写入后再核身份与摘要。
    let trusted = TrustedDir::open_within(&home_canon, &dir)?;
    let (dest, mut dest_file) = trusted
        .create_unique(&name)
        .map_err(|e| format!("创建打开快照失败: {e}"))?;
    let dest_identity = rclaw_store::document::file_object_identity_from_handle(&dest_file);
    if dest_identity.is_empty() {
        return Err("打开快照身份不可用".to_string());
    }
    guard.track_file(&dest, &dest_identity);
    let digest = if record.kind == "file" {
        if !root_is_authorized(&roots, &record.root_key) {
            return Err("文档所在项目目录未授权或已失效".to_string());
        }
        let full = resolve_doc_file(&record)?;
        let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) else {
            return Err("文档所在项目目录未授权或已失效".to_string());
        };
        let canon = full.canonicalize().map_err(|e| e.to_string())?;
        if !canon.starts_with(root) || path_has_redirect(root, &canon) {
            return Err("文档路径越界或包含重解析点".to_string());
        }
        let (version, _, _, _) = verified_file_facts_checked(&canon, root, &record.file_identity)
            .map_err(String::from)?;
        if version != expected {
            return Err("文件版本已变化，请重新打开后再确认系统打开".to_string());
        }
        let (copied_version, _) =
            copy_verified_into_file(&canon, &version, &record.file_identity, &mut dest_file)?;
        copied_version
    } else if record.kind == "sync_ref" {
        let engine = state
            .sync()
            .ok_or_else(|| "多端同步未启用，无法读取同步引用".to_string())?;
        let (sha256, _) =
            stream_sync_ref_into_file(&engine, &record, SYNC_STREAM_MAX_BYTES, &mut dest_file)?;
        if expected != record.version.to_ascii_lowercase() && expected != sha256 {
            return Err("同步附件版本已变化，请重新打开后再确认".to_string());
        }
        sha256
    } else {
        return Err("不支持的文档对象类型".to_string());
    };
    dest_file
        .sync_all()
        .map_err(|e| format!("同步打开快照失败: {e}"))?;
    let handle_digest = hash_regular_handle(&dest_file)?;
    if handle_digest != digest {
        return Err("打开快照内容校验失败，已取消".to_string());
    }
    drop(dest_file);
    trusted.verify()?;
    let verify_handle = open_verified_handle(&dest)?;
    let verify_identity = rclaw_store::document::file_object_identity_from_handle(&verify_handle);
    let verify_digest = hash_regular_handle(&verify_handle)?;
    drop(verify_handle);
    if verify_identity != dest_identity || verify_digest != digest {
        return Err("打开快照在交接前发生变化，已取消".to_string());
    }
    // 持久化快照归属与基线版本：清理/导回/另存都必须先核对这份元数据，
    // 确认快照属于哪份文档、基于哪个已验证版本打开。
    let snapshot_name = dest
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.clone());
    let (meta_path, mut meta_file) = trusted
        .create_unique(".rclaw-open-meta.json")
        .map_err(|e| format!("写入打开快照元数据失败: {e}"))?;
    let meta_identity = rclaw_store::document::file_object_identity_from_handle(&meta_file);
    if meta_identity.is_empty() {
        return Err("打开快照元数据身份不可用".to_string());
    }
    guard.track_file(&meta_path, &meta_identity);
    let meta_json = serde_json::json!({
        "snapshot_id": &snapshot_id,
        "doc_id": &record.doc_id,
        "root_key": &record.root_key,
        "rel_path": &record.rel_path,
        "name": &name,
        "snapshot_name": &snapshot_name,
        "baseline_version": &expected,
        "original_sha256": &digest,
        "created_at": chrono::Utc::now().timestamp_millis(),
        "kind": &record.kind,
    });
    meta_file
        .write_all(meta_json.to_string().as_bytes())
        .map_err(|e| format!("写入打开快照元数据失败: {e}"))?;
    meta_file
        .sync_all()
        .map_err(|e| format!("同步打开快照元数据失败: {e}"))?;
    drop(meta_file);
    #[cfg(target_os = "android")]
    {
        let snapshot_rel =
            rel_string_under(&home_canon, &dest).ok_or_else(|| "暂存路径异常".to_string())?;
        // codex R8 #41：受控快照交给可写编辑入口（ACTION_EDIT），保留只读回退
        // 由原生桥内部实现；仅替换调用点。
        rclaw_android::open_media_editable_under_files(&snapshot_rel)
            .map_err(|e| format!("打开文档失败: {e}"))?;
    }
    #[cfg(not(target_os = "android"))]
    {
        open_external_platform(&dest)?;
    }
    // 确认系统打开程序接受后才记录一次新的查看激活（统一由后端发 fresh id/time）。
    let _ = session.documents().record_view(
        &record.doc_id,
        &format!("ext-{}", rclaw_sync::ids::random_hex::<10>()),
        chrono::Utc::now().timestamp_millis(),
    );
    // 外部应用可能编辑快照：保留私有副本直到明确清理，不做按龄自动删除。
    guard.disarm();
    Ok(())
}
