//! APK 宿主面（阶段 4）：单 .so（`librclaw_desktop.so`）对 Java 导出的 JNI 符号。
//!
//! `rclaw-android` 以 rlib 链入本 crate；Java 侧 `System.loadLibrary("rclaw_desktop")`
//! 后调用的 `Java_ai_rclaw_app_NativeBridge_*` 全部由本模块导出。符号集与旧
//! v0.2.0 工程一致（nativeStart/Stop/IsHealthy/ResolveAgentRoot），包名统一
//! `ai.rclaw.app`；JavaVM 在 `nativeStart` 经 `JNIEnv::get_java_vm` 取得并注入，
//! 不再依赖 `JNI_OnLoad`。

use std::sync::OnceLock;

use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;

use crate::state::RunningAgent;

/// 共享运行时 + 无头期遗留的 desktop 通道 outbound 接收端（GUI 采用时接桥）。
pub(crate) struct ApkRuntime {
    pub(crate) agent: RunningAgent,
    pub(crate) pending_outbound: Option<tokio::sync::mpsc::Receiver<rclaw_core::BusMessage>>,
}

/// 进程级共享运行时槽：服务（nativeStart，无 GUI）与 GUI（tauri setup）都经
/// `crate::agent::assemble_apk_agent` 装配；先装配的一方占槽，另一方采用。
pub(crate) static APK_RUNTIME: OnceLock<tokio::sync::Mutex<Option<ApkRuntime>>> = OnceLock::new();

pub(crate) fn apk_runtime_slot() -> &'static tokio::sync::Mutex<Option<ApkRuntime>> {
    APK_RUNTIME.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// APK 宿主的工作区根（home）统一解析（codex R1 P1-8）：与 `home.rs` 同一顺序
/// ——优先 `RCLAW_HOME` 环境变量，否则 `nativeInit` 登记的 filesDir。宿主上下文
/// 未登记（冷启动极早窗口）返回 None，保存侧 fail-closed。
pub(crate) fn apk_home() -> Option<std::path::PathBuf> {
    if let Ok(home) = std::env::var("RCLAW_HOME") {
        if !home.trim().is_empty() {
            return Some(std::path::PathBuf::from(home));
        }
    }
    rclaw_android::host_context().map(|context| context.files_dir)
}

/// JNI 字符串 → Rust String：走 jni crate 的 Java Modified-UTF-8 → UTF-16 →
/// Rust String 转换（`to_string_lossy` 的 C-string 解码会把补充字符/编码后
/// NUL 写成替换字符，codex R1 P1-7）。
fn jstring_to_string(env: &mut JNIEnv<'_>, input: &JString<'_>) -> Result<String, String> {
    // jni 0.21：按值 `String::from(JavaStr)` 才走库内的 Java Modified-UTF-8
    // 正确转换；`String::try_from(&JavaStr)` 需要的 trait 在该版本不存在
    // （codex R2 P0-1）。
    let java_str = env
        .get_string(input)
        .map_err(|e| format!("读取字符串失败: {e}"))?;
    Ok(String::from(java_str))
}

/// JNI Result<()> → 返回串（错误文案，成功为空串）。被 nativeInit/Start/Stop
/// 等既有导出使用；new_string 失败（极罕见）返回 null 引用。
fn result_string(env: JNIEnv<'_>, result: anyhow::Result<()>) -> jstring {
    let message = result.err().map(|e| e.to_string()).unwrap_or_default();
    env.new_string(message)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// 宿主上下文就绪探测（NativeBridge.isHostContextReady）：apk_home 可解析 = true。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_isHostContextReady(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jni::sys::jboolean {
    if apk_home().is_some() {
        jni::sys::JNI_TRUE
    } else {
        jni::sys::JNI_FALSE
    }
}

/// 旧版 Android 下载的隐藏暂存守卫：`dir_fd` 指向目标目录下 0700 的随机隐藏
/// 子目录，Drop 先通过目录句柄 fstatat 核对暂存名仍是创建的 (dev,ino) 才
/// unlinkat，再关闭句柄按路径 rmdir 空目录；身份不符时保留对象，不在公共目录
/// 按路径 check-then-unlink 他方对象。
struct DownloadStagingGuard {
    dir_fd: Option<std::fs::File>,
    dir_path: std::path::PathBuf,
    file_name: std::ffi::CString,
    expected_identity: Option<(u64, u64)>,
}

impl Drop for DownloadStagingGuard {
    fn drop(&mut self) {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::io::AsRawFd as _;
        if let Some(dir) = self.dir_fd.take() {
            let owned = match self.expected_identity {
                Some((dev, ino)) => stat_regular_at(dir.as_raw_fd(), &self.file_name)
                    .map(|st| st.st_dev as u64 == dev && st.st_ino as u64 == ino)
                    .unwrap_or(false),
                None => false,
            };
            if owned {
                unsafe {
                    libc::unlinkat(dir.as_raw_fd(), self.file_name.as_ptr(), 0);
                }
            }
            drop(dir);
            if let Ok(c_dir) = std::ffi::CString::new(self.dir_path.as_os_str().as_bytes()) {
                unsafe {
                    libc::unlinkat(libc::AT_FDCWD, c_dir.as_ptr(), libc::AT_REMOVEDIR);
                }
            }
        }
    }
}

/// 通过已打开句柄核对普通文件身份/长度/摘要（不重新按路径打开）。
fn verify_download_handle(
    file: &mut std::fs::File,
    expected_len: u64,
    expected_digest: &[u8; 32],
) -> Result<(), String> {
    use sha2::{Digest as _, Sha256};
    use std::io::{Read as _, Seek as _, SeekFrom};
    let meta = file
        .metadata()
        .map_err(|e| format!("校验下载文件失败: {e}"))?;
    if !meta.is_file() || meta.len() != expected_len {
        return Err("下载文件身份或长度校验失败，已取消".to_string());
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("校验下载文件失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("校验下载文件失败: {e}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    let digest: [u8; 32] = hasher.finalize().into();
    if total != expected_len || digest != *expected_digest {
        return Err("下载文件内容校验失败，已取消".to_string());
    }
    Ok(())
}

/// 相对目录句柄 fstatat：目标必须是非符号链接的普通文件。
fn stat_regular_at(
    dir_fd: std::os::unix::io::RawFd,
    name: &std::ffi::CStr,
) -> Result<libc::stat, String> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(format!(
            "核对下载目标失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err("下载目标不是普通文件".to_string());
    }
    Ok(st)
}

/// 若公共目录里的候选路径仍指向本次创建的 (dev,ino)，用 `renameat` 把它移入
/// 隐藏暂存目录隔离保留（不 unlink、不删除）；返回 true 表示候选已确认不再需要
/// journal 跟踪（隔离成功 / 路径不存在 / 已被他方对象替换），false 表示暂时无法
/// 核对或隔离（调用方必须保留 journal 供后续重试）。
fn quarantine_owned_candidate(
    dest_fd: std::os::unix::io::RawFd,
    stage_dir_fd: std::os::unix::io::RawFd,
    name: &std::ffi::CStr,
    expected_dev: u64,
    expected_ino: u64,
) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dest_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        let error = std::io::Error::last_os_error();
        return error.raw_os_error() == Some(libc::ENOENT);
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return true;
    }
    if st.st_dev as u64 != expected_dev || st.st_ino as u64 != expected_ino {
        return true;
    }
    let failed = std::ffi::CString::new(format!(
        "failed-{}.part",
        rclaw_sync::ids::random_hex::<8>()
    ))
    .unwrap_or_else(|_| std::ffi::CString::new("failed.part").expect("static"));
    unsafe { libc::renameat(dest_fd, name.as_ptr(), stage_dir_fd, failed.as_ptr()) == 0 }
}

