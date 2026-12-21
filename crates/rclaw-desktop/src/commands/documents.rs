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

use rclaw_store::document::{DocumentOriginView, DocumentRecord};
use rclaw_store::fs::Layout;

use crate::state::AppState;

use super::{
    encode_base64, is_redirect_meta, run_blocking, storage_workspace_root, MEDIA_MAX_BYTES,
};

const DOCUMENTS_SCAN_KV: &str = "documents-scan-state";

fn layout_of(state: &AppState) -> Layout {
    state
        .layout()
        .unwrap_or_else(|| Layout::new(&state.home.join("agent")))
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

const DOCUMENTS_RECONCILE_KV: &str = "documents-reconcile-pending";
static DOCUMENTS_RECONCILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn record_document_reconciliation(
    session: &rclaw_store::SessionStore,
    entry: serde_json::Value,
) -> Result<(), String> {
    let _guard = DOCUMENTS_RECONCILE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let journal = session.journal();
    let raw = journal
        .kv_get(DOCUMENTS_RECONCILE_KV)
        .map_err(|e| format!("读取待核对队列失败: {e}"))?;
    let mut entries = raw
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    entries.push(entry);
    if entries.len() > 128 {
        let drop = entries.len() - 128;
        entries.drain(..drop);
    }
    journal
        .kv_set(DOCUMENTS_RECONCILE_KV, &serde_json::Value::Array(entries))
        .map_err(|e| format!("写入待核对队列失败: {e}"))
}

/// 重放「磁盘已更新但索引刷新失败」的核对记录：只在当前文件身份仍等于那次
/// 已验证的新身份时条件刷新索引，避免把后来外部写入的身份误写进数据库。
fn process_pending_document_reconciliations(session: &rclaw_store::SessionStore) {
    // 与入队共用同一把进程内锁：避免处理期间新入队条目被回写覆盖。
    let _guard = DOCUMENTS_RECONCILE_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let journal = session.journal();
    let Some(entries) = journal
        .kv_get(DOCUMENTS_RECONCILE_KV)
        .ok()
        .flatten()
        .and_then(|value| value.as_array().cloned())
    else {
        return;
    };
    if entries.is_empty() {
        let _ = journal.kv_delete(DOCUMENTS_RECONCILE_KV);
        return;
    }
    let docs = session.documents();
    let mut remaining = Vec::new();
    for entry in entries {
        let Some(root_key) = entry.get("root_key").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(rel_path) = entry.get("rel_path").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(version) = entry.get("version").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(size) = entry.get("size").and_then(|v| v.as_i64()) else {
            continue;
        };
        let Some(modified_at) = entry.get("modified_at").and_then(|v| v.as_i64()) else {
            continue;
        };
        let Some(previous_identity) = entry.get("previous_identity").and_then(|v| v.as_str())
        else {
            continue;
        };
        let Some(new_identity) = entry.get("new_identity").and_then(|v| v.as_str()) else {
            continue;
        };
        let full = Path::new(root_key).join(rel_path);
        if file_identity_at(&full) != new_identity {
            // 文件已再次变化：这次记录的核对已过期，交给正常扫描处理。
            continue;
        }
        match docs.update_trusted_existing(
            root_key,
            rel_path,
            size,
            version,
            modified_at,
            previous_identity,
            new_identity,
            None,
        ) {
            Ok(true) => {}
            Ok(false) => {
                if let Ok(Some(current)) = docs.find_by_path(root_key, rel_path) {
                    if current.file_identity == new_identity && current.version == version {
                        continue;
                    }
                }
                remaining.push(entry);
            }
            Err(_) => remaining.push(entry),
        }
    }
    if remaining.is_empty() {
        let _ = journal.kv_delete(DOCUMENTS_RECONCILE_KV);
    } else {
        let _ = journal.kv_set(DOCUMENTS_RECONCILE_KV, &serde_json::Value::Array(remaining));
    }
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
    if !expected_identity.is_empty() {
        let actual = file_identity_at(&full);
        if !actual.is_empty() && actual != expected_identity {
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
        // 只有临时路径仍指向本操作创建的对象时才清理，绝不删掉被换入的原件/他方文件。
        if file_identity_at(tmp_path_ref) == temp_identity {
            let _ = std::fs::remove_file(tmp_path_ref);
        }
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
                return Err(format!(
                    "保存冲突：目标/临时对象身份无法确认，两个版本均保留（{} 与目标路径），请手动核对",
                    tmp_path_ref.display()
                ));
            }
            Ok(false) => {
                // 文件系统不支持原子交换：拒绝保存并让前端把文档保持只读，绝不
                // 退化为会覆盖并发更新或让目标短暂缺失的非原子回退。
                cleanup_tmp(None);
                return Err(
                    "当前文件系统不支持安全的原子交换保存，已取消保存，原文件未改动".to_string(),
                );
            }
            Err(error) => {
                cleanup_tmp(None);
                return Err(error);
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
                return Err(format!(
                    "保存冲突：目标在替换前/后被其他写者更新，双方版本均保留（备份 {} 与当前目标），请手动核对",
                    backup.display()
                ));
            }
            Err(error) => {
                // 不确定 ReplaceFileW 是否已移动对象：保留临时文件与备份，不删任何
                // 可能仍属于他方/旧版本的对象。
                return Err(error);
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

/// 探测临时文件的身份隔离清理：先核对路径身份，再 rename 到随机隐藏隔离名并
/// 复核隔离对象身份，匹配才删除；否则尽量恢复原路径、绝不按原路径直接删除。
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn cleanup_probe_owned(probe_dir: &Path, path: &Path, expected_identity: &str) {
    if expected_identity.is_empty() || file_identity_at(path) != expected_identity {
        return;
    }
    let quarantine = probe_dir.join(format!(
        ".rclaw-probe-clean-{}.tmp",
        rclaw_sync::ids::random_hex::<8>()
    ));
    if std::fs::rename(path, &quarantine).is_err() {
        return;
    }
    if file_identity_at(&quarantine) != expected_identity {
        if std::fs::symlink_metadata(path).is_err() {
            let _ = std::fs::rename(&quarantine, path);
        }
        return;
    }
    let _ = std::fs::remove_file(&quarantine);
}

/// 探测路径身份不可得时，也不能按路径盲删：移到随机隐藏隔离名保留对象。
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
fn quarantine_probe_unverified(probe_dir: &Path, path: &Path) {
    let orphan = probe_dir.join(format!(
        ".rclaw-probe-orphan-{}.tmp",
        rclaw_sync::ids::random_hex::<8>()
    ));
    let _ = std::fs::rename(path, &orphan);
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

/// 仅在路径仍指向本次创建的同一对象时清理暂存文件；身份不符/无法核对时保留，
/// 绝不删除他方替换进来的文件。
fn remove_staging_if_owned(path: &Path, expected_identity: &str) {
    if !expected_identity.is_empty() && file_identity_at(path) == expected_identity {
        let _ = std::fs::remove_file(path);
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
    let editable = record.kind == "file" && is_text_ext(&ext);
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
    hash_cache: std::collections::HashMap<String, ((String, i64, i64, String), u64, u64)>,
    #[serde(default)]
    hash_budget_spent: u64,
    /// 历史消息多候选在预算耗尽时的消息内候选偏移（避免多文件消息反复卡在同一行）。
    #[serde(default)]
    history_offset_message: i64,
    #[serde(default)]
    history_offset: usize,
}

fn load_scan_state(session: &rclaw_store::SessionStore) -> DocumentsScanState {
    session
        .journal()
        .kv_get(DOCUMENTS_SCAN_KV)
        .ok()
        .flatten()
        .and_then(|value| serde_json::from_value::<DocumentsScanState>(value).ok())
        .unwrap_or_default()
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
    };
    if scan_pending && !SCAN_BG_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        let session_bg = session.clone();
        let layout_bg = layout.clone();
        let roots_bg = roots.clone();
        tauri::async_runtime::spawn_blocking(move || {
            for _ in 0..200 {
                let _guard = SCAN_STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let mut st = load_scan_state(&session_bg);
                let needs_work =
                    scan_state_pending(&st) || (sync_available && !st.sync_enabled_seen);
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
                if !scan_state_pending(&st) && !(sync_available && !st.sync_enabled_seen) {
                    break;
                }
            }
            SCAN_BG_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }
    let session_scan = session.clone();
    run_blocking("读取文档列表", move || {
        let records = session_scan
            .documents()
            .list_records(false, false)
            .map_err(|e| e.to_string())?;
        let mut origins_map = session_scan
            .documents()
            .list_all_origins()
            .unwrap_or_default();
        let view = view.unwrap_or_else(|| "all".to_string());
        let sort = sort.unwrap_or_else(|| "viewed".to_string());
        let sort = match sort.as_str() {
            "name" | "modified" | "session" | "viewed" => sort,
            _ => "viewed".to_string(),
        };
        let direction = effective_direction(&sort, &direction.unwrap_or_default());
        // 派生会话标题按 (channel, chat) 缓存：分页排序前一次性补齐，避免同一未命名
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
                    let derived = title_cache
                        .entry(cache_key)
                        .or_insert_with(|| {
                            session_scan.session_first_user_title(&origin.channel, &origin.chat_id)
                        })
                        .clone();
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
                let session_origin =
                    primary.filter(|origin| origin.session_exists && !origin.chat_id.is_empty());
                let source_label = session_origin
                    .map(|origin| origin_label(Some(origin), None))
                    .unwrap_or_default();
                let has_source = !source_label.is_empty();
                let source_identity = primary
                    .map(|origin| {
                        format!(
                            "{}:{}:{}",
                            origin.channel,
                            origin.chat_id,
                            origin.record_id.unwrap_or(0)
                        )
                    })
                    .unwrap_or_default();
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
        if let Some(cursor_raw) = cursor {
            if let Ok(cursor) = serde_json::from_str::<DocumentCursor>(&cursor_raw) {
                if cursor.sort == sort && cursor.direction == direction {
                    let cursor_key = SortKey::from_cursor(&cursor);
                    rows.retain(|row| {
                        compare_sort_keys(&row.2, &cursor_key, &sort, &direction)
                            == Ordering::Greater
                    });
                }
            }
        }
        let limit = limit.unwrap_or(100).clamp(1, 500) as usize;
        let total = rows.len();
        if total > limit {
            rows.truncate(limit);
        }
        let next_cursor = if total > limit {
            rows.last().map(|(_, _, key)| {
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
        let items: Vec<DocumentItemDto> = rows
            .into_iter()
            .map(|(record, origins, _)| build_item(&session_scan, record, origins))
            .collect();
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
                if !scan_state_pending(&st) && !(sync_available && !st.sync_enabled_seen) {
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
            if !canon.starts_with(root) || path_has_redirect(root, &canon) {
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
            if canon.is_file() && canon.starts_with(root) && !path_has_redirect(root, &canon) {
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
            if !canon.is_file() || !canon.starts_with(root) || path_has_redirect(root, &canon) {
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
    cache: &mut std::collections::HashMap<String, ((String, i64, i64, String), u64, u64)>,
    spent: &mut u64,
    canon: &Path,
    root: &Path,
) -> Result<Option<(String, i64, i64, String)>, String> {
    let identity = file_identity_at(canon);
    let generation = file_stat_generation(canon);
    if !identity.is_empty() {
        if let Some((hit, hit_size, hit_mtime)) = cache.get(&format!(
            "{}\u{0}{}\u{0}{}\u{0}{}",
            canon.to_string_lossy(),
            identity,
            generation.0,
            generation.1
        )) {
            if *hit_size == generation.0 && *hit_mtime == generation.1 {
                return Ok(Some(hit.clone()));
            }
        }
    }
    let size_hint = generation.0;
    // 每个工作切片在批首重置预算；切片内即使首个候选超过 256 MiB 也允许处理
    // 一个（有界流式哈希），保证超大文件不会永远被跳过。
    if *spent > 0 && spent.saturating_add(size_hint) > SCAN_HASH_BUDGET_BYTES {
        return Ok(None);
    }
    let facts = verified_file_facts(canon, root)?;
    *spent = spent.saturating_add(facts.1.max(0) as u64);
    if !facts.3.is_empty() && cache.len() < 256 {
        let key = format!(
            "{}\u{0}{}\u{0}{}\u{0}{}",
            canon.to_string_lossy(),
            facts.3,
            generation.0,
            generation.1
        );
        cache.insert(key, (facts.clone(), generation.0, generation.1));
    }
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
                            if version == record.version
                                && size == record.size
                                && (record.file_identity.is_empty()
                                    || identity == record.file_identity)
                            {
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
                if !same_file_object(&full, record) {
                    // 与可信保存串行：拿文件锁后复核数据库记录仍与本次观察到的身份
                    // 一致，再由 store 条件墓碑化；保存已刷新身份的记录绝不误删。
                    let lock =
                        rclaw_tools::files::workspace_file_mutation_lock(&full.to_string_lossy());
                    let _guard = lock.blocking_lock();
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
                match verified_file_facts_checked(&full, &root, &record.file_identity) {
                    Ok((version, size, modified_at, observed_identity)) => {
                        if version != record.version
                            || size != record.size
                            || record.file_identity.is_empty()
                            || record.file_identity != observed_identity
                        {
                            let updated = if record.file_identity.is_empty() {
                                documents.update_facts(
                                    &record.doc_id,
                                    size,
                                    &version,
                                    modified_at,
                                    &observed_identity,
                                )
                            } else {
                                documents.update_facts_if_identity(
                                    &record.doc_id,
                                    &record.file_identity,
                                    &observed_identity,
                                    size,
                                    &version,
                                    modified_at,
                                )
                            };
                            match updated {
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
                            if matches!(
                                documents.set_status_if_identity(
                                    &record.doc_id,
                                    &record.file_identity,
                                    "missing"
                                ),
                                Ok(true)
                            ) {
                                result.missing += 1;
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
                if matches!(
                    documents.set_status_if_identity(
                        &record.doc_id,
                        &record.file_identity,
                        "missing"
                    ),
                    Ok(true)
                ) {
                    result.missing += 1;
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
            if documents
                .tombstone_exists_for_path(&root_key, &rel)
                .unwrap_or(false)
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
            let current = documents.find_by_path(&root_key, &rel).ok().flatten();
            if let Some(current) = current {
                if current.status == "available"
                    && current.version == version
                    && (current.file_identity.is_empty()
                        || current.file_identity == observed_identity)
                {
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
            match documents.upsert_file_with_identity(
                &root_key,
                &rel,
                &name,
                &ext,
                size,
                &version,
                modified_at,
                &observed_identity,
                Some(&origin),
                true,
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
            let lock = rclaw_tools::files::workspace_file_mutation_lock(&canon.to_string_lossy());
            let _guard = lock.blocking_lock();
            let Ok((version, size, modified_at, observed_identity)) =
                verified_file_facts(&canon, &root)
            else {
                result.skipped += 1;
                continue;
            };
            let existing = documents.find_by_path(&root_key, &rel).ok().flatten();
            if let Some(current) = &existing {
                if current.version == version
                    && current.status == "available"
                    && current.file_identity == observed_identity
                {
                    continue;
                }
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

    // 4) 历史消息交付链接补录（按消息行 id 断点续扫，每批 300 行；技能短路径唯一命中绑定）。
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
            if text.is_empty() {
                break 'row;
            }
            let allowed = allowed_roots_cache
                .entry((channel.clone(), chat_id.clone()))
                .or_insert_with(|| {
                    session_allowed_roots(layout, roots, session, &channel, &chat_id)
                })
                .clone();
            let candidates = extract_delivery_document_candidates(&text);
            let start_offset = if state.history_offset_message == message_id {
                state.history_offset
            } else {
                0
            };
            for (candidate_index, raw) in candidates.into_iter().enumerate() {
                if candidate_index < start_offset {
                    continue;
                }
                // 历史文本提及只是启发式：只认约定输出位置，且只在该会话的根里解析。
                match resolve_historical_candidate(&raw, &allowed, false) {
                    CandidateResolution::Ambiguous => {
                        result.ambiguous += 1;
                    }
                    CandidateResolution::Missing => {}
                    CandidateResolution::Unique(root, root_key, canon, rel) => {
                        let lock = rclaw_tools::files::workspace_file_mutation_lock(
                            &canon.to_string_lossy(),
                        );
                        let _guard = lock.blocking_lock();
                        if documents
                            .tombstone_exists_for_path(&root_key, &rel)
                            .unwrap_or(false)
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
                        // 历史文本只有在同一会话存在绑定该版本的已核对写入记录时
                        // 才能作为来源；否则只做无来源发现，避免把随口提及/警告或
                        // 后来被替换的当前文件挂到旧会话名下。
                        let verified = session
                            .checkpoint_verified_for_session(record_id, &version, &root_key, &rel)
                            .unwrap_or(false);
                        let origin = verified.then(|| {
                            rclaw_store::document::NewDocumentOrigin::conversation(
                                &channel,
                                &chat_id,
                                Some(record_id),
                                Some(message_id),
                            )
                        });
                        if let Some(current) =
                            documents.find_by_path(&root_key, &rel).ok().flatten()
                        {
                            if current.status == "available"
                                && current.version == version
                                && (current.file_identity.is_empty()
                                    || current.file_identity == observed_identity)
                            {
                                if let Some(origin) = origin.as_ref() {
                                    let _ = documents.add_origin(&current.doc_id, origin);
                                }
                                continue;
                            }
                            if current.status == "missing" {
                                continue;
                            }
                        }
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
                            origin.as_ref(),
                            true,
                        ) {
                            Ok(_) => result.indexed += 1,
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
    let parts = sync_ref_parts(record)?;
    let items = engine
        .attachments_of(&parts.channel, &parts.chat, &parts.blob)
        .map_err(|e| format!("读取同步附件清单失败: {e}"))?;
    // 必须精确匹配同一来源路径 + 同一对象 blob（有消息行绑定时再核对消息 id）；
    // 不得回退到任意 blob 或首项，否则同名/同字节的不同附件会被张冠李戴。
    let item = items
        .iter()
        .find(|item| {
            (item.kind == "file" || item.kind == "artifact")
                && item.blob == parts.blob
                && (item.path == parts.path
                    || item.rel_path.as_deref() == Some(parts.path.as_str()))
                && parts
                    .message_id
                    .map_or(true, |message_id| item.message_id == message_id)
        })
        .cloned()
        .ok_or_else(|| "同步附件登记不存在或已过期".to_string())?;
    Ok(SyncRefTarget {
        blob: parts.blob,
        channel: parts.channel,
        chat: parts.chat,
        path: parts.path,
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
    if !expected_identity.is_empty() {
        let actual = file_identity_at(&canon);
        if !actual.is_empty() && actual != expected_identity {
            return Err("文件对象已被替换，已取消删除".to_string());
        }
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

#[cfg(not(windows))]
fn restore_quarantine_no_replace(quarantine: &Path, canon: &Path) -> Result<(), String> {
    match std::fs::hard_link(quarantine, canon) {
        Ok(()) => {
            let _ = std::fs::remove_file(quarantine);
            Ok(())
        }
        Err(error) => Err(format!(
            "原路径已出现新文件，未覆盖；待恢复文件保留在 {}: {error}",
            quarantine.display()
        )),
    }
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
    if !expected_identity.is_empty() {
        let expected_ino = expected_identity
            .split(':')
            .take(2)
            .collect::<Vec<_>>()
            .join(":");
        if expected_ino != dev_ino {
            return Err("文件对象已被替换，已取消删除".to_string());
        }
    }
    let expected = expected_version.trim().to_ascii_lowercase();
    if hash_regular_handle(&file)? != expected {
        return Err("文件版本已变化，请重新打开后再确认删除".to_string());
    }
    // 隔离-复核-删除：把已验证路径原子挪到同目录隔离名，再对隔离名重新打开核对
    // 同一 inode 且内容仍是用户确认的版本后才 unlink；被就地改写或替换时用不覆盖
    // 原路径的方式恢复，绝不误删新版本或覆盖刚出现的新文件。
    let parent = canon
        .parent()
        .ok_or_else(|| "删除目标目录不可用".to_string())?;
    let quarantine = parent.join(format!(
        ".rclaw-delete-{}-{}.tmp",
        std::process::id(),
        rclaw_sync::ids::random_hex::<8>()
    ));
    std::fs::rename(&canon, &quarantine)
        .map_err(|e| format!("隔离待删除文件失败（索引与收藏已保留）: {e}"))?;
    let mut q_options = std::fs::OpenOptions::new();
    q_options.read(true);
    q_options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let q_file = match q_options.open(&quarantine) {
        Ok(q_file) => q_file,
        Err(error) => {
            drop(file);
            let restored = restore_quarantine_no_replace(&quarantine, &canon);
            return Err(match restored {
                Ok(()) => format!("核对隔离文件失败（已恢复原路径）: {error}"),
                Err(restore_error) => format!("核对隔离文件失败: {error}；{}", restore_error),
            });
        }
    };
    let q_meta = q_file
        .metadata()
        .map_err(|e| format!("核对隔离文件失败: {e}"))?;
    let q_identity = format!("{}:{}", q_meta.dev(), q_meta.ino());
    let q_version_ok = hash_regular_handle(&q_file)
        .map(|hash| hash == expected)
        .unwrap_or(false);
    if is_redirect_meta(&q_meta) || !q_meta.is_file() || q_identity != dev_ino || !q_version_ok {
        drop(q_file);
        drop(file);
        let restored = restore_quarantine_no_replace(&quarantine, &canon);
        return Err(match restored {
            Ok(()) => "删除目标在确认期间被修改或替换，已取消删除并恢复原文件".to_string(),
            Err(restore_error) => {
                format!("删除目标在确认期间被修改或替换，已取消删除；{restore_error}")
            }
        });
    }
    drop(q_file);
    drop(file);
    // Unix 无法排除已持有可写 fd 的外部写者（flock 只是建议锁）：这里不 unlink
    // 隔离文件，保留这份可恢复版本（隐藏名 .rclaw-delete-*.tmp，扫描器忽略），
    // 原路径已移除、文档索引按删除处理；即使写者在核对期间/之后继续写入，也已
    // 存在于隔离文件中可供恢复，不会出现已核对版本被静默销毁。
    Ok(())
}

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
                if file_identity_at(&path) == identity {
                    let _ = std::fs::remove_file(&path);
                }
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
    Updated(DocumentRecord),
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
            return Ok(DocReconcileOutcome::Updated(current));
        }
        let Some((root, _)) = roots.iter().find(|(_, key)| key == &current.root_key) else {
            return Err("文档所在项目目录未授权或已失效".to_string());
        };
        match resolve_doc_file(&current) {
            Ok(full) => match open_regular_checked(&full, root, &current.file_identity) {
                Ok(_) => Ok(DocReconcileOutcome::Updated(current)),
                Err(FileOpenCheckError::IdentityChanged) => {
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
                                        Ok(DocReconcileOutcome::Updated(next))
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
                                            Ok(DocReconcileOutcome::Updated(next))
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
                                        Ok(DocReconcileOutcome::Updated(next))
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
    process_pending_document_reconciliations(&session);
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
                    let _ = docs.set_status_if_identity(&id, &record.file_identity, "missing");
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
                    record = next;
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
                            record = next;
                            continue;
                        }
                        DocReconcileOutcome::Removed(message) => return Err(message),
                    }
                }
                Err(FileOpenCheckError::Failed(error)) => {
                    if is_confirmed_missing_error(&error) {
                        let _ = docs.set_status_if_identity(&id, &record.file_identity, "missing");
                    }
                    return Err(error);
                }
            };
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
        break;
    }
    let reader_kind = if is_text_ext(&ext) && record.size as u64 > MEDIA_MAX_BYTES {
        "external".to_string()
    } else {
        reader_kind_of(&ext).to_string()
    };
    let editable = reader_kind != "external"
        && is_text_ext(&ext)
        && platform_atomic_save_supported(Path::new(&record.root_key));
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
    process_pending_document_reconciliations(&session);
    let roots = authorized_roots(&state);
    let docs = session.documents();
    let mut record = docs
        .get(&id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "文档不存在".to_string())?;
    if record.status != "available" {
        return Err("文档已删除或待核对".to_string());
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
                        let _ = docs.set_status_if_identity(&id, &record.file_identity, "missing");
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
                        record = next;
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
                                record = next;
                                continue;
                            }
                            DocReconcileOutcome::Removed(message) => return Err(message),
                        }
                    }
                    Err(FileOpenCheckError::Failed(error)) => {
                        if is_confirmed_missing_error(&error) {
                            let _ =
                                docs.set_status_if_identity(&id, &record.file_identity, "missing");
                        }
                        return Err(error);
                    }
                };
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
            let editable =
                text && is_text_ext(&ext) && utf8_ok && platform_atomic_save_supported(&root);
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
#[tauri::command]
pub async fn document_viewed_path(
    state: State<'_, AppState>,
    workspace: Option<String>,
    resolved_path: Option<String>,
    path: Option<String>,
    opened_at_ms: Option<i64>,
) -> Result<bool, String> {
    let session = state.session().ok_or("agent 尚未启动")?;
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
    let docs = session.documents();
    let Some(record) = docs.find_by_path(&root_key, &rel).ok().flatten() else {
        return Ok(false);
    };
    if record.kind != "file" || record.status != "available" {
        return Ok(false);
    }
    let open_id = format!("view-{}", rclaw_sync::ids::random_hex::<10>());
    docs.record_view(
        &record.doc_id,
        &open_id,
        opened_at_ms.unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
    )
    .map_err(|e| e.to_string())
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
        _ => Ok(()),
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
    let content_bytes = content.into_bytes();
    tauri::async_runtime::spawn_blocking(move || {
        let docs = session.documents();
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
            return Err(
                "文档已被其它程序（或 agent）改写，保存被拒绝；请重新打开再编辑".to_string(),
            );
        }
        let original_crlf = current.windows(2).any(|pair| pair == b"\r\n");
        let write_bytes = if original_crlf && !content_bytes.windows(2).any(|pair| pair == b"\r\n")
        {
            content_text
                .replace("\r\n", "\n")
                .replace('\n', "\r\n")
                .into_bytes()
        } else {
            content_bytes
        };
        if write_bytes.len() as u64 > MEDIA_MAX_BYTES {
            return Err("转换换行后内容超过编辑大小上限，无法保存".to_string());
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
        match docs.update_trusted_existing(
            &record.root_key,
            &record.rel_path,
            size,
            &new_version,
            modified_at,
            &record.file_identity,
            &new_identity,
            None,
        ) {
            Ok(true) => Ok(new_version),
            Ok(false) => {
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
fn copy_verified_into_file(
    full: &Path,
    expected_version: &str,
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
            let (version, size) = match stream_sync_ref_into_file(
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
            let rel_new = format!("output/documents/{new_name}");
            let root_key = storage.to_string_lossy().into_owned();
            let ext = normalized_ext(&new_name);
            let modified_at = chrono::Utc::now().timestamp_millis();
            let created = docs
                .upsert_copy_with_identity(
                    &record.doc_id,
                    &root_key,
                    &rel_new,
                    &new_name,
                    &ext,
                    size as i64,
                    &version,
                    modified_at,
                    &copy_identity,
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
        let copied = copy_verified_into_file(&canon_full, &expected_version, &mut dest_file);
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

/// 删除文档：确认源文件版本后删除源文件并移除两个入口的索引；文件删除失败保留索引与星标。
/// 只读同步引用仅隐藏记录（移出列表），不动同步对象。
#[tauri::command]
pub async fn document_delete(
    state: State<'_, AppState>,
    id: String,
    expected_version: String,
    delete_source: Option<bool>,
) -> Result<bool, String> {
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
        if record.kind != "file" {
            // 只读引用：移出列表（保留隐藏记录，扫描不重新出现）。
            docs.set_hidden(&id, true).map_err(|e| e.to_string())?;
            return Ok(true);
        }
        if record.status != "available" {
            docs.remove(&id).map_err(|e| e.to_string())?;
            return Ok(true);
        }
        if !root_is_authorized(&roots, &record.root_key) {
            if delete_source.unwrap_or(false) {
                return Err("文档所在项目目录未授权或已失效，无法删除源文件".to_string());
            }
            docs.set_hidden(&id, true).map_err(|e| e.to_string())?;
            return Ok(true);
        }
        // 本地文件默认「移出列表」只隐藏索引，不删除源文件；只有显式同意删除源文件
        // （delete_source=true）才走确认版本/对象身份后的源文件删除。
        if !delete_source.unwrap_or(false) {
            docs.set_hidden(&id, true).map_err(|e| e.to_string())?;
            return Ok(true);
        }
        let Some((root, _)) = roots.iter().find(|(_, key)| key == &record.root_key) else {
            return Err("文档所在项目目录未授权或已失效，无法删除".to_string());
        };
        let full = match resolve_doc_file(&record) {
            Ok(full) => full,
            Err(error) => {
                if is_confirmed_missing_error(&error) {
                    match docs.tombstone_if_identity(&record) {
                        Ok(true) => return Ok(true),
                        Ok(false) => {
                            let current = docs.get(&id).map_err(|e| e.to_string())?;
                            return match current {
                                None => Ok(true),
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
            Ok(true) => Ok(true),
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
            let copied = copy_verified_into_file(&canon, &expected_version, &mut stage_file);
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
    let share_root = home.join(".media_share");
    std::fs::create_dir_all(&share_root).map_err(|e| format!("创建私有暂存目录失败: {e}"))?;
    let rand = rclaw_sync::ids::random_hex::<6>();
    let dir = share_root.join(&rand);
    std::fs::create_dir(&dir).map_err(|e| format!("创建私有暂存目录失败: {e}"))?;
    let mut guard = StagingDirGuard::new(dir.clone());
    let trusted = TrustedDir::open(&dir)?;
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
            let copied = copy_verified_into_file(&canon, &expected_version, &mut file);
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
                copy_verified_into_file(&canon, &expected_version, file)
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
        // 先移到同目录隐藏隔离名，再核对隔离对象仍是签发文件后才删除，避免
        // “核对路径后、按原路径 unlink 之间被换入他方文件”导致误删。
        let quarantine = {
            let mut chosen = None;
            for _ in 0..16 {
                let candidate = dir.join(format!(
                    ".rclaw-discard-{}-{}.tmp",
                    std::process::id(),
                    rclaw_sync::ids::random_hex::<8>()
                ));
                if std::fs::symlink_metadata(&candidate).is_err() {
                    chosen = Some(candidate);
                    break;
                }
            }
            chosen.ok_or_else(|| "无法生成唯一暂存隔离名".to_string())?
        };
        std::fs::rename(&file, &quarantine).map_err(|e| format!("隔离暂存文件失败: {e}"))?;
        let q_meta = match std::fs::symlink_metadata(&quarantine) {
            Ok(meta) => meta,
            Err(error) => return Err(format!("核对暂存隔离文件失败: {error}")),
        };
        if is_redirect_meta(&q_meta)
            || !q_meta.is_file()
            || file_identity_at(&quarantine) != registered_file_identity
        {
            // 不删除隔离对象；原路径若仍空则原样放回（不覆盖新出现的对象）。
            if std::fs::symlink_metadata(&file).is_err() {
                let _ = std::fs::rename(&quarantine, &file);
            }
            return Err("暂存文件对象已变化，已取消清理并保留原对象".to_string());
        }
        std::fs::remove_file(&quarantine).map_err(|e| format!("清理暂存文件失败: {e}"))?;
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

/// 清理系统打开生成的受控副本（显式丢弃外部编辑过渡副本；应用私有目录
/// `home/.doc_open` 下的目录/文件，逐段校验无重解析点）。
#[tauri::command]
pub async fn documents_cleanup_external_snapshots(
    state: State<'_, AppState>,
) -> Result<usize, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let home_canon = home
            .canonicalize()
            .map_err(|e| format!("应用数据目录不可用: {e}"))?;
        let dir_base = home_canon.join(".doc_open");
        if !dir_base.exists() {
            return Ok(0usize);
        }
        let dir_base = ensure_dir_no_redirect(&home_canon, ".doc_open")
            .map_err(|e| format!("打开暂存目录不可用: {e}"))?;
        let entries = match std::fs::read_dir(&dir_base) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(format!("读取打开暂存目录失败: {error}")),
        };
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if is_redirect_meta(&meta) {
                continue;
            }
            let Ok(canon) = path.canonicalize() else {
                continue;
            };
            if !canon.starts_with(&dir_base) {
                continue;
            }
            if meta.is_dir() {
                if std::fs::remove_dir_all(&canon).is_ok() {
                    removed += 1;
                }
            } else if meta.is_file() && std::fs::remove_file(&canon).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    })
    .await
    .map_err(|e| format!("清理打开副本任务失败: {e}"))?
}

/// 安卓系统分享：在应用私有 `.media_share` 下核验生成快照并直接交给系统分享，
/// 不把可变工作区路径或丢弃 digest 的中间副本传给外部应用。
#[tauri::command]
pub async fn document_share_system(
    state: State<'_, AppState>,
    id: String,
    expected_version: String,
) -> Result<(), String> {
    #[cfg(not(target_os = "android"))]
    {
        let _ = (state, id, expected_version);
        Err("系统分享仅安卓支持".to_string())
    }
    #[cfg(target_os = "android")]
    {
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
            let name = Path::new(&record.name)
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "文档名称非法".to_string())?;
            let share_root = home.join(".media_share");
            std::fs::create_dir_all(&share_root).map_err(|e| format!("创建分享目录失败: {e}"))?;
            let rand = rclaw_sync::ids::random_hex::<6>();
            let dir = share_root.join(&rand);
            std::fs::create_dir(&dir).map_err(|e| format!("创建分享目录失败: {e}"))?;
            let mut guard = StagingDirGuard::new(dir.clone());
            let trusted = TrustedDir::open(&dir)?;
            let (temp, mut temp_file) = create_private_staging(&trusted, "share")?;
            let staging_identity =
                rclaw_store::document::file_object_identity_from_handle(&temp_file);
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
                let (_, size, _, _) =
                    verified_file_facts_checked(&canon, root, &record.file_identity)
                        .map_err(String::from)?;
                copy_verified_into_file(&canon, &expected, &mut temp_file)
                    .map(|(version, _)| (version, size.max(0) as u64))
            } else if record.kind == "sync_ref" {
                let engine = sync
                    .as_ref()
                    .ok_or_else(|| "多端同步未启用，无法读取同步引用".to_string())?;
                let (sha256, size) = stream_sync_ref_into_file(
                    engine,
                    &record,
                    SYNC_STREAM_MAX_BYTES,
                    &mut temp_file,
                )?;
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
            let rel = format!(".media_share/{rand}/{dest_name}");
            rclaw_android::share_file_under_files(&rel).map_err(|e| format!("转发失败: {e}"))?;
            guard.disarm();
            Ok(())
        })
        .await
        .map_err(|e| format!("系统分享任务失败: {e}"))?
    }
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
    let dir = dir_base.join(rclaw_sync::ids::random_hex::<6>());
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
        let (copied_version, _) = copy_verified_into_file(&canon, &version, &mut dest_file)?;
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
    #[cfg(target_os = "android")]
    {
        let snapshot_rel =
            rel_string_under(&home_canon, &dest).ok_or_else(|| "暂存路径异常".to_string())?;
        rclaw_android::open_media_under_files(&snapshot_rel)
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