/// 发布后的最终路径核对：路径/句柄身份、长度与 SHA-256 都必须匹配暂存对象。
fn verify_published_candidate(
    dest_fd: std::os::unix::io::RawFd,
    name: &std::ffi::CStr,
    expected_dev: u64,
    expected_ino: u64,
    expected_len: u64,
    expected_digest: &[u8; 32],
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::io::FromRawFd as _;
    let st = stat_regular_at(dest_fd, name)?;
    if st.st_dev as u64 != expected_dev
        || st.st_ino as u64 != expected_ino
        || st.st_size as u64 != expected_len
    {
        return Err("发布后的下载文件身份或长度不一致，已取消".to_string());
    }
    let verify_raw = unsafe {
        libc::openat(
            dest_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if verify_raw < 0 {
        return Err(format!(
            "核对下载文件失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut verify_file = unsafe { std::fs::File::from_raw_fd(verify_raw) };
    let verify_meta = verify_file
        .metadata()
        .map_err(|e| format!("核对下载文件失败: {e}"))?;
    if verify_meta.dev() != expected_dev || verify_meta.ino() != expected_ino {
        return Err("发布后的下载文件句柄身份不一致，已取消".to_string());
    }
    verify_download_handle(&mut verify_file, expected_len, expected_digest)
}

/// 串行化旧版下载发布与崩溃残留恢复，避免并发调用把正在写入的候选当成残留。
static DOWNLOAD_PUBLISH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 应用私有持久目录（filesDir）下的恢复日志目录；不使用可被系统清理的 cacheDir。
fn download_journal_dir() -> Option<std::path::PathBuf> {
    rclaw_android::host_context()
        .map(|context| context.files_dir.join("download-journal"))
        .or_else(|| apk_home().map(|home| home.join("download-journal")))
}

fn ensure_journal_dir(journal_dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(journal_dir).map_err(|e| format!("创建下载恢复日志目录失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(journal_dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// 直接写最终候选期间的对象守卫：失败/panic 时若路径仍指向本次创建的 (dev,ino)，
/// 就把它移入隐藏暂存目录隔离保留；只有确认候选已隔离/不存在/被替换或已成功
/// 发布时才删除私有 journal，隔离失败则保留 journal 供后续恢复重试。
struct FinalCandidateGuard {
    dest_fd: std::os::unix::io::RawFd,
    stage_dir_fd: std::os::unix::io::RawFd,
    name: std::ffi::CString,
    dev: u64,
    ino: u64,
    armed: bool,
    journal_path: Option<std::path::PathBuf>,
}

impl Drop for FinalCandidateGuard {
    fn drop(&mut self) {
        let settled = if self.armed {
            quarantine_owned_candidate(
                self.dest_fd,
                self.stage_dir_fd,
                &self.name,
                self.dev,
                self.ino,
            )
        } else {
            true
        };
        if settled {
            if let Some(path) = &self.journal_path {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn digest_hex(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn parse_digest_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for index in 0..32 {
        out[index] = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// 原子写入恢复 journal：先写同目录唯一临时文件并 fsync，再 rename 覆盖目标
/// journal，最后 fsync 目录；避免崩溃留下截断 JSON。`dev/ino` 为 None 表示
/// “已计划候选名、尚未创建/未取得身份”的第一阶段记录。
fn write_download_journal_atomic(
    journal_dir: &std::path::Path,
    journal_path: &std::path::Path,
    dir: &str,
    name: &str,
    dev: Option<u64>,
    ino: Option<u64>,
    len: u64,
    digest_hex: &str,
) -> Result<(), String> {
    use std::io::Write as _;
    let tmp_path = journal_dir.join(format!(
        ".rclaw-journal-{}.tmp",
        rclaw_sync::ids::random_hex::<8>()
    ));
    let data = serde_json::json!({
        "dir": dir,
        "name": name,
        "dev": dev.map(|value| value.to_string()),
        "ino": ino.map(|value| value.to_string()),
        "len": len.to_string(),
        "digest": digest_hex,
    })
    .to_string();
    let write_result = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("写入下载恢复日志失败: {e}"))?;
        file.write_all(data.as_bytes())
            .map_err(|e| format!("写入下载恢复日志失败: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("同步下载恢复日志失败: {e}"))?;
        drop(file);
        std::fs::rename(&tmp_path, journal_path)
            .map_err(|e| format!("替换下载恢复日志失败: {e}"))?;
        if let Ok(dir_file) = std::fs::File::open(journal_dir) {
            let _ = dir_file.sync_all();
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_result
}

/// 候选内容三态核对：完整 / 明确不匹配 / 暂时无法打开或读取（保留 journal 重试）。
enum DownloadCandidateCheck {
    Complete,
    Mismatch,
    Unverifiable,
}

fn check_download_candidate_complete(
    dest_fd: std::os::unix::io::RawFd,
    name: &std::ffi::CStr,
    expected_dev: Option<u64>,
    expected_ino: Option<u64>,
    expected_len: u64,
    expected_digest: &[u8; 32],
) -> DownloadCandidateCheck {
    use sha2::{Digest as _, Sha256};
    use std::io::{Read as _, Seek as _, SeekFrom};
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::io::FromRawFd as _;
    let open_raw = unsafe {
        libc::openat(
            dest_fd,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if open_raw < 0 {
        return DownloadCandidateCheck::Unverifiable;
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(open_raw) };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(_) => return DownloadCandidateCheck::Unverifiable,
    };
    if let Some(dev) = expected_dev {
        if meta.dev() != dev {
            return DownloadCandidateCheck::Unverifiable;
        }
    }
    if let Some(ino) = expected_ino {
        if meta.ino() != ino {
            return DownloadCandidateCheck::Unverifiable;
        }
    }
    if !meta.is_file() {
        return DownloadCandidateCheck::Unverifiable;
    }
    if meta.len() != expected_len {
        return DownloadCandidateCheck::Mismatch;
    }
    if file.seek(SeekFrom::Start(0)).is_err() {
        return DownloadCandidateCheck::Unverifiable;
    }
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                hasher.update(&buffer[..read]);
                total += read as u64;
            }
            Err(_) => return DownloadCandidateCheck::Unverifiable,
        }
    }
    if total != expected_len {
        return DownloadCandidateCheck::Mismatch;
    }
    let digest: [u8; 32] = hasher.finalize().into();
    if digest == *expected_digest {
        DownloadCandidateCheck::Complete
    } else {
        DownloadCandidateCheck::Mismatch
    }
}

/// 崩溃恢复：扫描应用私有持久目录里的残留 journal；若目标路径仍指向日志记录
/// 的对象（或 planned 阶段且候选是本次刚创建、尚未写入身份记录前的零长度空
/// 文件）且内容明确不匹配，就把该候选 rename 到隐藏 `.rclaw-stale-*` 保留
/// （不删除）；暂时无法打开/读取/核对时保留 journal 与候选等待重试；只有确认
/// 候选不存在、被外部替换、内容完整或成功隔离时才删除 journal。
fn recover_stale_download_journals(journal_dir: &std::path::Path) {
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    let Ok(entries) = std::fs::read_dir(journal_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if file_name.starts_with(".rclaw-journal-") && file_name.ends_with(".tmp") {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if !file_name.starts_with(".rclaw-journal-") || !file_name.ends_with(".json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            // 损坏/截断的日志可能仍对应一个未完成候选：保留记录，不删除。
            continue;
        };
        let (Some(dir), Some(name), Some(len), Some(digest)) = (
            value.get("dir").and_then(|v| v.as_str()),
            value.get("name").and_then(|v| v.as_str()),
            value
                .get("len")
                .and_then(|v| v.as_str())
                .and_then(|v| v.parse::<u64>().ok()),
            value
                .get("digest")
                .and_then(|v| v.as_str())
                .and_then(parse_digest_hex),
        ) else {
            continue;
        };
        let dev = value
            .get("dev")
            .and_then(|v| v.as_str())
            .and_then(|v| v.parse::<u64>().ok());
        let ino = value
            .get("ino")
            .and_then(|v| v.as_str())
            .and_then(|v| v.parse::<u64>().ok());
        let valid_name = !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains('\0');
        if !valid_name {
            continue;
        }
        let (Ok(c_dest), Ok(c_name)) = (
            std::ffi::CString::new(dir.as_bytes()),
            std::ffi::CString::new(name.as_bytes()),
        ) else {
            continue;
        };
        let raw = unsafe {
            libc::open(
                c_dest.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            // 目标目录暂时不可打开：保留 journal，下次再试。
            continue;
        }
        let dest = unsafe { std::fs::File::from_raw_fd(raw) };
        let dest_fd = dest.as_raw_fd();
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc =
            unsafe { libc::fstatat(dest_fd, c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOENT) {
                // 候选已不存在：确认候选缺失，可以移除日志。
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        let identity_known = matches!((dev, ino), (Some(_), Some(_)));
        if !identity_known {
            // planned 阶段没有身份，不能仅凭文件名隔离候选：只有路径不存在或
            // 内容已验证完整才删日志；非普通文件也不碰，保留待人工/后续。
            if st.st_mode & libc::S_IFMT != libc::S_IFREG {
                continue;
            }
            match check_download_candidate_complete(dest_fd, &c_name, None, None, len, &digest) {
                DownloadCandidateCheck::Complete => {
                    let _ = std::fs::remove_file(&path);
                }
                DownloadCandidateCheck::Unverifiable => continue,
                DownloadCandidateCheck::Mismatch => {
                    // planned 阶段在写入任何内容前就会原子更新身份；此时能出现的
                    // 本次候选只有刚 O_EXCL 创建的空文件。只隔离零长度候选，
                    // 其他有内容的同名文件视为外部对象，保留候选与日志。
                    if st.st_size != 0 {
                        continue;
                    }
                    let stale = std::ffi::CString::new(format!(
                        ".rclaw-stale-{}.part",
                        rclaw_sync::ids::random_hex::<8>()
                    ))
                    .unwrap_or_else(|_| {
                        std::ffi::CString::new(".rclaw-stale.part").expect("static")
                    });
                    if unsafe { libc::renameat(dest_fd, c_name.as_ptr(), dest_fd, stale.as_ptr()) }
                        == 0
                    {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
            continue;
        }
        let (Some(dev), Some(ino)) = (dev, ino) else {
            continue;
        };
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            // 最终路径已换成非普通文件（外部替换）：日志对应的本次候选不再存在。
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if st.st_dev as u64 != dev || st.st_ino as u64 != ino {
            // 候选已被外部对象替换：保留外部对象，日志作废。
            let _ = std::fs::remove_file(&path);
            continue;
        }
        match check_download_candidate_complete(
            dest_fd,
            &c_name,
            Some(dev),
            Some(ino),
            len,
            &digest,
        ) {
            DownloadCandidateCheck::Complete => {
                let _ = std::fs::remove_file(&path);
            }
            DownloadCandidateCheck::Unverifiable => {
                // 暂时打不开/读失败：保留日志与候选，下次再核对。
            }
            DownloadCandidateCheck::Mismatch => {
                let stale = std::ffi::CString::new(format!(
                    ".rclaw-stale-{}.part",
                    rclaw_sync::ids::random_hex::<8>()
                ))
                .unwrap_or_else(|_| std::ffi::CString::new(".rclaw-stale.part").expect("static"));
                if unsafe { libc::renameat(dest_fd, c_name.as_ptr(), dest_fd, stale.as_ptr()) } == 0
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
}

/// 旧版 Android（API<29）下载发布：把应用私有缓存目录中已写满的临时文件复制
/// 到目标目录内的 0700 隐藏暂存目录（`openat`/`O_EXCL`/`O_NOFOLLOW`）并经句柄
/// 双重核对长度与 SHA-256，再以 `linkat` 无覆盖原子发布；文件系统不支持硬链接
/// （旧版共享存储常态）时退到 O_EXCL|O_NOFOLLOW 独占创建最终候选并由同一句柄
/// 写入已核验内容：写入前在持久化应用私有目录（filesDir/download-journal）原子写
/// 恢复 journal，由 `FinalCandidateGuard` 负责失败/panic 隔离保留本次对象，另在
/// 每次发布前与 nativeInit 冷启动（持锁成功时）扫描残留 journal，把未完成的本次
/// 候选移出最终路径（保留为隐藏 `.rclaw-stale-*`）；
/// 绝不覆盖/删除他方对象，也不按路径 check-then-unlink；不删除调用方临时文件。
/// 返回 `"ok:<最终路径>"` 或 `"error:<原因>"`。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_publishDownloadNoReplace(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    tmp_path: JString<'_>,
    dest_dir: JString<'_>,
    base_name: JString<'_>,
) -> jstring {
    use sha2::{Digest as _, Sha256};
    use std::io::{Read as _, Write as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    let _publish_lock = DOWNLOAD_PUBLISH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let result = (|| -> Result<String, String> {
        let tmp_path = jstring_to_string(&mut env, &tmp_path)?;
        let dest_dir = jstring_to_string(&mut env, &dest_dir)?;
        let base_name = jstring_to_string(&mut env, &base_name)?;
        if base_name.is_empty()
            || base_name == "."
            || base_name == ".."
            || base_name.contains('/')
            || base_name.contains('\\')
            || base_name.contains('\0')
        {
            return Err("下载文件名非法".to_string());
        }
        let tmp = std::path::Path::new(&tmp_path);
        let journal_dir = download_journal_dir()
            .ok_or_else(|| "应用私有目录不可用，无法准备下载恢复日志".to_string())?;
        ensure_journal_dir(&journal_dir)?;
        recover_stale_download_journals(&journal_dir);
        let mut input = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(tmp)
            .map_err(|e| format!("打开下载暂存文件失败: {e}"))?;
        let input_meta = input.metadata().map_err(|e| e.to_string())?;
        if !input_meta.file_type().is_file() {
            return Err("下载暂存文件不是普通文件".to_string());
        }
        let input_len = input_meta.len();
        let input_dev = input_meta.dev();
        let input_ino = input_meta.ino();
        let dir = std::path::Path::new(&dest_dir);
        let c_dest = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| "下载目录路径包含 NUL".to_string())?;
        let dest_raw = unsafe {
            libc::open(
                c_dest.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if dest_raw < 0 {
            return Err(format!(
                "下载目录不存在: {}",
                std::io::Error::last_os_error()
            ));
        }
        let dest_fd = unsafe { std::fs::File::from_raw_fd(dest_raw) };
        if !dest_fd
            .metadata()
            .map_err(|e| format!("下载目录不存在: {e}"))?
            .is_dir()
        {
            return Err("下载目录不存在".to_string());
        }
        let nonce = rclaw_sync::ids::random_hex::<8>();
        let stage_dir_name = format!(".rclaw-dl-{}-{nonce}", std::process::id());
        let c_stage_dir = std::ffi::CString::new(stage_dir_name.as_str())
            .map_err(|_| "下载暂存目录名非法".to_string())?;
        if unsafe { libc::mkdirat(dest_fd.as_raw_fd(), c_stage_dir.as_ptr(), 0o700) } != 0 {
            return Err(format!(
                "创建下载暂存目录失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let stage_dir_raw = unsafe {
            libc::openat(
                dest_fd.as_raw_fd(),
                c_stage_dir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if stage_dir_raw < 0 {
            let error = std::io::Error::last_os_error();
            unsafe {
                libc::unlinkat(
                    dest_fd.as_raw_fd(),
                    c_stage_dir.as_ptr(),
                    libc::AT_REMOVEDIR,
                );
            }
            return Err(format!("打开下载暂存目录失败: {error}"));
        }
        let stage_dir = unsafe { std::fs::File::from_raw_fd(stage_dir_raw) };
        let stage_file_name = format!("payload-{}.part", rclaw_sync::ids::random_hex::<8>());
        let c_stage_file = std::ffi::CString::new(stage_file_name)
            .map_err(|_| "下载暂存文件名非法".to_string())?;
        let mut stage_guard = DownloadStagingGuard {
            dir_fd: Some(stage_dir),
            dir_path: dir.join(&stage_dir_name),
            file_name: c_stage_file.clone(),
            expected_identity: None,
        };
        let stage_dir_fd = stage_guard
            .dir_fd
            .as_ref()
            .expect("stage dir fd")
            .as_raw_fd();
        let stage_raw = unsafe {
            libc::openat(
                stage_dir_fd,
                c_stage_file.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o644 as libc::c_uint,
            )
        };
        if stage_raw < 0 {
            return Err(format!(
                "创建下载暂存文件失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut staging = unsafe { std::fs::File::from_raw_fd(stage_raw) };
        let opened_stage_meta = staging.metadata().map_err(|e| e.to_string())?;
        stage_guard.expected_identity = Some((opened_stage_meta.dev(), opened_stage_meta.ino()));
        let mut hasher = Sha256::new();
        let mut copied = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = input
                .read(&mut buffer)
                .map_err(|e| format!("读取下载暂存文件失败: {e}"))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            staging
                .write_all(&buffer[..read])
                .map_err(|e| format!("写入下载暂存文件失败: {e}"))?;
            copied += read as u64;
        }
        staging
            .sync_all()
            .map_err(|e| format!("同步下载暂存文件失败: {e}"))?;
        let digest: [u8; 32] = hasher.finalize().into();
        let digest_hex = digest_hex(&digest);
        if copied != input_len {
            return Err("下载暂存文件读取长度不一致，已取消".to_string());
        }
        let input_after = input.metadata().map_err(|e| e.to_string())?;
        if input_after.dev() != input_dev
            || input_after.ino() != input_ino
            || input_after.len() != input_len
        {
            return Err("下载暂存文件在读取期间发生变化，已取消".to_string());
        }
        verify_download_handle(&mut staging, input_len, &digest)?;
        let stage_meta = staging.metadata().map_err(|e| e.to_string())?;
        let stage_dev = stage_meta.dev();
        let stage_ino = stage_meta.ino();
        if stage_dev != opened_stage_meta.dev() || stage_ino != opened_stage_meta.ino() {
            return Err("下载暂存文件句柄身份发生变化，已取消".to_string());
        }
        let stage_stat = stat_regular_at(stage_dir_fd, &c_stage_file)?;
        if stage_stat.st_dev as u64 != stage_dev
            || stage_stat.st_ino as u64 != stage_ino
            || stage_stat.st_size as u64 != input_len
        {
            return Err("下载暂存文件身份发生变化，已取消".to_string());
        }
        let (stem, ext) = match base_name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
            _ => (base_name.clone(), String::new()),
        };
        for index in 0..10_000usize {
            let name = if index == 0 {
                base_name.clone()
            } else {
                format!("{stem} ({index}){ext}")
            };
            let c_name = std::ffi::CString::new(name.as_str())
                .map_err(|_| "下载文件名包含 NUL".to_string())?;
            let candidate = dir.join(&name);
            // 首选 linkat 无覆盖原子发布（同文件系统、同一 inode 多一个名字）。
            let link_rc = unsafe {
                libc::linkat(
                    stage_dir_fd,
                    c_stage_file.as_ptr(),
                    dest_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    0,
                )
            };
            if link_rc == 0 {
                if let Err(error) = verify_published_candidate(
                    dest_fd.as_raw_fd(),
                    &c_name,
                    stage_dev,
                    stage_ino,
                    input_len,
                    &digest,
                ) {
                    let _ = quarantine_owned_candidate(
                        dest_fd.as_raw_fd(),
                        stage_dir_fd,
                        &c_name,
                        stage_dev,
                        stage_ino,
                    );
                    return Err(error);
                }
                return Ok(format!("ok:{}", candidate.display()));
            }
            let link_error = std::io::Error::last_os_error();
            if link_error.kind() == std::io::ErrorKind::AlreadyExists {
                continue;
            }
            let raw = link_error.raw_os_error().unwrap_or(0);
            let link_unsupported = matches!(
                raw,
                libc::EPERM
                    | libc::EACCES
                    | libc::EXDEV
                    | libc::EINVAL
                    | libc::ENOSYS
                    | libc::EOPNOTSUPP
            );
            if !link_unsupported {
                return Err(format!("发布下载文件失败: {link_error}"));
            }
            // 不支持硬链接的卷（旧版共享存储常态）：先确认候选名当前不存在，
            // 写持久化 atomic planned journal，再以 O_EXCL|O_NOFOLLOW 独占创建
            // 最终候选并原子更新 journal 记录 (dev,ino)，由同一句柄写入已核验
            // 暂存内容。失败/panic 由 FinalCandidateGuard 隔离候选；只有确认
            // 候选已隔离/不存在/被替换或成功发布时才删除 journal。
            let mut probe_stat: libc::stat = unsafe { std::mem::zeroed() };
            let probe_rc = unsafe {
                libc::fstatat(
                    dest_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    &mut probe_stat,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if probe_rc == 0 {
                continue;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT) {
                return Err("无法核对下载目标候选名，已取消".to_string());
            }
            let journal_path = journal_dir.join(format!(
                ".rclaw-journal-{}.json",
                rclaw_sync::ids::random_hex::<8>()
            ));
            write_download_journal_atomic(
                &journal_dir,
                &journal_path,
                &dest_dir,
                &name,
                None,
                None,
                input_len,
                &digest_hex,
            )?;
            let out_raw = unsafe {
                libc::openat(
                    dest_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o644 as libc::c_uint,
                )
            };
            if out_raw < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    if std::fs::remove_file(&journal_path).is_err() {
                        let _ = std::fs::rename(
                            &journal_path,
                            journal_dir.join(format!(
                                ".rclaw-journal-{}.aborted",
                                rclaw_sync::ids::random_hex::<8>()
                            )),
                        );
                    }
                    continue;
                }
                let _ = std::fs::remove_file(&journal_path);
                return Err(format!("创建下载文件失败: {error}"));
            }
            let mut output = unsafe { std::fs::File::from_raw_fd(out_raw) };
            let out_meta = match output.metadata() {
                Ok(meta) => meta,
                Err(error) => {
                    // 身份不可得：不盲移候选；planned journal 留给恢复按零长度
                    // 候选规则确认/隔离，避免误伤外部文件。
                    return Err(format!("核对下载文件失败: {error}"));
                }
            };
            let out_dev = out_meta.dev();
            let out_ino = out_meta.ino();
            if !out_meta.is_file() || out_meta.len() != 0 {
                drop(output);
                let settled = quarantine_owned_candidate(
                    dest_fd.as_raw_fd(),
                    stage_dir_fd,
                    &c_name,
                    out_dev,
                    out_ino,
                );
                if settled {
                    let _ = std::fs::remove_file(&journal_path);
                }
                return Err("下载目标在创建后发生变化，已取消".to_string());
            }
            let mut candidate_guard = FinalCandidateGuard {
                dest_fd: dest_fd.as_raw_fd(),
                stage_dir_fd,
                name: c_name.clone(),
                dev: out_dev,
                ino: out_ino,
                armed: true,
                journal_path: Some(journal_path.clone()),
            };
            // 打开候选后立即原子持久化 (dev,ino)，之后任何崩溃都进入带身份的
            // 恢复路径，不再存在无身份内容窗口。
            write_download_journal_atomic(
                &journal_dir,
                &journal_path,
                &dest_dir,
                &name,
                Some(out_dev),
                Some(out_ino),
                input_len,
                &digest_hex,
            )?;
            let write_result: Result<(), String> = (|| {
                use std::io::{Seek as _, SeekFrom};
                staging
                    .seek(SeekFrom::Start(0))
                    .map_err(|e| format!("写入下载文件失败: {e}"))?;
                let mut buffer = [0u8; 64 * 1024];
                loop {
                    let read = staging
                        .read(&mut buffer)
                        .map_err(|e| format!("写入下载文件失败: {e}"))?;
                    if read == 0 {
                        break;
                    }
                    output
                        .write_all(&buffer[..read])
                        .map_err(|e| format!("写入下载文件失败: {e}"))?;
                }
                output
                    .sync_all()
                    .map_err(|e| format!("写入下载文件失败: {e}"))?;
                verify_download_handle(&mut output, input_len, &digest)?;
                let st = stat_regular_at(dest_fd.as_raw_fd(), &c_name)?;
                if st.st_dev as u64 != out_dev
                    || st.st_ino as u64 != out_ino
                    || st.st_size as u64 != input_len
                {
                    return Err("下载目标在写入期间被替换或变化，已取消".to_string());
                }
                Ok(())
            })();
            if let Err(error) = write_result {
                return Err(error);
            }
            candidate_guard.armed = false;
            return Ok(format!("ok:{}", candidate.display()));
        }
        Err("同名文件过多".to_string())
    })();
    let text = match result {
        Ok(value) => value,
        Err(error) => format!("error:{error}"),
    };
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// 任务窗 md 编辑保存（JS 桥 writeContent 的原生侧）：与桌面 `media_doc_write`
/// 调用**同一个** Rust 保存核心（更严路径守卫 + 与 agent 写工具同一把规范路径
/// 锁 + 读时哈希并发校验 + 原子写），保存成功后发布新的文档任务代次（新载荷 +
/// 新 meta + latest 指针），保证「系统打开」/冷恢复/同卡再点看到的是已保存的
/// 新内容。docKey 由 Activity 回传（Rust 签发的文档身份），原生端凭 latest
/// 指针 meta 复核「同篇 / 可写 / 基线一致」三件事后才落盘（codex R1 P1-6）——
/// JS 只提交文本与读时哈希。
///
/// 返回 JSON：成功 `{"ok":true,"sha256":...,"contentId":...,"gen":...,"payload":...,"meta":...}`；
/// 保存落盘但快照发布失败 `{"ok":true,"sha256":...,"snapshotError":...}`（工作区
/// 已是最新内容，前端保留新基线并提示旧快照，codex R1 P1-5）；
/// 失败 `{"error":"..."}`。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_saveDocContent(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    rel_path: JString<'_>,
    content: JString<'_>,
    expected_sha256: JString<'_>,
    display: JString<'_>,
    theme: JString<'_>,
    doc_key: JString<'_>,
) -> jstring {
    let outcome = (|| -> Result<serde_json::Value, String> {
        let rel_path = jstring_to_string(&mut env, &rel_path)?;
        let content = jstring_to_string(&mut env, &content)?;
        let expected_sha256 = jstring_to_string(&mut env, &expected_sha256)?;
        let display = jstring_to_string(&mut env, &display)?;
        let theme = jstring_to_string(&mut env, &theme)?;
        let doc_key = jstring_to_string(&mut env, &doc_key)?;

        // 内容里的 NUL 在保存链路（Java Modified UTF-8 ↔ 前端严格 UTF-8）两侧
        // 都容易出错：直接拒绝（正文 md 不含 NUL 是合理前提，codex R1 P1-7）。
        if content.contains('\u{0000}') {
            return Err("内容包含 NUL 字符，无法保存".into());
        }

        // home 统一解析（P1-8）：RCLAW_HOME 优先，回退 filesDir；上下文缺失拒写。
        let home = apk_home().ok_or_else(|| "宿主上下文未就绪，无法保存".to_string())?;

        // 任务窗发布与打开共用同一把锁（指针单写者不变量）。
        // 具名绑定保留到回收结束（仅编译器 unused 提示，codex R3 P0-1 附注）。
        let _open_guard = crate::commands::doc_task_open_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // P1-6（codex R1）：原生端凭共享定位函数找本篇最新有效 meta（latest
        // 指针优先 + 代次扫描兜底，排除 revoked/无载荷候选），复核——
        // ① 同篇：meta.path 与请求路径一致；
        // ② 可写：meta.writable == true（打开时无附件引用才签发）；
        // ③ 身份：meta.docKey 与回传 docKey 一致（缺身份的旧 meta 拒写）。
        // 基线一致性由保存核心的「重读磁盘哈希 == expected」承担（P1-2：发布
        // 失败时 meta.sha256 停在旧值，若比对 meta 基线会把正常重存误判为
        // 外部改写——磁盘哈希才是真正的并发写探测）。
        let latest_meta =
            crate::commands::doc_task_latest_meta_path(&home, &doc_key).ok_or_else(|| {
                "找不到本文档的任务窗元数据（可能已被关闭清理），请重新打开后再保存".to_string()
            })?;
        let meta_value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&latest_meta)
                .map_err(|e| format!("读取任务元数据失败: {e}"))?,
        )
        .map_err(|e| format!("任务元数据损坏: {e}"))?;
        if meta_value.get("writable").and_then(|x| x.as_bool()) != Some(true) {
            return Err("本文档为同步附件引用（只读），无法保存".into());
        }
        if meta_value.get("path").and_then(|x| x.as_str()) != Some(rel_path.as_str()) {
            return Err("保存目标与打开时的文档不一致，已拒绝".into());
        }
        let meta_doc_key = meta_value
            .get("docKey")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        if meta_doc_key.is_empty() || meta_doc_key != doc_key {
            return Err("文档身份不匹配（旧元数据或来源不明），已拒绝".into());
        }

        // 保存（同一核心 + 同一规范路径锁）。工作区根以 meta.base 为准
        // （v2.8.82 项目工作目录：打开时命中的那棵树——项目工作目录或存储根；
        // 项目会话的文档在项目目录里，回写必须同树，否则读 A 树写 B 树）。
        // P1-06/P1-03（codex R1/R2）：字段按类型严格分派——不存在（≤v2.8.81
        // 旧 meta）回退存储根；非字符串（null/数字等损坏）明确拒绝，绝不静默
        // 回退；字符串走身份校验。P1-02：记录值与存储根按**字符串直比**（同一
        // 构造方产出，会话内稳定），禁止通过重新解析旧路径改变身份——项目目录
        // 被换成指向存储的链接时，canonicalize 会把记录值重解释成存储根，身份
        // 即被偷换；项目记录值保存前重过 validate_workspace_hint（目录可能失效/
        // 被植入 sync 保护区/物理重定向）。
        // P1-01（codex R5）：阻塞保存要求 **canonical** 候选根——所有分支
        // （旧 meta 回退 / 存储等价 / 项目校验）统一产出 canonical 形态，入口
        // 不做任何重解释（目录被换成链接时 canonicalize 会偷换身份）。
        let storage_canonical = {
            let storage_root = home.join("agent");
            storage_root
                .canonicalize()
                .unwrap_or_else(|_| storage_root.clone())
        };
        let base = match meta_value.get("base") {
            None => storage_canonical,
            Some(serde_json::Value::String(raw)) => {
                if raw.as_str() == storage_canonical.to_string_lossy() {
                    storage_canonical
                } else {
                    let layout = rclaw_store::fs::Layout::new(&storage_canonical);
                    rclaw_runtime::turn::validate_workspace_hint(raw, &layout)
                        .ok_or_else(|| "文档工作区根已失效，请重新打开文档后再保存".to_string())?
                }
            }
            Some(_) => {
                return Err("文档工作区元数据损坏，请重新打开文档后再保存".into());
            }
        };
        let session_store =
            rclaw_store::SessionStore::new(rclaw_store::fs::Layout::new(home.join("agent")));
        let new_sha256 = crate::commands::save_workspace_doc_with_lock_blocking_and_index(
            &base,
            &rel_path,
            content.as_bytes(),
            &expected_sha256,
            &session_store,
        )?;

        // 发布新代：docKey 沿用打开时签发的身份（P0-2 修正——不能按 path 重算，
        // 否则带 chatId 打开的文档会发布到另一张任务卡的命名空间）。
        let extension = rel_path
            .rsplit('.')
            .next()
            .unwrap_or("md")
            .to_ascii_lowercase();
        let published = match crate::commands::publish_doc_task_generation(
            &home,
            &doc_key,
            display.trim(),
            &rel_path,
            theme.trim(),
            content.as_bytes(),
            &extension,
            true,
            &base,
        ) {
            Ok(published) => published,
            // P1-5：工作区已落盘——不能回滚工作区（那才是真丢稿）。返回 ok+新基线
            // +snapshotError，前端保留新基线并提示旧快照（系统打开读旧载荷）。
            Err(publish_error) => {
                return Ok(serde_json::json!({
                    "ok": true,
                    "sha256": new_sha256,
                    "snapshotError": format!("保存成功，但任务窗快照刷新失败: {publish_error}"),
                }));
            }
        };
        // P1-4（codex R1 P1-1 修正）：退役 + 回收都在打开锁内完成（先释放再删
        // 会把并发发布的 meta 当孤儿误删）；只退役严格更旧（gen 三元组比较）的
        // 本篇 meta，载荷交引用扫描统一回收。
        {
            let payload_dir = home.join("doc_task");
            let keep_gen = crate::commands::doc_task_gen_key_of(&published.gen);
            let prefix = format!("meta-{doc_key}-");
            if let Ok(entries) = std::fs::read_dir(&payload_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !p.is_file() || !name.starts_with(&prefix) || !name.ends_with(".json") {
                        continue;
                    }
                    let gen = name
                        .strip_prefix(&prefix)
                        .and_then(|n| n.strip_suffix(".json"))
                        .unwrap_or_default();
                    if crate::commands::doc_task_gen_key_of(gen) < keep_gen {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
            crate::commands::reclaim_doc_task_orphans(&home);
        }
        Ok(serde_json::json!({
            "ok": true,
            "sha256": new_sha256,
            "contentId": published.content_id,
            "gen": published.gen,
            "payload": published.payload,
            "meta": published.meta_path.to_string_lossy(),
        }))
    })();
    let json = match outcome {
        Ok(value) => value.to_string(),
        Err(error) => serde_json::json!({ "error": error }).to_string(),
    };
    env.new_string(json)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// C2 宿主代次登记（设计 §4.2/§8.21）：Activity.onCreate 在拉起服务与 `super.onCreate`
/// 之前调用，返回本代 token；Rust 侧就绪按代次成立，旧代销毁只撤销自己。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_beginHostActivity(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    is_changing_configurations: jboolean,
) -> jlong {
    crate::c2_entry::host_activity_begin(is_changing_configurations == JNI_TRUE) as jlong
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_endHostActivity(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    generation: jlong,
    finishing: jboolean,
) {
    crate::c2_entry::host_activity_end(generation as u64, finishing == JNI_TRUE);
}

/// 新 Activity 完成 Tao/wry 登记（`super.onCreate` 返回后由 Kotlin 主线程 post）：
/// 普通 finish() 后的同进程重开在这里提交唯一建窗函数。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_hostActivityReady(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    generation: jlong,
) {
    crate::c2_entry::host_activity_ready(generation as u64);
}

/// 旧 Activity 的 `super.onDestroy()` 已返回（R24 P0）：wry 的旧实例清理消息
/// 已同步入 MainPipe，新代重建屏障可据此等待后安全建窗。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_hostActivityDestroyed(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    generation: jlong,
) {
    crate::c2_entry::host_activity_java_destroyed(generation as u64);
}

/// 登记 APK 实际 debuggable 标志（§5.2）：Rust 的 `debug_assertions` 与 Gradle 变体
/// 由 CI 配对，入口门禁仍以 APK 本体事实为准；未登记按关闭处理。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_registerApkDebuggable(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    debuggable: jboolean,
) {
    crate::c2_entry::register_apk_debuggable(debuggable == JNI_TRUE);
}

/// 登记当前 Activity 创建的主 WebView（JNI 全局引用）：页面加载完成回调必须与
/// 这个实例相同才把该代标成就绪（旧实例晚到的回调/空白首帧都不放行）。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_hostWebViewCreated(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    generation: jlong,
    webview: JObject<'_>,
) {
    crate::c2_entry::android_webview_created(generation as u64, &mut env, &webview);
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeInit(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    files_dir: JString<'_>,
    config_json: JString<'_>,
) -> jstring {
    let result = (|| -> anyhow::Result<()> {
        let vm = env.get_java_vm().map_err(anyhow::Error::from)?;
        rclaw_android::set_java_vm(vm);
        // 凭据持久化必须在 GUI 装配（tauri setup 可能早于服务 nativeStart）之前就绪；
        // 否则 platform_store 会固定选中 unavailable/内存后端，后续再装也不替换。
        rclaw_android::install_web_credential_cipher();
        // 本导出同样跑在 Java 线程上：这里也缓存一次 NativeBridge 类引用。界面先于前台
        // 服务起来时（nativeStart 还没被调用），原生线程上的 JNI 查询（前后台、网络是否
        // 按流量计费）才拿得到应用类。缓存失败不挡启动：nativeStart 里还会再试并报错。
        if let Err(error) = rclaw_android::jni_bridge::cache_native_bridge_class(&mut env) {
            rclaw_android::log_boot(&format!("nativeInit 缓存 NativeBridge 类失败: {error}"));
        }
        let dir = env
            .get_string(&files_dir)
            .map(|s| s.to_string_lossy().into_owned())
            .map_err(anyhow::Error::from)?;
        if dir.trim().is_empty() {
            anyhow::bail!("filesDir 不能为空");
        }
        // 宿主边界下发的全量启动 JSON（R20 P1-03）：GUI 抢到首次装配时，
        // 首迁见证也能看到 PackageManager 事实，而不是退回落盘见证。未提供时
        // 仍记最小上下文（服务 nativeStart 稍后会带全量配置覆盖）。
        let provided = if config_json.is_null() {
            None
        } else {
            env.get_string(&config_json)
                .ok()
                .map(|value| value.to_string_lossy().into_owned())
        };
        let context_json = match provided {
            Some(json) if !json.trim().is_empty() => json,
            _ => serde_json::json!({ "files_dir": dir.trim() }).to_string(),
        };
        let files_path = std::path::PathBuf::from(dir.trim());
        rclaw_android::record_host_context(files_path.clone(), context_json);
        let journal_dir = files_path.join("download-journal");
        if journal_dir.is_dir() {
            if let Ok(_publish_guard) = DOWNLOAD_PUBLISH_LOCK.try_lock() {
                recover_stale_download_journals(&journal_dir);
            }
        }
        // 冷启动清扫（R27-02）：nativeInit 只在宿主进程跑一次，此刻内存活动表
        // 必然为空——上一轮宿主/隔离进程残留的 weblogin-* 产物（含密文结果）
        // 全部失效，可安全清除。
        // 清扫失败不阻断启动（R30-03）：启动入口会在占槽前重试并 fail-closed。
        if let Err(error) = rclaw_android::sweep_web_login_artifacts() {
            rclaw_android::log_boot(&format!("冷启动清扫失败（占槽前将重试）: {error}"));
        }
        Ok(())
    })();
    result_string(env, result)
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeStart(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    config_json: JString<'_>,
    python_bridge: jni::objects::JObject<'_>,
) -> jstring {
    let config = (|| -> anyhow::Result<()> {
        let vm = env.get_java_vm().map_err(anyhow::Error::from)?;
        rclaw_android::set_java_vm(vm);
        // 凭据持久化必须在任何装配/登录之前就绪（Keystore AES-GCM）。
        rclaw_android::install_web_credential_cipher();
        rclaw_android::set_python_bridge(&env, python_bridge)?;
        // 本导出跑在 Java 线程上：此刻缓存 NativeBridge 类引用，attached 原生
        // 线程（tauri 命令）后续的 JNI 调用才能拿到应用类（否则 FATAL）。
        rclaw_android::jni_bridge::cache_native_bridge_class(&mut env)?;
        let json = env
            .get_string(&config_json)
            .map(|s| s.to_string_lossy().into_owned())
            .map_err(anyhow::Error::from)?;
        let launch: rclaw_android::AndroidConfig = serde_json::from_str(&json)?;
        let files_dir = std::path::PathBuf::from(launch.files_dir.trim());
        rclaw_android::record_host_context(files_dir.clone(), json.clone());
        // v2 语义：不再走 v0.2.0 的 rclaw_android::start 独立运行时；GUI 场景由
        // tauri setup 装配。服务无头场景（GUI 从未打开）：filesDir/rclaw.toml 已
        // 存在时在独立线程装配共享运行时（napcat/weixin 通道随即可用）。
        // 同进程「停止 → 再启动」：槽内运行时仍在跑，重新亮起健康信号即可，不再新建
        // 一个（故意泄漏的）runtime 去发现「已就绪」——每次重启都泄漏一套线程。
        if apk_runtime_slot()
            .try_lock()
            .is_ok_and(|slot| slot.is_some())
        {
            rclaw_android::set_runtime_healthy(true);
            tracing::info!("APK 共享运行时已就绪，nativeStart 复用");
            return Ok(());
        }
        if files_dir.join("rclaw.toml").is_file() {
            std::thread::Builder::new()
                .name("rclaw-apk-headless".into())
                .spawn(move || {
                    // 故意泄漏：block_on 返回（共享运行时入槽即返回）后 runtime
                    // 若被 drop，agent/心跳/cron 等全部 tokio 任务随之取消——
                    // 心跳停喂，Java 看门狗 150s 后判死杀进程（偶发前台退出的
                    // 真因）。该 runtime 本就是进程级全局运行时，随进程共存亡。
                    let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(
                        tokio::runtime::Builder::new_multi_thread()
                            .worker_threads(2)
                            .enable_all()
                            .build()
                            .expect("构建 APK 无头 tokio runtime 失败"),
                    ));
                    runtime.block_on(async move {
                        let mut slot = apk_runtime_slot().lock().await;
                        if slot.is_some() {
                            // 同进程「停止 → 再启动」：既有运行时（agent loop / 通道 /
                            // cron / 心跳任务）仍在泄漏的 runtime 上跑，直接重新亮起
                            // 健康信号即可，不能再装配一套（否则双 agent 同时消费
                            // 同一通道与 cron 表：重复回复、定时任务双发）。
                            rclaw_android::set_runtime_healthy(true);
                            tracing::info!("APK 共享运行时已就绪，无头启动跳过");
                            return;
                        }
                        match crate::agent::assemble_apk_agent(&json, None).await {
                            Ok((agent, pending_outbound)) => {
                                *slot = Some(ApkRuntime {
                                    agent,
                                    pending_outbound,
                                });
                                tracing::info!("APK 无头运行时已就绪（等待 GUI 采用）");
                            }
                            Err(error) => {
                                tracing::error!("APK 无头装配失败: {error}");
                                crate::android_boot_log(&format!("无头装配失败: {error}"));
                            }
                        }
                    });
                })
                .map_err(anyhow::Error::from)?;
        }
        Ok(())
    })();
    result_string(env, config)
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeStop(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    // v0.2.0 独立 host 线程（rclaw_android::start/stop）已删除：nativeStop
    // 只做健康信号清除（GUI 若在前台，其句柄仍有效直到进程退出）。
    // 槽内运行时不清：它跑在故意泄漏的进程级 runtime 上，清槽停不掉任何任务，
    // 只会让同进程的下一次 nativeStart / GUI 启动再装配一套并行的 agent。
    rclaw_android::set_runtime_healthy(false);
    result_string(env, Ok(()))
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeIsHealthy(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jboolean {
    if rclaw_android::is_healthy() {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// `:weblogin` 隔离进程内构造并验证登录材料（C1）。
///
/// 在**隔离进程**里完成 `build_credential` + 身份校验，成功后只回传最小类型化凭据；
/// 失败/未完成只回状态。这样未经校验的原始 script/cookie 不再越过进程边界。
///
/// 返回：`"not_ready"` / `"error:<msg>"` / `{"vendor":..,"fields":{..}}`（已校验）。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_verifyWebLogin(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    vendor: JString<'_>,
    origin: JString<'_>,
    script: JString<'_>,
    cookies: JString<'_>,
) -> jstring {
    let read = |env: &mut JNIEnv<'_>, value: &JString<'_>| -> Result<String, String> {
        env.get_string(value)
            .map(|text| text.to_string_lossy().into_owned())
            .map_err(|error| error.to_string())
    };
    let outcome = (|| -> Result<String, String> {
        let vendor_id = read(&mut env, &vendor)?;
        let origin = read(&mut env, &origin)?;
        let script_raw = read(&mut env, &script)?;
        let cookies_raw = read(&mut env, &cookies)?;
        let vendor = rclaw_llm::web::WebVendor::from_id(&vendor_id)
            .ok_or_else(|| format!("未知厂商 {vendor_id}"))?;
        let script: serde_json::Value =
            serde_json::from_str(&script_raw).unwrap_or(serde_json::Value::Null);
        // 逐端点材料（R19-07）：新协议 `{all:{…},byUrl:{url:{…}}}`；
        // 旧格式（纯合并表）按单用途厂商处理，多用途厂商会因缺路径材料被拒绝。
        let cookies_value: serde_json::Value =
            serde_json::from_str(&cookies_raw).unwrap_or(serde_json::Value::Null);
        let per_url_present = cookies_value
            .get("byUrl")
            .map(|value| value.is_object())
            .unwrap_or(false);
        let ambiguous_by_url: std::collections::BTreeMap<String, Vec<String>> = cookies_value
            .get("ambiguousByUrl")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        let (cookies, cookies_by_url) = if per_url_present {
            let all = cookies_value
                .get("all")
                .and_then(|value| {
                    serde_json::from_value::<std::collections::BTreeMap<String, String>>(
                        value.clone(),
                    )
                    .ok()
                })
                .unwrap_or_default();
            let by_url = cookies_value
                .get("byUrl")
                .and_then(|value| {
                    serde_json::from_value::<
                        std::collections::BTreeMap<
                            String,
                            std::collections::BTreeMap<String, String>,
                        >,
                    >(value.clone())
                    .ok()
                })
                .unwrap_or_default();
            (all, by_url)
        } else {
            (
                serde_json::from_value::<std::collections::BTreeMap<String, String>>(cookies_value)
                    .unwrap_or_default(),
                std::collections::BTreeMap::new(),
            )
        };
        let capture = rclaw_llm::web::login::LoginCapture {
            origin: Some(origin),
            script,
            cookies,
            cookies_by_url,
            per_url: per_url_present,
            ambiguous_by_url,
            authorization: None,
        };
        // 「材料尚未齐备」（Config: 登录尚未完成）是**暂态**：继续轮询到 deadline，
        // 不能当成终态错误结束登录窗口；格式/永久不支持才算错误（R15-02）。
        let mut credential = match rclaw_llm::web::login::build_credential(vendor, &capture) {
            Ok(credential) => credential,
            Err(rclaw_llm::LlmError::Config(message)) if message.contains("登录尚未完成") => {
                return Ok("not_ready".to_string());
            }
            Err(error) => return Err(error.to_string()),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let verified = runtime
            .block_on(rclaw_llm::web::vendors::verify_for_login(
                &mut credential,
                None,
            ))
            .map_err(|error| error.to_string())?;
        if !verified {
            return Ok("not_ready".to_string());
        }
        // 完整最小凭据：字段 + 到期元数据一起回传（R15-02）。缺到期时间会让
        // APK 后续无法按「已知到期」走准入续期；协议带版本号，宿主只认 v1。
        Ok(serde_json::json!({
            "state": "ready",
            "protocol": 1,
            "credential": credential,
        })
        .to_string())
    })();
    let text = match outcome {
        Ok(text) => text,
        Err(error) => format!("error:{error}"),
    };
    env.new_string(text)
        .map(|value| value.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// 界面进入 / 离开前台（`NativeBridge.setForeground`，由 MainActivity 的 onResume /
/// onPause 调用）：通知多端同步引擎——后台放宽轮询且只在非计费网络下进行，回到前台立即
/// 同步。引擎还没装配或同步没开时什么都不做；只是往引擎线程投一条消息，不阻塞界面线程。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeSetForeground(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    foreground: jboolean,
) {
    crate::sync_host::set_foreground(foreground != JNI_FALSE);
    // ask_user 退后台补发（docs/ask-user-design.md §6）：离开前台时把仍 pending
    // 的提问补发通知；回到前台不撤（通知由 Settled 撤销）。
    crate::ask_notify::on_foreground(foreground != JNI_FALSE);
}

/// MainActivity 在 nativeInit 后推送当前 APK 版本（与内置 skill marker 同源，
/// `PackageManager.lastUpdateTime`）；版本握手期望值的 GUI 路径来源。空串 = 清除。
/// 返回 void（Java 侧声明一致）：读串失败只落日志——版本缺失会让 Rust 退旧语义
/// （resolve 侧已有 boot log），不能因返回串协议不一致引入未定义行为。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeSetBundledSkillsVersion(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    version: JString<'_>,
) {
    let received = match env.get_string(&version) {
        Ok(value) => value.to_string_lossy().into_owned(),
        Err(error) => {
            // 此刻 tracing 订阅器尚未初始化（init_tracing 在 prepare_environment
            // 之后），boot_debug.log 是唯一可靠通道。
            rclaw_android::log_boot(&format!("nativeSetBundledSkillsVersion 读串失败: {error}"));
            return;
        }
    };
    let received = received.trim();
    if received.is_empty() {
        rclaw_android::set_bundled_skills_version(None);
    } else {
        rclaw_android::set_bundled_skills_version(Some(received.to_string()));
    }
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeWebLoginResult(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    json: JString<'_>,
) {
    let Ok(value) = env.get_string(&json) else {
        return;
    };
    rclaw_android::submit_web_login_result(&value.to_string_lossy());
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeResolveAgentRoot(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    config_json: JString<'_>,
) -> jstring {
    let result = env
        .get_string(&config_json)
        .map(|json| json.to_string_lossy().into_owned())
        .map_err(anyhow::Error::from)
        .and_then(|json| rclaw_android::resolve_agent_root(&json));
    let payload = match result {
        Ok(path) => serde_json::json!({"ok": true, "path": path.display().to_string()}),
        Err(error) => serde_json::json!({"ok": false, "error": error.to_string()}),
    };
    env.new_string(payload.to_string())
        .map(|value| value.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// C2：系统分享正文的配对码检查（聊天正文口径：普通正文 + `[附件]`/`[引用媒体]`
/// 行的文件名规则；与桌面分类/签票/提交、Android 消费侧同一实现）。
///
/// Kotlin 侧只调用这一份实现，不自己维护空白集合，避免两端口径分叉。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_containsPairingCode(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
) -> jboolean {
    let hit = env
        .get_string(&text)
        .map(|value| {
            rclaw_store::redact::contains_pairing_code_in_chat_text(&value.to_string_lossy())
        })
        .unwrap_or(false);
    if hit {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// C2：文件名的配对码检查（去全部空白、无前置词边界；与 Rust 发送侧同一实现）。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_containsPairingCodeInFilename(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    name: JString<'_>,
) -> jboolean {
    let hit = env
        .get_string(&name)
        .map(|value| {
            rclaw_store::redact::contains_pairing_code_in_filename(&value.to_string_lossy())
        })
        .unwrap_or(false);
    if hit {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}
