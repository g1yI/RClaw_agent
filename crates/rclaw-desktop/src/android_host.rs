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

/// 目录是否**确实私有**于当前应用（codex R10 #3）：必须是我们自己的有效 uid
/// 拥有、且 group/other 无任何权限位（通常是 0700）。共享存储目录（他人可写
/// 的父目录）即使自身 0700 也可被同目录写者改名替换，不能当作破坏性清理空间。
fn dir_is_private_owned(dir_fd: std::os::unix::io::RawFd) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dir_fd, &mut st) } != 0 {
        return false;
    }
    let euid = unsafe { libc::geteuid() };
    st.st_mode & libc::S_IFMT == libc::S_IFDIR && st.st_uid == euid && st.st_mode & 0o077 == 0
}

/// 目录句柄是否为空（仅 `.` / `..`）：用独立目录描述（不共享偏移），枚举出错
/// 必须返回 Err 而不是当成空目录（codex R10 #3：拒绝枚举错误）。
fn dir_is_empty_fd(dir_fd: std::os::unix::io::RawFd) -> Result<bool, String> {
    let dot = std::ffi::CString::new(".").expect("static");
    let raw = unsafe {
        libc::openat(
            dir_fd,
            dot.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(format!(
            "打开清理目录枚举句柄失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    let dirp = unsafe { libc::fdopendir(raw) };
    if dirp.is_null() {
        let error = std::io::Error::last_os_error();
        unsafe {
            libc::close(raw);
        }
        return Err(format!("打开清理目录枚举失败: {error}"));
    }
    let mut empty = true;
    loop {
        unsafe {
            *libc::__errno() = 0;
        }
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            let errno = unsafe { *libc::__errno() };
            if errno != 0 {
                unsafe {
                    libc::closedir(dirp);
                }
                return Err(format!(
                    "枚举清理目录失败: {}",
                    std::io::Error::from_raw_os_error(errno)
                ));
            }
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = name.to_bytes();
        if bytes != b"." && bytes != b".." {
            empty = false;
            break;
        }
    }
    unsafe {
        libc::closedir(dirp);
    }
    Ok(empty)
}

/// 在 `parent_fd` 下创建一个 0700 私有清理目录并用句柄核对「父目录与新建目录
/// 都是本应用私有的同一目录对象且为空」；任何核对失败都返回 Err，调用方不得执行
/// 破坏性清理（codex R9 #2 / R10 #3：破坏性删除只在真正私有的已验证目录内进行）。
fn create_verified_cleanup_dir(
    parent_fd: std::os::unix::io::RawFd,
    context: &str,
) -> Result<(std::fs::File, std::ffi::CString), String> {
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    if !dir_is_private_owned(parent_fd) {
        return Err(format!("{context}: 清理父目录不是应用私有目录"));
    }
    for _ in 0..8 {
        let name = format!(".rclaw-trash-{}", rclaw_sync::ids::random_hex::<8>());
        let c_name = std::ffi::CString::new(name).map_err(|_| "清理目录名非法".to_string())?;
        let rc = unsafe { libc::mkdirat(parent_fd, c_name.as_ptr(), 0o700) };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EEXIST) {
                continue;
            }
            return Err(format!("{context}: 创建私有清理目录失败: {error}"));
        }
        let raw = unsafe {
            libc::openat(
                parent_fd,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            let error = std::io::Error::last_os_error();
            let _ = unsafe { libc::unlinkat(parent_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) };
            return Err(format!("{context}: 打开私有清理目录失败: {error}"));
        }
        let dir = unsafe { std::fs::File::from_raw_fd(raw) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let mut pst: libc::stat = unsafe { std::mem::zeroed() };
        let fd_ok = unsafe { libc::fstat(dir.as_raw_fd(), &mut st) } == 0;
        let parent_ok = unsafe {
            libc::fstatat(
                parent_fd,
                c_name.as_ptr(),
                &mut pst,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0;
        let own_private =
            fd_ok && st.st_uid == unsafe { libc::geteuid() } && st.st_mode & 0o077 == 0;
        let empty = match dir_is_empty_fd(dir.as_raw_fd()) {
            Ok(empty) => empty,
            Err(error) => {
                let _ = unsafe { libc::unlinkat(parent_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) };
                return Err(format!("{context}: {error}"));
            }
        };
        if !fd_ok
            || !parent_ok
            || !own_private
            || st.st_dev != pst.st_dev
            || st.st_ino != pst.st_ino
            || st.st_mode & libc::S_IFMT != libc::S_IFDIR
            || !empty
        {
            let _ = unsafe { libc::unlinkat(parent_fd, c_name.as_ptr(), libc::AT_REMOVEDIR) };
            return Err(format!("{context}: 私有清理目录身份无法核对"));
        }
        return Ok((dir, c_name));
    }
    Err(format!("{context}: 无法生成唯一私有清理目录"))
}

/// 仅当目录仍指向我们持有的同一个目录对象且为空时移除它（身份不符/非空保留）。
fn remove_verified_cleanup_dir(
    parent_fd: std::os::unix::io::RawFd,
    dir: &std::fs::File,
    c_name: &std::ffi::CStr,
) {
    use std::os::unix::io::AsRawFd as _;
    if !dir_is_private_owned(parent_fd) || !dir_is_private_owned(dir.as_raw_fd()) {
        return;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let mut pst: libc::stat = unsafe { std::mem::zeroed() };
    let fd_ok = unsafe { libc::fstat(dir.as_raw_fd(), &mut st) } == 0;
    let parent_ok = unsafe {
        libc::fstatat(
            parent_fd,
            c_name.as_ptr(),
            &mut pst,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0;
    if fd_ok
        && parent_ok
        && st.st_dev == pst.st_dev
        && st.st_ino == pst.st_ino
        && st.st_mode & libc::S_IFMT == libc::S_IFDIR
    {
        unsafe {
            libc::unlinkat(parent_fd, c_name.as_ptr(), libc::AT_REMOVEDIR);
        }
    }
}

/// 同目录句柄间 no-replace 改名：Android 先通过 dlsym 解析 bionic 导出的
/// `renameat2`（API 30+）；符号缺失（API 26/27 等）时直接走 `SYS_renameat2`
/// 系统调用（内核支持即可用，避免回退 linkat 制造副本）。仍不可用时返回
/// ENOSYS/内核错误，由调用方按「保留冲突」处理（codex R9 #4 / R11-c）。
fn renameat2_noreplace_at(
    src_fd: std::os::unix::io::RawFd,
    src_name: &std::ffi::CStr,
    dst_fd: std::os::unix::io::RawFd,
    dst_name: &std::ffi::CStr,
) -> Result<(), std::io::Error> {
    const RENAME_NOREPLACE_FLAG: libc::c_uint = 1;
    type RenameAt2Fn = unsafe extern "C" fn(
        libc::c_int,
        *const libc::c_char,
        libc::c_int,
        *const libc::c_char,
        libc::c_uint,
    ) -> libc::c_int;
    static RENAMEAT2: OnceLock<Option<RenameAt2Fn>> = OnceLock::new();
    let func = *RENAMEAT2.get_or_init(|| {
        let symbol = b"renameat2\0";
        let ptr =
            unsafe { libc::dlsym(std::ptr::null_mut(), symbol.as_ptr() as *const libc::c_char) };
        if ptr.is_null() {
            None
        } else {
            Some(unsafe { std::mem::transmute::<*mut libc::c_void, RenameAt2Fn>(ptr) })
        }
    });
    if let Some(func) = func {
        let rc = unsafe {
            func(
                src_fd,
                src_name.as_ptr(),
                dst_fd,
                dst_name.as_ptr(),
                RENAME_NOREPLACE_FLAG,
            )
        };
        return if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        };
    }
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2 as libc::c_long,
                src_fd,
                src_name.as_ptr(),
                dst_fd,
                dst_name.as_ptr(),
                RENAME_NOREPLACE_FLAG as libc::c_uint,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        Err(std::io::Error::last_os_error())
    }
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
    }
}

/// renameat2(RENAME_NOREPLACE) 不可用的错误（旧内核/旧 Bionic符号缺失/文件
/// 系统不支持标志）：此时需要回退到硬链接方案；两者都不可用时应 fail-safe。
fn renameat2_unavailable(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
    )
}

/// 无覆盖把私有目录内的对象放回公共名（先 linkat，硬链接不支持时用
/// renameat2(RENAME_NOREPLACE)）；返回 true 表示公共名已建立同一对象。
fn restore_named_entry_no_replace(
    src_fd: std::os::unix::io::RawFd,
    src_name: &std::ffi::CStr,
    dst_fd: std::os::unix::io::RawFd,
    dst_name: &std::ffi::CStr,
) -> bool {
    let link_rc = unsafe { libc::linkat(src_fd, src_name.as_ptr(), dst_fd, dst_name.as_ptr(), 0) };
    if link_rc == 0 {
        return true;
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EEXIST) {
        return false;
    }
    renameat2_noreplace_at(src_fd, src_name, dst_fd, dst_name).is_ok()
}

fn log_cleanup_conflict(context: &str, detail: &str) {
    let message = format!("下载恢复清理冲突（对象已保留，未删除）: {context}: {detail}");
    tracing::warn!("{message}");
    rclaw_android::log_boot(&message);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisposeOutcome {
    Removed,
    Retained,
    MismatchRestored,
    MismatchRetained,
}

/// 原子写一个清理恢复日志（codex R10 #12：每次位移前先持久化目标位置）。
fn write_json_file_atomic(
    dir: &std::path::Path,
    path: &std::path::Path,
    value: &serde_json::Value,
) -> Result<(), String> {
    use std::io::Write as _;
    let tmp_path = dir.join(format!(
        ".rclaw-write-{}.tmp",
        rclaw_sync::ids::random_hex::<8>()
    ));
    let write_result = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("写入清理恢复日志失败: {e}"))?;
        file.write_all(value.to_string().as_bytes())
            .map_err(|e| format!("写入清理恢复日志失败: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("同步清理恢复日志失败: {e}"))?;
        drop(file);
        std::fs::rename(&tmp_path, path).map_err(|e| format!("替换清理恢复日志失败: {e}"))?;
        sync_journal_dir(dir)
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_result
}

/// 清理位移日志（codex R10 #12）：`dispose_public_entry_verified` 把对象移入
/// `.rclaw-trash-*` 之前先写入，记录原公共目录/名字、私有清理目录路径/身份、
/// 移入名与预期对象身份；崩溃或恢复失败时恢复侧凭它把对象无覆盖放回原位。
#[allow(clippy::too_many_arguments)]
fn write_cleanup_journal(
    journal_dir: &std::path::Path,
    journal_path: &std::path::Path,
    parent_fd: std::os::unix::io::RawFd,
    parent_path: &std::path::Path,
    name: &str,
    cleanup_dir_path: &std::path::Path,
    cleanup_dir_dev: u64,
    cleanup_dir_ino: u64,
    cleanup_name: &str,
    moved_name: &str,
    expected: (u64, u64),
    actual: Option<(u64, u64)>,
    state: &str,
) -> Result<(), String> {
    let Some(parent_text) = parent_path.to_str() else {
        return Err("清理父目录路径不是合法 UTF-8".to_string());
    };
    let Some(cleanup_dir_text) = cleanup_dir_path.to_str() else {
        return Err("清理目录路径不是合法 UTF-8".to_string());
    };
    let mut parent_stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(parent_fd, &mut parent_stat) } != 0 {
        return Err("无法核对清理父目录身份".to_string());
    }
    let value = serde_json::json!({
        "kind": "cleanup",
        "parent": parent_text,
        "parent_dev": parent_stat.st_dev.to_string(),
        "parent_ino": parent_stat.st_ino.to_string(),
        "name": name,
        "cleanup_dir": cleanup_dir_text,
        "cleanup_dir_dev": cleanup_dir_dev.to_string(),
        "cleanup_dir_ino": cleanup_dir_ino.to_string(),
        "cleanup_name": cleanup_name,
        "moved_name": moved_name,
        "expected_dev": expected.0.to_string(),
        "expected_ino": expected.1.to_string(),
        "actual_dev": actual.map(|v| v.0.to_string()),
        "actual_ino": actual.map(|v| v.1.to_string()),
        "state": state,
    });
    write_json_file_atomic(journal_dir, journal_path, &value)
}

/// 破坏性清理唯一入口：先把目标路径原子移入刚创建并核对过的私有目录，在私有
/// 目录内核对对象身份与预期 (dev,ino) 一致才 unlink；移动瞬间被替换成他方对象
/// 则尝试 no-replace 放回原名，放不回也只在私有目录保留、绝不删除（codex R9 #2）。
/// 移动前先写清理恢复日志（codex R10 #12），清理目录必须是应用私有目录
/// （codex R10 #3），移动用无覆盖原语（codex R10 #11）。
fn dispose_public_entry_verified(
    parent_fd: std::os::unix::io::RawFd,
    name: &std::ffi::CStr,
    expected_dev: u64,
    expected_ino: u64,
    context: &str,
    parent_path: &std::path::Path,
) -> DisposeOutcome {
    use std::os::unix::io::AsRawFd as _;
    let Ok((cleanup_dir, cleanup_name)) = create_verified_cleanup_dir(parent_fd, context) else {
        return DisposeOutcome::Retained;
    };
    let cleanup_fd = cleanup_dir.as_raw_fd();
    let mut cleanup_stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(cleanup_fd, &mut cleanup_stat) } != 0
        || !dir_is_private_owned(cleanup_fd)
    {
        remove_verified_cleanup_dir(parent_fd, &cleanup_dir, &cleanup_name);
        return DisposeOutcome::Retained;
    }
    let cleanup_name_text = cleanup_name.to_string_lossy().into_owned();
    let moved_text = format!(".rclaw-moved-{}", rclaw_sync::ids::random_hex::<8>());
    let moved_name = match std::ffi::CString::new(moved_text.as_str()) {
        Ok(name) => name,
        Err(_) => {
            remove_verified_cleanup_dir(parent_fd, &cleanup_dir, &cleanup_name);
            return DisposeOutcome::Retained;
        }
    };
    // 清理日志是位移的前提：日志目录不可用 / 写入失败则不移动目标（fail-safe）。
    let Some(journal_dir) = download_journal_dir() else {
        remove_verified_cleanup_dir(parent_fd, &cleanup_dir, &cleanup_name);
        return DisposeOutcome::Retained;
    };
    if ensure_journal_dir(&journal_dir).is_err() {
        remove_verified_cleanup_dir(parent_fd, &cleanup_dir, &cleanup_name);
        return DisposeOutcome::Retained;
    }
    let cleanup_dir_path = parent_path.join(&cleanup_name_text);
    let journal_path = journal_dir.join(format!(
        ".rclaw-cleanup-{}.json",
        rclaw_sync::ids::random_hex::<8>()
    ));
    let name_text = name.to_string_lossy().into_owned();
    if write_cleanup_journal(
        &journal_dir,
        &journal_path,
        parent_fd,
        parent_path,
        &name_text,
        &cleanup_dir_path,
        cleanup_stat.st_dev as u64,
        cleanup_stat.st_ino as u64,
        &cleanup_name_text,
        &moved_text,
        (expected_dev, expected_ino),
        None,
        "move-intent",
    )
    .is_err()
    {
        remove_verified_cleanup_dir(parent_fd, &cleanup_dir, &cleanup_name);
        return DisposeOutcome::Retained;
    }
    match renameat2_noreplace_at(parent_fd, name, cleanup_fd, &moved_name) {
        Ok(()) => {}
        Err(error) => {
            let _ = std::fs::remove_file(&journal_path);
            remove_verified_cleanup_dir(parent_fd, &cleanup_dir, &cleanup_name);
            if error.raw_os_error() == Some(libc::ENOENT) {
                return DisposeOutcome::Removed;
            }
            return DisposeOutcome::Retained;
        }
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let stat_ok = unsafe {
        libc::fstatat(
            cleanup_fd,
            moved_name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0;
    let identity_matches = stat_ok
        && st.st_mode & libc::S_IFMT == libc::S_IFREG
        && st.st_dev as u64 == expected_dev
        && st.st_ino as u64 == expected_ino;
    if identity_matches {
        if unsafe { libc::unlinkat(cleanup_fd, moved_name.as_ptr(), 0) } == 0 {
            let _ = std::fs::remove_file(&journal_path);
            remove_verified_cleanup_dir(parent_fd, &cleanup_dir, &cleanup_name);
            return DisposeOutcome::Removed;
        }
        let _ = write_cleanup_journal(
            &journal_dir,
            &journal_path,
            parent_fd,
            parent_path,
            &name_text,
            &cleanup_dir_path,
            cleanup_stat.st_dev as u64,
            cleanup_stat.st_ino as u64,
            &cleanup_name_text,
            &moved_text,
            (expected_dev, expected_ino),
            Some((expected_dev, expected_ino)),
            "moved",
        );
        log_cleanup_conflict(context, "私有清理目录内删除失败，对象已保留");
        return DisposeOutcome::Retained;
    }
    let actual = if stat_ok && st.st_mode & libc::S_IFMT == libc::S_IFREG {
        Some((st.st_dev as u64, st.st_ino as u64))
    } else {
        None
    };
    let _ = write_cleanup_journal(
        &journal_dir,
        &journal_path,
        parent_fd,
        parent_path,
        &name_text,
        &cleanup_dir_path,
        cleanup_stat.st_dev as u64,
        cleanup_stat.st_ino as u64,
        &cleanup_name_text,
        &moved_text,
        (expected_dev, expected_ino),
        actual,
        "moved",
    );
    let restored = restore_named_entry_no_replace(cleanup_fd, &moved_name, parent_fd, name);
    if restored {
        let mut again: libc::stat = unsafe { std::mem::zeroed() };
        let same = stat_ok
            && unsafe {
                libc::fstatat(
                    cleanup_fd,
                    moved_name.as_ptr(),
                    &mut again,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0
            && again.st_dev == st.st_dev
            && again.st_ino == st.st_ino;
        let duplicate_removed = if same {
            unsafe { libc::unlinkat(cleanup_fd, moved_name.as_ptr(), 0) == 0 }
        } else {
            true
        };
        if duplicate_removed {
            let _ = std::fs::remove_file(&journal_path);
            remove_verified_cleanup_dir(parent_fd, &cleanup_dir, &cleanup_name);
        } else {
            let _ = write_cleanup_journal(
                &journal_dir,
                &journal_path,
                parent_fd,
                parent_path,
                &name_text,
                &cleanup_dir_path,
                cleanup_stat.st_dev as u64,
                cleanup_stat.st_ino as u64,
                &cleanup_name_text,
                &moved_text,
                (expected_dev, expected_ino),
                actual,
                "restore-failed",
            );
        }
        log_cleanup_conflict(context, "清理瞬间对象被替换，已放回原公共名（未删除）");
        return DisposeOutcome::MismatchRestored;
    }
    let _ = write_cleanup_journal(
        &journal_dir,
        &journal_path,
        parent_fd,
        parent_path,
        &name_text,
        &cleanup_dir_path,
        cleanup_stat.st_dev as u64,
        cleanup_stat.st_ino as u64,
        &cleanup_name_text,
        &moved_text,
        (expected_dev, expected_ino),
        actual,
        "restore-failed",
    );
    log_cleanup_conflict(
        context,
        "清理瞬间对象被替换且无法无覆盖放回原名，已保留在私有临时目录",
    );
    DisposeOutcome::MismatchRetained
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreOutcome {
    Restored,
    Conflict,
}

/// 写独立残留记录（R11-d）：公共/非私有隔离目录里的副本（历史 linkat 副本或
/// renameat2 不可用时的 linkat 放回残留）无法在不违反「公共目录不按名删除」
/// 的前提下清理，因此在应用私有 journal 目录留下 `.rclaw-residue-*.json`
/// 独立跟踪记录。它替代「活动 journal 永久 conflict」：调用方可退役活动
/// journal 完成本次恢复，残留由该记录供人工/后续版本清理。写失败返回 false
/// （调用方保留 Conflict 重试）。
fn write_quarantine_residue_record(
    parent_path: &std::path::Path,
    q_name: &std::ffi::CStr,
    dev: u64,
    ino: u64,
    context: &str,
) -> bool {
    let Some(journal_dir) = download_journal_dir() else {
        return false;
    };
    if ensure_journal_dir(&journal_dir).is_err() {
        return false;
    }
    let Some(parent_text) = parent_path.to_str() else {
        return false;
    };
    let Ok(q_name_text) = q_name.to_str() else {
        return false;
    };
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let residue_path = journal_dir.join(format!(
        ".rclaw-residue-{}.json",
        rclaw_sync::ids::random_hex::<8>()
    ));
    let value = serde_json::json!({
        "kind": "residue",
        "q_dir": parent_text,
        "q_name": q_name_text,
        "dev": dev.to_string(),
        "ino": ino.to_string(),
        "context": context,
        "created_at": created_at,
    });
    write_json_file_atomic(&journal_dir, &residue_path, &value).is_ok()
}

/// 从已打开的目录句柄解析绝对路径（仅在 `q_parent_path` 缺失时用于写 residue
/// 记录）：先确认句柄确实是目录，再读 `/proc/self/fd/<fd>`；失败返回 None。
fn resolve_dir_path_from_fd(dir_fd: std::os::unix::io::RawFd) -> Option<std::path::PathBuf> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(dir_fd, &mut st) } != 0 || st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return None;
    }
    let link_path = std::ffi::CString::new(format!("/proc/self/fd/{dir_fd}")).ok()?;
    let mut buffer = [0u8; 4096];
    let len = unsafe {
        libc::readlink(
            link_path.as_ptr(),
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
        )
    };
    if len <= 0 || len as usize >= buffer.len() {
        return None;
    }
    let text = std::str::from_utf8(&buffer[..len as usize]).ok()?;
    if text.ends_with(" (deleted)") || !std::path::Path::new(text).is_absolute() {
        return None;
    }
    Some(std::path::PathBuf::from(text))
}

/// 目标公共名已是同一对象时的幂等收尾（R11 / R11-c / R11-d）：
/// - 私有隔离目录 + 路径可核对：调用 `dispose_public_entry_verified` 清理副本，
///   `Removed` 才返回 Restored；否则 Conflict 保留 journal 可重试（R10 #12）。
/// - 非私有隔离目录（公共下载目录等）或私有但路径缺失：不按名删除，写独立
///   residue 记录后返回 Restored，活动 journal 由调用方退役——以独立残留记录
///   替代「活动 journal 永久 Conflict」，保留跟踪但不阻断恢复（R11-d）。
///   `q_parent_path` 缺失时先 fstat 确认 q_fd 为目录并尝试从 `/proc/self/fd`
///   解析路径，仍失败则 Conflict（fail-closed）。residue 写失败同样返回
///   Conflict 保留 journal 重试。
fn finish_restored_cleanup(
    q_fd: std::os::unix::io::RawFd,
    q_name: &std::ffi::CStr,
    expected_dev: u64,
    expected_ino: u64,
    context: &str,
    q_parent_path: Option<&std::path::Path>,
) -> RestoreOutcome {
    if dir_is_private_owned(q_fd) {
        if let Some(parent_path) = q_parent_path {
            let outcome = dispose_public_entry_verified(
                q_fd,
                q_name,
                expected_dev,
                expected_ino,
                context,
                parent_path,
            );
            if outcome != DisposeOutcome::Removed {
                log_cleanup_conflict(
                    context,
                    "已恢复但隔离副本清理未完成，保留隔离副本与恢复日志",
                );
                return RestoreOutcome::Conflict;
            }
            return RestoreOutcome::Restored;
        }
        // 私有目录但 q_parent_path 缺失：无法 dispose，按下方残留路径处理（先
        // fstat 确认目录并解析路径），避免永久 Conflict。
    }
    // 非私有隔离目录（或路径缺失的私有目录）：对象已在公共名上，只剩隔离副本；
    // 写独立 residue 记录后可让活动 journal 退役，避免每轮恢复重复同一 Conflict。
    let resolved_parent = q_parent_path
        .map(|path| path.to_path_buf())
        .or_else(|| resolve_dir_path_from_fd(q_fd));
    let Some(parent_path) = resolved_parent else {
        log_cleanup_conflict(
            context,
            "隔离目录路径不可核对，无法写残留记录，保留隔离副本与恢复日志",
        );
        return RestoreOutcome::Conflict;
    };
    if write_quarantine_residue_record(&parent_path, q_name, expected_dev, expected_ino, context) {
        log_cleanup_conflict(
            context,
            "隔离副本无法在本应用私有目录内清理，已写残留记录跟踪（需人工/后续版本清理）",
        );
        return RestoreOutcome::Restored;
    }
    log_cleanup_conflict(context, "隔离副本残留记录写入失败，保留隔离副本与恢复日志");
    RestoreOutcome::Conflict
}

/// 隔离对象 no-replace 恢复（R11-c / R11-d）：优先 `renameat2(RENAME_NOREPLACE)`
/// 原子移回原名（不产生副本，无需清理）；原语不可用时回退 linkat（同 inode
/// 硬链接）：
/// - 私有隔离目录 + 路径可核对：linkat 后必须 `dispose_public_entry_verified`
///   清理隔离副本，`Removed` 才 Restored，否则 Conflict；
/// - 非私有目录（公共下载目录）+ 路径可核对：允许 linkat 放回，核对 dest 身份
///   后写独立 residue 记录跟踪隔离名残留（不按名删除公共目录对象），记录写成功
///   才 Restored；residue 写失败或路径不可核对则 Conflict 保留 journal。
/// 无法无覆盖恢复一律保留隔离对象并返回 Conflict（codex R9 #4）。目标公共名
/// 已是同一对象时按幂等恢复收尾（见 `finish_restored_cleanup`）。
#[allow(clippy::too_many_arguments)]
fn restore_quarantined_entry(
    q_fd: std::os::unix::io::RawFd,
    q_name: &std::ffi::CStr,
    dest_fd: std::os::unix::io::RawFd,
    dest_name: &std::ffi::CStr,
    expected_dev: u64,
    expected_ino: u64,
    context: &str,
    q_parent_path: Option<&std::path::Path>,
) -> RestoreOutcome {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let src_ok =
        unsafe { libc::fstatat(q_fd, q_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0
            && st.st_mode & libc::S_IFMT == libc::S_IFREG
            && st.st_dev as u64 == expected_dev
            && st.st_ino as u64 == expected_ino;
    if !src_ok {
        log_cleanup_conflict(context, "隔离对象身份与记录不符，保留不恢复");
        return RestoreOutcome::Conflict;
    }
    // R11：上一轮可能已 linkat/rename 恢复成功、崩溃在清理副本/写日志前；目标
    // 公共名已是同一对象时按幂等分支收尾（清理结果不完整时返回 Conflict）。
    let mut target_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dest_fd,
            dest_name.as_ptr(),
            &mut target_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
        && target_st.st_dev as u64 == expected_dev
        && target_st.st_ino as u64 == expected_ino
    {
        return finish_restored_cleanup(
            q_fd,
            q_name,
            expected_dev,
            expected_ino,
            context,
            q_parent_path,
        );
    }
    // R11-c：优先原子 renameat2(RENAME_NOREPLACE) 移回原名（无副本、无需清理）；
    // API 26/27 上由 renameat2_noreplace_at 内的 raw syscall 兜底。
    match renameat2_noreplace_at(q_fd, q_name, dest_fd, dest_name) {
        Ok(()) => {
            let mut dst_st: libc::stat = unsafe { std::mem::zeroed() };
            let dst_ok = unsafe {
                libc::fstatat(
                    dest_fd,
                    dest_name.as_ptr(),
                    &mut dst_st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0
                && dst_st.st_mode & libc::S_IFMT == libc::S_IFREG
                && dst_st.st_dev as u64 == expected_dev
                && dst_st.st_ino as u64 == expected_ino;
            if dst_ok {
                return RestoreOutcome::Restored;
            }
            log_cleanup_conflict(context, "无覆盖改名恢复后身份核对失败，保留恢复日志");
            return RestoreOutcome::Conflict;
        }
        Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {
            // R11：目标名已被占用时核对是否已是同一对象：是则幂等收尾，不同
            // 对象才保留冲突。
            let mut existing_st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    dest_fd,
                    dest_name.as_ptr(),
                    &mut existing_st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0
                && existing_st.st_dev as u64 == expected_dev
                && existing_st.st_ino as u64 == expected_ino
            {
                return finish_restored_cleanup(
                    q_fd,
                    q_name,
                    expected_dev,
                    expected_ino,
                    context,
                    q_parent_path,
                );
            }
            log_cleanup_conflict(context, "目标公共名已被其他对象占用，保留冲突不恢复");
            return RestoreOutcome::Conflict;
        }
        Err(error) if renameat2_unavailable(&error) => {}
        Err(error) => {
            log_cleanup_conflict(
                context,
                &format!("无法无覆盖恢复（文件系统/内核不支持或失败）: {error}"),
            );
            return RestoreOutcome::Conflict;
        }
    }
    // renameat2 不可用（含 sdcardfs/FUSE 返回 EINVAL）：私有目录走「linkat 放回
    // + dispose 清理副本」，非私有目录走「linkat 放回 + 写独立 residue 记录」
    // 后退役活动 journal（R11-d）。两者都要求 q_parent_path 可核对（residue 与
    // dispose 都需要路径）；缺失则 fail-closed 返回 Conflict 保留 journal 重试。
    let Some(parent_path) = q_parent_path else {
        log_cleanup_conflict(
            context,
            "renameat2 不可用且隔离目录路径不可核对，无法放回或记录残留，保留恢复日志（需人工/后续版本清理）",
        );
        return RestoreOutcome::Conflict;
    };
    let q_private = dir_is_private_owned(q_fd);
    let link_rc = unsafe { libc::linkat(q_fd, q_name.as_ptr(), dest_fd, dest_name.as_ptr(), 0) };
    if link_rc != 0 {
        let link_error = std::io::Error::last_os_error();
        if link_error.raw_os_error() == Some(libc::EEXIST) {
            let mut existing_st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    dest_fd,
                    dest_name.as_ptr(),
                    &mut existing_st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0
                && existing_st.st_dev as u64 == expected_dev
                && existing_st.st_ino as u64 == expected_ino
            {
                return finish_restored_cleanup(
                    q_fd,
                    q_name,
                    expected_dev,
                    expected_ino,
                    context,
                    q_parent_path,
                );
            }
            log_cleanup_conflict(context, "目标公共名已被其他对象占用，保留冲突不恢复");
            return RestoreOutcome::Conflict;
        }
        log_cleanup_conflict(context, &format!("linkat 无覆盖恢复失败: {link_error}"));
        return RestoreOutcome::Conflict;
    }
    let mut dst_st: libc::stat = unsafe { std::mem::zeroed() };
    let dst_ok = unsafe {
        libc::fstatat(
            dest_fd,
            dest_name.as_ptr(),
            &mut dst_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
        && dst_st.st_mode & libc::S_IFMT == libc::S_IFREG
        && dst_st.st_dev as u64 == expected_dev
        && dst_st.st_ino as u64 == expected_ino;
    if !dst_ok {
        log_cleanup_conflict(context, "恢复后的公共名对象身份不符，未清理隔离副本");
        return RestoreOutcome::Conflict;
    }
    if !q_private {
        // 非私有目录：公共名已恢复为同一对象，隔离名残留硬链接只记录到独立
        // residue 文件（绝不在公共目录按名 unlink/删除——R10 P0 红线）。
        if !write_quarantine_residue_record(
            parent_path,
            q_name,
            expected_dev,
            expected_ino,
            context,
        ) {
            log_cleanup_conflict(context, "已放回但残留记录写入失败，保留恢复日志与隔离副本");
            return RestoreOutcome::Conflict;
        }
        log_cleanup_conflict(
            context,
            "隔离目录不是应用私有目录，已写残留记录跟踪隔离副本（需人工/后续版本清理）",
        );
        return RestoreOutcome::Restored;
    }
    // codex R10 #12：不能丢弃隔离副本清理结果——清理未完成（位移/放回失败）
    // 一律返回 Conflict 让调用方保留恢复日志与隔离对象；仅在私有目录内 dispose。
    let outcome = dispose_public_entry_verified(
        q_fd,
        q_name,
        expected_dev,
        expected_ino,
        context,
        parent_path,
    );
    if outcome != DisposeOutcome::Removed {
        log_cleanup_conflict(context, "恢复后隔离副本清理未完成，保留恢复日志");
        return RestoreOutcome::Conflict;
    }
    RestoreOutcome::Restored
}

/// 候选仍指向本次创建的对象时，只允许原子改名到同目录的隐藏隔离名。
/// 不支持独占改名的卷保持原样并保留日志。返回 true 表示不再需要
/// journal 跟踪（隔离成功 / 路径不存在 / 已被他方对象替换），false 表示暂时无法
/// 核对或隔离（调用方必须保留 journal 供后续重试）。
/// `journal` 携带 (journal 目录, journal 路径, 隔离目录绝对路径)（codex R7 #7）：
/// 移动前先把隔离位置持久进 journal——否则恢复进程只见「原名缺失」而误删日志，
/// 隔离对象从此失联。原子恢复（linkat）不可用时保留可恢复冲突：journal 与隔离
/// 对象都留在盘上，下次恢复继续尝试。
fn quarantine_owned_candidate(
    dest_fd: std::os::unix::io::RawFd,
    stage_dir_fd: std::os::unix::io::RawFd,
    name: &std::ffi::CStr,
    expected_dev: u64,
    expected_ino: u64,
    journal: Option<(&std::path::Path, &std::path::Path, &std::path::Path)>,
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
    // codex R10 #12：每次位移之前必须先有 journal 记录隔离位置；无 journal 则
    // 绝不移动公共对象（fail-safe，调用方保留原 journal 重试）。
    let Some((journal_dir, journal_path, stage_dir_path)) = journal else {
        log_cleanup_conflict("quarantine", "缺少隔离恢复日志，未移动候选");
        return false;
    };
    let failed = std::ffi::CString::new(format!(
        ".rclaw-failed-{}.part",
        rclaw_sync::ids::random_hex::<8>()
    ))
    .expect("固定前缀与十六进制随机名不含 NUL");
    let failed_text = failed.to_string_lossy().into_owned();
    // 移动前持久化隔离位置；状态是 move-intent（尚未核对实际移走的对象身份），
    // 写失败就不动候选（journal 仍记录原名与身份，下次恢复重试）。
    if update_journal_with_quarantine(
        journal_dir,
        journal_path,
        &stage_dir_path.to_string_lossy(),
        &failed_text,
        expected_dev,
        expected_ino,
        "move-intent",
    )
    .is_err()
    {
        return false;
    }
    if renameat2_noreplace_at(dest_fd, name, stage_dir_fd, &failed).is_err() {
        // 移动失败（含冲突/无原语）：回滚 journal 的隔离标记（对象还在原名上）。
        let _ = clear_journal_quarantine(journal_dir, journal_path);
        return false;
    }
    let mut q_stat: libc::stat = unsafe { std::mem::zeroed() };
    let q_stat_ok = unsafe {
        libc::fstatat(
            stage_dir_fd,
            failed.as_ptr(),
            &mut q_stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0;
    let q_ok = q_stat_ok
        && q_stat.st_mode & libc::S_IFMT == libc::S_IFREG
        && q_stat.st_dev as u64 == expected_dev
        && q_stat.st_ino as u64 == expected_ino;
    if q_ok {
        // 隔离对象身份核对通过：持久化 verified-move 并清掉隔离标记，return true
        // 表示本次对象已安全隔离保留、journal 可以退役（由调用方删除）。
        let _ = update_journal_with_quarantine(
            journal_dir,
            journal_path,
            &stage_dir_path.to_string_lossy(),
            &failed_text,
            expected_dev,
            expected_ino,
            "verified-move",
        );
        let _ = clear_journal_quarantine(journal_dir, journal_path);
        return true;
    }
    // 隔离对象不是本次预期的对象（移动瞬间被替换 B）：持久化实际移走对象身份
    // （verified-move），再尝试 no-replace 恢复回原路径；恢复失败保留冲突并
    // 向上返回 false（调用方不得删日志）。
    if q_stat_ok && q_stat.st_mode & libc::S_IFMT == libc::S_IFREG {
        let actual_dev = q_stat.st_dev as u64;
        let actual_ino = q_stat.st_ino as u64;
        let _ = update_journal_with_quarantine(
            journal_dir,
            journal_path,
            &stage_dir_path.to_string_lossy(),
            &failed_text,
            actual_dev,
            actual_ino,
            "verified-move",
        );
        match restore_quarantined_entry(
            stage_dir_fd,
            &failed,
            dest_fd,
            name,
            actual_dev,
            actual_ino,
            "quarantine",
            Some(stage_dir_path),
        ) {
            RestoreOutcome::Restored => {
                let _ = clear_journal_quarantine(journal_dir, journal_path);
                return true;
            }
            RestoreOutcome::Conflict => {
                let _ = mark_journal_quarantine_observed_conflict(
                    journal_dir,
                    journal_path,
                    &stage_dir_path.to_string_lossy(),
                    &failed_text,
                    Some((actual_dev, actual_ino)),
                    Some((actual_dev, actual_ino)),
                );
                log_cleanup_conflict("quarantine", "被移动的替换对象尚未恢复，保留冲突与恢复日志");
                return false;
            }
        }
    }
    let _ = mark_journal_quarantine_observed_conflict(
        journal_dir,
        journal_path,
        &stage_dir_path.to_string_lossy(),
        &failed_text,
        Some((expected_dev, expected_ino)),
        None,
    );
    log_cleanup_conflict("quarantine", "隔离对象无法核对，已保留");
    false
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

fn sync_journal_dir(dir: &std::path::Path) -> Result<(), String> {
    std::fs::File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(|e| format!("同步下载日志目录失败: {e}"))
}

// 先持久替换为无候选身份的终态。即使随后清理失败，恢复也不会接管用户改过的成品。
fn retire_download_journal(dir: &std::path::Path, path: &std::path::Path) -> Result<(), String> {
    if write_json_file_atomic(dir, path, &serde_json::json!({"settled": true})).is_ok() {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    // 空间不足等原因可能妨碍新建终态文件，此时直接持久删除私有日志。
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("下载文件已保留，退役恢复日志失败: {e}")),
    }
    sync_journal_dir(dir)
}

/// 直接写最终候选期间的对象守卫：失败/panic 时若路径仍指向本次创建的 (dev,ino)，
/// 就把它移入同目录隐藏名隔离保留（移动前先把隔离位置持久进 journal，codex
/// R7 #7）；只有确认候选已隔离/不存在/被替换或已成功发布时才删除私有 journal，
/// 隔离失败则保留 journal 供后续恢复重试。
struct FinalCandidateGuard {
    dest_fd: std::os::unix::io::RawFd,
    stage_dir_fd: std::os::unix::io::RawFd,
    name: std::ffi::CString,
    dev: u64,
    ino: u64,
    armed: bool,
    journal_dir: Option<std::path::PathBuf>,
    journal_path: Option<std::path::PathBuf>,
    stage_dir_path: Option<std::path::PathBuf>,
}

impl Drop for FinalCandidateGuard {
    fn drop(&mut self) {
        let settled = if self.armed {
            let journal = match (&self.journal_dir, &self.journal_path, &self.stage_dir_path) {
                (Some(dir), Some(path), Some(stage)) => {
                    Some((dir.as_path(), path.as_path(), stage.as_path()))
                }
                _ => None,
            };
            quarantine_owned_candidate(
                self.dest_fd,
                self.stage_dir_fd,
                &self.name,
                self.dev,
                self.ino,
                journal,
            )
        } else {
            return;
        };
        if settled {
            if let (Some(dir), Some(path)) = (&self.journal_dir, &self.journal_path) {
                let _ = retire_download_journal(dir, path);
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
        sync_journal_dir(journal_dir)
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_result
}

/// 在既有 journal 上补记隔离位置与**被移动对象身份 / 恢复状态**（codex R7 #7，
/// R8 #5 / R9 #5）：`q_dir` = 隔离目录绝对路径、`q_name` = 隔离目录内的对象名、
/// `q_dev`/`q_ino` = 实际被移走的对象身份（与 journal 原候选 `dev`/`ino` 分开
/// 持久化——替换对象 B 被误移时下次恢复才知道隔离名里是 B 而不是 A）、
/// `q_state` = `move-intent`（已记计划、尚未核对实际移走对象）/ `verified-move`
/// （已核对，`q_dev`/`q_ino` 即实际对象）/ `conflict`（恢复失败保留的可恢复
/// 冲突）/ `quarantined`（旧版字段名，恢复侧按 move-intent 同一语义 reconcile）。
/// 必须在移动候选**之前**原子写入——崩溃后恢复才能凭它找到已隔离的对象并区分
/// 归属；move-intent 态恢复时按记录的候选身份（`q_dev`/`q_ino`，缺失时回退到
/// journal 的 `dev`/`ino`）核对实际对象：一致则升级 verified-move；不一致说明
/// 移动瞬间被替换，则把实际身份写入 verified-move 但仅允许走「替换对象」
/// no-replace 放回分支（auth != 候选身份，绝不进入删除路径），候选身份缺失时
/// 保留冲突不恢复（codex R9 #5 + R11 / R11-c fail-closed）。
#[allow(clippy::too_many_arguments)]
fn update_journal_with_quarantine(
    journal_dir: &std::path::Path,
    journal_path: &std::path::Path,
    q_dir: &str,
    q_name: &str,
    q_dev: u64,
    q_ino: u64,
    q_state: &str,
) -> Result<(), String> {
    use std::io::Write as _;
    let mut value: serde_json::Value = serde_json::from_slice(
        &std::fs::read(journal_path).map_err(|e| format!("读取下载恢复日志失败: {e}"))?,
    )
    .map_err(|e| format!("下载恢复日志损坏: {e}"))?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert("q_dir".into(), serde_json::json!(q_dir));
        obj.insert("q_name".into(), serde_json::json!(q_name));
        obj.insert("q_dev".into(), serde_json::json!(q_dev.to_string()));
        obj.insert("q_ino".into(), serde_json::json!(q_ino.to_string()));
        obj.insert("q_state".into(), serde_json::json!(q_state));
    }
    let tmp_path = journal_dir.join(format!(
        ".rclaw-journal-{}.tmp",
        rclaw_sync::ids::random_hex::<8>()
    ));
    let write_result = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("写入下载恢复日志失败: {e}"))?;
        file.write_all(value.to_string().as_bytes())
            .map_err(|e| format!("写入下载恢复日志失败: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("同步下载恢复日志失败: {e}"))?;
        drop(file);
        std::fs::rename(&tmp_path, journal_path)
            .map_err(|e| format!("替换下载恢复日志失败: {e}"))?;
        sync_journal_dir(journal_dir)
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_result
}

/// 记录冲突时区分「授权恢复身份」（`authorized`：先前已验证移走的对象 B）与
/// 「当前观察到的身份」（`observed`：隔离名上被再次替换成的 C）（codex R10 #13）。
/// 只更新观察身份，绝不把未经授权的替换对象写成 q_dev/q_ino；恢复侧只按授权的
/// q_dev/q_ino 放回公共名，观察到身份不符时保留冲突不触碰。
fn mark_journal_quarantine_observed_conflict(
    journal_dir: &std::path::Path,
    journal_path: &std::path::Path,
    q_dir: &str,
    q_name: &str,
    authorized: Option<(u64, u64)>,
    observed: Option<(u64, u64)>,
) -> Result<(), String> {
    let mut value: serde_json::Value = serde_json::from_slice(
        &std::fs::read(journal_path).map_err(|e| format!("读取下载恢复日志失败: {e}"))?,
    )
    .map_err(|e| format!("下载恢复日志损坏: {e}"))?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert("q_dir".into(), serde_json::json!(q_dir));
        obj.insert("q_name".into(), serde_json::json!(q_name));
        if let Some((dev, ino)) = authorized {
            obj.insert("q_dev".into(), serde_json::json!(dev.to_string()));
            obj.insert("q_ino".into(), serde_json::json!(ino.to_string()));
        }
        // 新格式冲突记录总是带 q_obs_dev/q_obs_ino（已知时记观察身份，否则记
        // 授权身份），恢复侧据此区分旧版「把替换对象写成授权身份」的歧义记录。
        let observed = observed.or(authorized);
        if let Some((dev, ino)) = observed {
            obj.insert("q_obs_dev".into(), serde_json::json!(dev.to_string()));
            obj.insert("q_obs_ino".into(), serde_json::json!(ino.to_string()));
        }
        obj.insert("q_state".into(), serde_json::json!("conflict"));
    }
    write_json_file_atomic(journal_dir, journal_path, &value)
}

/// 去掉 journal 里的隔离位置字段（隔离对象已被恢复/确认不再属于我们时）。
fn clear_journal_quarantine(
    journal_dir: &std::path::Path,
    journal_path: &std::path::Path,
) -> Result<(), String> {
    use std::io::Write as _;
    let mut value: serde_json::Value = serde_json::from_slice(
        &std::fs::read(journal_path).map_err(|e| format!("读取下载恢复日志失败: {e}"))?,
    )
    .map_err(|e| format!("下载恢复日志损坏: {e}"))?;
    if let Some(obj) = value.as_object_mut() {
        obj.remove("q_dir");
        obj.remove("q_name");
        obj.remove("q_dev");
        obj.remove("q_ino");
        obj.remove("q_obs_dev");
        obj.remove("q_obs_ino");
        obj.remove("q_state");
    }
    let tmp_path = journal_dir.join(format!(
        ".rclaw-journal-{}.tmp",
        rclaw_sync::ids::random_hex::<8>()
    ));
    let write_result = (|| -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("写入下载恢复日志失败: {e}"))?;
        file.write_all(value.to_string().as_bytes())
            .map_err(|e| format!("写入下载恢复日志失败: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("同步下载恢复日志失败: {e}"))?;
        drop(file);
        std::fs::rename(&tmp_path, journal_path)
            .map_err(|e| format!("替换下载恢复日志失败: {e}"))?;
        sync_journal_dir(journal_dir)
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

fn parse_u64_field(value: &serde_json::Value, key: &str) -> Option<u64> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .and_then(|v| v.parse::<u64>().ok())
}

/// 按路径移除已验证身份的私有清理目录（codex R10 #12 恢复用）。
fn remove_verified_cleanup_dir_by_path(
    cleanup_dir_path: &std::path::Path,
    cleanup_dir_file: &std::fs::File,
) {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    let Some(parent) = cleanup_dir_path.parent() else {
        return;
    };
    let Some(name) = cleanup_dir_path.file_name() else {
        return;
    };
    let Ok(c_parent) = std::ffi::CString::new(parent.as_os_str().as_bytes()) else {
        return;
    };
    let Ok(c_name) = std::ffi::CString::new(name.as_bytes()) else {
        return;
    };
    let raw = unsafe {
        libc::open(
            c_parent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return;
    }
    let parent_file = unsafe { std::fs::File::from_raw_fd(raw) };
    remove_verified_cleanup_dir(parent_file.as_raw_fd(), cleanup_dir_file, &c_name);
}

/// 清理位移日志恢复（codex R10 #12）：日志在移入 `.rclaw-trash-*` 之前写入；
/// 崩溃时若清理目录里的对象仍是预期对象则删除，若是被替换对象则无覆盖放回
/// 原公共名，放不回保留对象与日志。绝不触碰身份/目录私有权核对失败的对象。
fn recover_cleanup_journal(journal_path: &std::path::Path) {
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _};
    let Ok(bytes) = std::fs::read(journal_path) else {
        return;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    let (Some(parent), Some(name), Some(cleanup_dir), Some(cleanup_name), Some(moved_name)) = (
        value.get("parent").and_then(|v| v.as_str()),
        value.get("name").and_then(|v| v.as_str()),
        value.get("cleanup_dir").and_then(|v| v.as_str()),
        value.get("cleanup_name").and_then(|v| v.as_str()),
        value.get("moved_name").and_then(|v| v.as_str()),
    ) else {
        return;
    };
    let single_component = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && !s.contains('/')
            && !s.contains('\\')
            && !s.contains('\0')
    };
    if !single_component(name)
        || !single_component(cleanup_name)
        || !single_component(moved_name)
        || !std::path::Path::new(parent).is_absolute()
    {
        return;
    }
    let (Some(parent_dev), Some(parent_ino), Some(cleanup_dir_dev), Some(cleanup_dir_ino)) = (
        parse_u64_field(&value, "parent_dev"),
        parse_u64_field(&value, "parent_ino"),
        parse_u64_field(&value, "cleanup_dir_dev"),
        parse_u64_field(&value, "cleanup_dir_ino"),
    ) else {
        return;
    };
    let (Ok(c_qdir), Ok(c_parent), Ok(c_moved)) = (
        std::ffi::CString::new(cleanup_dir.as_bytes()),
        std::ffi::CString::new(parent.as_bytes()),
        std::ffi::CString::new(moved_name.as_bytes()),
    ) else {
        return;
    };
    let q_raw = unsafe {
        libc::open(
            c_qdir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if q_raw < 0 {
        return;
    }
    let q_dir_file = unsafe { std::fs::File::from_raw_fd(q_raw) };
    let q_fd = q_dir_file.as_raw_fd();
    let mut q_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(q_fd, &mut q_st) } != 0
        || !dir_is_private_owned(q_fd)
        || q_st.st_dev as u64 != cleanup_dir_dev
        || q_st.st_ino as u64 != cleanup_dir_ino
    {
        return;
    }
    let mut m_st: libc::stat = unsafe { std::mem::zeroed() };
    let stat_rc =
        unsafe { libc::fstatat(q_fd, c_moved.as_ptr(), &mut m_st, libc::AT_SYMLINK_NOFOLLOW) };
    if stat_rc != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOENT) {
            let _ = std::fs::remove_file(journal_path);
            remove_verified_cleanup_dir_by_path(std::path::Path::new(cleanup_dir), &q_dir_file);
        }
        return;
    }
    if m_st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return;
    }
    let actual = (m_st.st_dev as u64, m_st.st_ino as u64);
    let expected = match (
        parse_u64_field(&value, "expected_dev"),
        parse_u64_field(&value, "expected_ino"),
    ) {
        (Some(dev), Some(ino)) => Some((dev, ino)),
        _ => None,
    };
    let state = value.get("state").and_then(|v| v.as_str()).unwrap_or("");
    let recorded_actual = match (
        parse_u64_field(&value, "actual_dev"),
        parse_u64_field(&value, "actual_ino"),
    ) {
        (Some(dev), Some(ino)) => Some((dev, ino)),
        _ => None,
    };
    // R11 / R11-c：日志在位移前写入（state=move-intent，尚未核对实际移走对象）。
    // move-intent 下若隔离名上的对象仍等于预期清理对象 → 走删除路径；不等于
    // 预期说明位移瞬间对象被替换（或记录不符），落到下面「被移动的是替换对象」
    // 的 no-replace 放回路径（只放回/保留，绝不删除）。非 move-intent 时必须与
    // journal 记录的观察身份（actual_*）一致才处理，否则保留冲突不触碰
    // （fail-closed）；缺少观察身份时同样只允许无覆盖放回，绝不放行删除。
    if state != "move-intent" {
        if let Some(recorded) = recorded_actual {
            if recorded != actual {
                log_cleanup_conflict(
                    &format!("{parent}/{name}"),
                    "清理位移恢复：隔离对象与记录的观察身份不符，保留冲突不触碰",
                );
                return;
            }
        }
    }
    if expected == Some(actual) {
        // 预期对象在清理目录里：上次清理尚未 unlink 完成，在已验证私有目录内删除。
        if unsafe { libc::unlinkat(q_fd, c_moved.as_ptr(), 0) } == 0 {
            let _ = std::fs::remove_file(journal_path);
            remove_verified_cleanup_dir_by_path(std::path::Path::new(cleanup_dir), &q_dir_file);
        }
        return;
    }
    // 被移动的是替换对象：无覆盖放回原公共名（失败保留对象与日志）。
    let p_raw = unsafe {
        libc::open(
            c_parent.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if p_raw < 0 {
        return;
    }
    let parent_file = unsafe { std::fs::File::from_raw_fd(p_raw) };
    let mut p_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(parent_file.as_raw_fd(), &mut p_st) } != 0
        || p_st.st_dev as u64 != parent_dev
        || p_st.st_ino as u64 != parent_ino
    {
        log_cleanup_conflict(
            &format!("{parent}/{name}"),
            "清理位移恢复：原公共目录身份已变化，保留对象与恢复日志",
        );
        return;
    }
    let Ok(c_name) = std::ffi::CString::new(name.as_bytes()) else {
        return;
    };
    // 崩溃前可能已通过 linkat 把替换对象放回公共名、尚未清理隔离副本：公共名
    // 已是同一对象时直接删隔离副本并退役日志（不重复恢复/不永久卡冲突）。
    let mut dst_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            parent_file.as_raw_fd(),
            c_name.as_ptr(),
            &mut dst_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
        && dst_st.st_dev as u64 == actual.0
        && dst_st.st_ino as u64 == actual.1
    {
        if unsafe { libc::unlinkat(q_fd, c_moved.as_ptr(), 0) } == 0 {
            let _ = std::fs::remove_file(journal_path);
            remove_verified_cleanup_dir_by_path(std::path::Path::new(cleanup_dir), &q_dir_file);
            log_cleanup_conflict(
                &format!("{parent}/{name}"),
                "清理位移恢复：替换对象已在原公共名，已清理隔离副本",
            );
        }
        return;
    }
    if restore_named_entry_no_replace(q_fd, &c_moved, parent_file.as_raw_fd(), &c_name) {
        let mut again: libc::stat = unsafe { std::mem::zeroed() };
        let same = unsafe {
            libc::fstatat(
                q_fd,
                c_moved.as_ptr(),
                &mut again,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0
            && again.st_dev as u64 == actual.0
            && again.st_ino as u64 == actual.1;
        let duplicate_removed = if same {
            unsafe { libc::unlinkat(q_fd, c_moved.as_ptr(), 0) == 0 }
        } else {
            true
        };
        if duplicate_removed {
            let _ = std::fs::remove_file(journal_path);
            remove_verified_cleanup_dir_by_path(std::path::Path::new(cleanup_dir), &q_dir_file);
            log_cleanup_conflict(
                &format!("{parent}/{name}"),
                "清理位移恢复：替换对象已无覆盖放回原公共名",
            );
        } else {
            log_cleanup_conflict(
                &format!("{parent}/{name}"),
                "清理位移恢复：替换对象已放回原位，但清理目录内副本未能删除，保留恢复日志",
            );
        }
    } else {
        log_cleanup_conflict(
            &format!("{parent}/{name}"),
            "清理位移恢复：无法无覆盖放回替换对象，保留对象与恢复日志",
        );
    }
}

/// 崩溃恢复：扫描应用私有持久目录里的残留 journal；若目标路径仍指向日志记录
/// 的对象（或 planned 阶段且候选是本次刚创建、尚未写入身份记录前的零长度空
/// 文件）且内容明确不匹配，就走**带身份核验的隔离协议**（codex R7 #6）：先把
/// 隔离位置持久进 journal（移动前写入），rename 到隐藏 `.rclaw-stale-*` 后核对
/// 隔离对象身份一致才删 journal；核对不符尝试 no-replace 恢复，恢复失败保留
/// journal 与隔离对象（可恢复冲突）。journal 带 q_dir/q_name（上次隔离）时先
/// 处理隔离对象（codex R7 #7）：优先 renameat2、必要时私有目录 linkat 无覆盖
/// 恢复，恢复成功清隔离标记，恢复失败保留日志等待重试。暂时无法打开/读取/核对
/// 时保留 journal 与候选等待重试；只有确认候选不存在、被外部替换、内容完整或
/// 已确认隔离时才删除 journal。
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
        if file_name.ends_with(".tmp") {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if file_name.starts_with(".rclaw-cleanup-") && file_name.ends_with(".json") {
            recover_cleanup_journal(&path);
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
        if value == serde_json::json!({"settled": true}) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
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
        // ---- 先处理上次恢复留下的隔离对象（codex R7 #7 / R8 #5）----
        let q_dir = value
            .get("q_dir")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let q_name = value
            .get("q_name")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if let (Some(q_dir), Some(q_name)) = (&q_dir, &q_name) {
            if !q_name.is_empty()
                && q_name != "."
                && q_name != ".."
                && !q_name.contains('/')
                && !q_name.contains('\0')
            {
                let (Ok(c_q_dir), Ok(c_q_name)) = (
                    std::ffi::CString::new(q_dir.as_bytes()),
                    std::ffi::CString::new(q_name.as_bytes()),
                ) else {
                    continue;
                };
                let q_raw = unsafe {
                    libc::open(
                        c_q_dir.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if q_raw < 0 {
                    // 隔离目录暂时不可打开：保留 journal，下次再试。
                    continue;
                }
                let q_dir_file = unsafe { std::fs::File::from_raw_fd(q_raw) };
                let q_fd = q_dir_file.as_raw_fd();
                let mut q_st: libc::stat = unsafe { std::mem::zeroed() };
                let q_rc = unsafe {
                    libc::fstatat(
                        q_fd,
                        c_q_name.as_ptr(),
                        &mut q_st,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if q_rc != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::ENOENT) {
                        // 隔离对象已不存在（已被恢复/被他方清理）：清隔离标记，
                        // 继续按原名流程核对。
                        let _ = clear_journal_quarantine(journal_dir, &path);
                    } else {
                        // 暂时无法核对：保留 journal 与隔离记录。
                        continue;
                    }
                } else if q_st.st_mode & libc::S_IFMT != libc::S_IFREG {
                    // 隔离名上是非普通文件：不触碰、不遗忘（保留冲突待人工处理）。
                    log_cleanup_conflict(
                        &format!("{dir}/{name}"),
                        "隔离名不是普通文件，保留冲突未清日志",
                    );
                    continue;
                } else {
                    let actual_dev = q_st.st_dev as u64;
                    let actual_ino = q_st.st_ino as u64;
                    let q_dev = parse_u64_field(&value, "q_dev");
                    let q_ino = parse_u64_field(&value, "q_ino");
                    let q_state = value.get("q_state").and_then(|v| v.as_str()).unwrap_or("");
                    // 状态机（codex R9 #5/#6 + R10 #13 + R11 / R11-c）：move-intent
                    // 表示「已记计划、尚未核对实际移走对象」。恢复侧按 journal 候选
                    // 身份（q_dev/q_ino，缺失时回退到 journal 的 dev/ino）核对实际
                    // 对象：一致则升级 verified-move；不一致说明移动瞬间被替换，同样
                    // 把实际身份写入 verified-move 作为授权恢复身份——因 auth !=
                    // journal 候选身份，is_our_candidate 自然为 false，只会走「替换
                    // 对象」no-replace 放回分支（move-intent 的 reconcile 仅用于放回，
                    // 绝不放行删除）。进入 verified-move 后隔离名若再被替换成 C，只
                    // 记录观察身份并保留冲突，绝不把 C 写成授权身份/放回公共名。
                    let (auth_dev, auth_ino) = if matches!(
                        q_state,
                        "move-intent" | "quarantined" | ""
                    ) {
                        let candidate = match (q_dev, q_ino) {
                            (Some(d), Some(i)) => Some((d, i)),
                            _ => match (dev, ino) {
                                (Some(d), Some(i)) => Some((d, i)),
                                _ => None,
                            },
                        };
                        if candidate.is_none() {
                            // 候选身份缺失/不可解析：无法判断隔离对象归属，保留
                            // 冲突不触碰（fail-closed）。
                            let _ = mark_journal_quarantine_observed_conflict(
                                journal_dir,
                                &path,
                                q_dir,
                                q_name,
                                None,
                                Some((actual_dev, actual_ino)),
                            );
                            log_cleanup_conflict(
                                &format!("{dir}/{name}"),
                                "move-intent 缺少候选身份记录，保留冲突不恢复",
                            );
                            continue;
                        }
                        if update_journal_with_quarantine(
                            journal_dir,
                            &path,
                            q_dir,
                            q_name,
                            actual_dev,
                            actual_ino,
                            "verified-move",
                        )
                        .is_err()
                        {
                            continue;
                        }
                        (actual_dev, actual_ino)
                    } else if q_state == "verified-move" {
                        match (q_dev, q_ino) {
                            (Some(d), Some(i)) => {
                                if actual_dev != d || actual_ino != i {
                                    let _ = mark_journal_quarantine_observed_conflict(
                                        journal_dir,
                                        &path,
                                        q_dir,
                                        q_name,
                                        Some((d, i)),
                                        Some((actual_dev, actual_ino)),
                                    );
                                    log_cleanup_conflict(
                                        &format!("{dir}/{name}"),
                                        "verified-move 后的隔离对象身份变化，保留冲突（不采纳替换对象）",
                                    );
                                    continue;
                                }
                                (d, i)
                            }
                            _ => {
                                let _ = mark_journal_quarantine_observed_conflict(
                                    journal_dir,
                                    &path,
                                    q_dir,
                                    q_name,
                                    None,
                                    Some((actual_dev, actual_ino)),
                                );
                                log_cleanup_conflict(
                                    &format!("{dir}/{name}"),
                                    "verified-move 缺少授权身份记录，保留冲突不恢复",
                                );
                                continue;
                            }
                        }
                    } else {
                        // conflict 或未知状态（codex R10 #13）：必须先有「观察身份」
                        // 记录才能确认当前对象仍是先前授权恢复的那个对象；旧版
                        // （无 q_obs）冲突记录可能已把替换对象 C 写成授权身份，一律
                        // 保留不恢复（fail-safe，不把 C 发布到公共名）。
                        let q_obs = match (
                            parse_u64_field(&value, "q_obs_dev"),
                            parse_u64_field(&value, "q_obs_ino"),
                        ) {
                            (Some(d), Some(i)) => Some((d, i)),
                            _ => None,
                        };
                        let Some(observed) = q_obs else {
                            log_cleanup_conflict(
                                &format!("{dir}/{name}"),
                                "旧版冲突隔离记录缺少观察身份，保留不恢复",
                            );
                            continue;
                        };
                        match (q_dev, q_ino) {
                            (Some(d), Some(i)) => {
                                if actual_dev != d
                                    || actual_ino != i
                                    || (observed.0, observed.1) != (actual_dev, actual_ino)
                                {
                                    let _ = mark_journal_quarantine_observed_conflict(
                                        journal_dir,
                                        &path,
                                        q_dir,
                                        q_name,
                                        Some((d, i)),
                                        Some((actual_dev, actual_ino)),
                                    );
                                    log_cleanup_conflict(
                                        &format!("{dir}/{name}"),
                                        "冲突隔离对象身份变化，保留冲突不触碰",
                                    );
                                    continue;
                                }
                                (d, i)
                            }
                            _ => {
                                let _ = mark_journal_quarantine_observed_conflict(
                                    journal_dir,
                                    &path,
                                    q_dir,
                                    q_name,
                                    None,
                                    Some((actual_dev, actual_ino)),
                                );
                                log_cleanup_conflict(
                                    &format!("{dir}/{name}"),
                                    "冲突隔离对象缺少授权身份记录，保留不触碰",
                                );
                                continue;
                            }
                        }
                    };
                    let is_our_candidate = matches!((dev, ino), (Some(d), Some(i))
                        if auth_dev == d && auth_ino == i);
                    if is_our_candidate {
                        match check_download_candidate_complete(
                            q_fd,
                            &c_q_name,
                            Some(auth_dev),
                            Some(auth_ino),
                            len,
                            &digest,
                        ) {
                            DownloadCandidateCheck::Complete => {
                                // 完整候选：通过 digest 核验后才允许 no-replace 恢复
                                // 回公共名（支持/不支持硬链接的卷都走同一恢复路径）。
                                match restore_quarantined_entry(
                                    q_fd,
                                    &c_q_name,
                                    dest_fd,
                                    &c_name,
                                    auth_dev,
                                    auth_ino,
                                    "recover-complete",
                                    Some(std::path::Path::new(q_dir)),
                                ) {
                                    RestoreOutcome::Restored => {
                                        if let Err(error) =
                                            retire_download_journal(journal_dir, &path)
                                        {
                                            log_cleanup_conflict(&name, &error);
                                        }
                                    }
                                    RestoreOutcome::Conflict => {
                                        let _ = mark_journal_quarantine_observed_conflict(
                                            journal_dir,
                                            &path,
                                            q_dir,
                                            q_name,
                                            Some((auth_dev, auth_ino)),
                                            None,
                                        );
                                        log_cleanup_conflict(
                                            &format!("{dir}/{name}"),
                                            "候选恢复失败，保留冲突与恢复日志",
                                        );
                                    }
                                }
                                continue;
                            }
                            DownloadCandidateCheck::Mismatch => {
                                // 确认是本 journal 的不完整候选且已隔离：日志退役
                                // （隐藏隔离对象保留；不再放回公共名暴露）。
                                let _ = std::fs::remove_file(&path);
                                continue;
                            }
                            DownloadCandidateCheck::Unverifiable => continue,
                        }
                    }
                    // 被移动的是替换对象 B（身份 != journal 候选 A）：尝试
                    // no-replace 放回公共名（硬链接不可用时用 renameat2 恢复）；
                    // 失败保留 unresolved conflict（保留 q 字段与 journal）。
                    match restore_quarantined_entry(
                        q_fd,
                        &c_q_name,
                        dest_fd,
                        &c_name,
                        auth_dev,
                        auth_ino,
                        "recover-replacement",
                        Some(std::path::Path::new(q_dir)),
                    ) {
                        RestoreOutcome::Restored => {
                            if let Err(error) = retire_download_journal(journal_dir, &path) {
                                log_cleanup_conflict(&name, &error);
                            }
                        }
                        RestoreOutcome::Conflict => {
                            let _ = mark_journal_quarantine_observed_conflict(
                                journal_dir,
                                &path,
                                q_dir,
                                q_name,
                                Some((auth_dev, auth_ino)),
                                None,
                            );
                            log_cleanup_conflict(
                                &format!("{dir}/{name}"),
                                "被移动的替换对象尚未恢复，保留冲突与恢复日志",
                            );
                        }
                    }
                    continue;
                }
            } else {
                continue;
            }
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc =
            unsafe { libc::fstatat(dest_fd, c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOENT) {
                // 候选已不存在且无隔离记录：确认候选缺失，可以移除日志。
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
                    if let Err(error) = retire_download_journal(journal_dir, &path) {
                        log_cleanup_conflict(name, &error);
                    }
                }
                DownloadCandidateCheck::Unverifiable => continue,
                DownloadCandidateCheck::Mismatch => {
                    // planned 阶段没有记录候选身份：即使候选是零长度，也不能据此
                    // 认定归属并移动他方文件；保留候选与日志等待后续/人工核对。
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
                if let Err(error) = retire_download_journal(journal_dir, &path) {
                    log_cleanup_conflict(name, &error);
                }
            }
            DownloadCandidateCheck::Unverifiable => {
                // 暂时打不开/读失败：保留日志与候选，下次再核对。
            }
            DownloadCandidateCheck::Mismatch => {
                // 隔离协议三步（codex R7 #6 / R9 #2/#4/#5）：① 移动前把隔离位置
                // 持久进 journal（状态 move-intent，写失败则不动候选，保留日志
                // 重试）；② rename 到隐藏隔离名；③ fstatat 核对隔离对象身份：
                // 一致则写 verified-move 并退役日志（隐藏对象保留）；不一致则把
                // 实际移走对象身份写 verified-move，再走 no-replace 恢复；恢复
                // 失败保留冲突与恢复日志（绝不静默丢弃被移走的替换对象）。
                let stale = std::ffi::CString::new(format!(
                    ".rclaw-stale-{}.part",
                    rclaw_sync::ids::random_hex::<8>()
                ))
                .unwrap_or_else(|_| std::ffi::CString::new(".rclaw-stale.part").expect("static"));
                let stale_text = stale.to_string_lossy().into_owned();
                if update_journal_with_quarantine(
                    journal_dir,
                    &path,
                    dir,
                    &stale_text,
                    dev,
                    ino,
                    "move-intent",
                )
                .is_err()
                {
                    continue;
                }
                if renameat2_noreplace_at(dest_fd, &c_name, dest_fd, &stale).is_err() {
                    // 移动失败（含冲突/无原语）：对象仍在原名上，清掉隔离标记（下轮重试）。
                    let _ = clear_journal_quarantine(journal_dir, &path);
                    continue;
                }
                let mut q_stat: libc::stat = unsafe { std::mem::zeroed() };
                let q_stat_ok = unsafe {
                    libc::fstatat(
                        dest_fd,
                        stale.as_ptr(),
                        &mut q_stat,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                } == 0;
                let quarantined_ours = q_stat_ok
                    && q_stat.st_mode & libc::S_IFMT == libc::S_IFREG
                    && q_stat.st_dev as u64 == dev
                    && q_stat.st_ino as u64 == ino;
                if quarantined_ours {
                    let _ = update_journal_with_quarantine(
                        journal_dir,
                        &path,
                        dir,
                        &stale_text,
                        dev,
                        ino,
                        "verified-move",
                    );
                    // 已确认隔离的是本次候选：日志退役（隔离对象按隐藏名保留）。
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                // 隔离的是另一个对象（移动瞬间被替换）：持久化实际被移动对象身份
                // 与 verified-move，再尝试 no-replace 恢复（硬链接不可用时
                // renameat2）；恢复失败保留 journal + 隔离记录为冲突。
                if q_stat_ok && q_stat.st_mode & libc::S_IFMT == libc::S_IFREG {
                    let actual_dev = q_stat.st_dev as u64;
                    let actual_ino = q_stat.st_ino as u64;
                    let _ = update_journal_with_quarantine(
                        journal_dir,
                        &path,
                        dir,
                        &stale_text,
                        actual_dev,
                        actual_ino,
                        "verified-move",
                    );
                    match restore_quarantined_entry(
                        dest_fd,
                        &stale,
                        dest_fd,
                        &c_name,
                        actual_dev,
                        actual_ino,
                        "recover-quarantine",
                        Some(std::path::Path::new(dir)),
                    ) {
                        RestoreOutcome::Restored => {
                            let _ = clear_journal_quarantine(journal_dir, &path);
                            // 公共名恢复为外部对象：原候选已被替换，日志作废。
                            let _ = std::fs::remove_file(&path);
                        }
                        RestoreOutcome::Conflict => {
                            let _ = mark_journal_quarantine_observed_conflict(
                                journal_dir,
                                &path,
                                dir,
                                &stale_text,
                                Some((actual_dev, actual_ino)),
                                None,
                            );
                            log_cleanup_conflict(
                                &format!("{dir}/{name}"),
                                "替换对象隔离恢复失败，保留冲突与恢复日志",
                            );
                        }
                    }
                } else {
                    let _ = mark_journal_quarantine_observed_conflict(
                        journal_dir,
                        &path,
                        dir,
                        &stale_text,
                        Some((dev, ino)),
                        None,
                    );
                    log_cleanup_conflict(
                        &format!("{dir}/{name}"),
                        "隔离对象无法核对，保留冲突与恢复日志",
                    );
                }
            }
        }
    }
}

/// 旧版 Android（API<29）直接复用已打开的私有缓存句柄，避免共享卷残留整份副本。
/// 用 O_EXCL|O_NOFOLLOW 创建最终候选，写入后核对句柄摘要及目录项身份。
/// 写入前在应用私有目录（filesDir/download-journal）原子写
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
            copied += read as u64;
        }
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
            // 先检查候选名，最终由独占创建保证不覆盖并发写入。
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
                // 隔离前先把隔离位置持久进 journal（codex R7 #7），隔离失败则
                // 保留 journal 供恢复重试。
                let settled = quarantine_owned_candidate(
                    dest_fd.as_raw_fd(),
                    dest_fd.as_raw_fd(),
                    &c_name,
                    out_dev,
                    out_ino,
                    Some((journal_dir.as_path(), journal_path.as_path(), dir)),
                );
                if settled {
                    let _ = std::fs::remove_file(&journal_path);
                }
                return Err("下载目标在创建后发生变化，已取消".to_string());
            }
            let mut candidate_guard = FinalCandidateGuard {
                dest_fd: dest_fd.as_raw_fd(),
                stage_dir_fd: dest_fd.as_raw_fd(),
                name: c_name.clone(),
                dev: out_dev,
                ino: out_ino,
                armed: true,
                journal_dir: Some(journal_dir.clone()),
                journal_path: Some(journal_path.clone()),
                stage_dir_path: Some(dir.to_path_buf()),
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
                input
                    .seek(SeekFrom::Start(0))
                    .map_err(|e| format!("写入下载文件失败: {e}"))?;
                let mut buffer = [0u8; 64 * 1024];
                loop {
                    let read = input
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
            retire_download_journal(&journal_dir, &journal_path)?;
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
/// 新内容。docKey 与 **页面实际采用的代次 gen** 由 Activity 回传（Rust 签发的
/// 文档身份），原生端凭 latest 指针 meta 复核「同篇 / 可写 / 基线一致 / 代次
/// 一致」四件事后才落盘（codex R1 P1-6；代次一致为 codex R7 #8——脏稿拒绝新
/// 代时页面仍停在被采用的旧代，latest 可能已指向内容相同的新代 meta，若按
/// latest 保存就会用新代的身份/基线把 A 的草稿写进 B）——JS 只提交文本与读时
/// 哈希。
///
/// 返回 JSON：成功 `{"ok":true,"sha256":...,"identity":...,"contentId":...,"gen":...,"payload":...,"meta":...}`；
/// 保存落盘但快照发布失败 `{"ok":true,"sha256":...,"identity":...,"snapshotError":...}`
/// （工作区已是最新内容；新安装的对象身份随响应保留并持久化为已采用身份，
/// 后续保存不再拒绝应用自己的上一次保存，codex R7 #52）；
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
    adopted_gen: JString<'_>,
    adopted_identity: JString<'_>,
) -> jstring {
    let outcome = (|| -> Result<serde_json::Value, String> {
        let rel_path = jstring_to_string(&mut env, &rel_path)?;
        let content = jstring_to_string(&mut env, &content)?;
        let expected_sha256 = jstring_to_string(&mut env, &expected_sha256)?;
        let display = jstring_to_string(&mut env, &display)?;
        let theme = jstring_to_string(&mut env, &theme)?;
        let doc_key = jstring_to_string(&mut env, &doc_key)?;
        let adopted_gen = jstring_to_string(&mut env, &adopted_gen)?;
        let adopted_identity_hint = jstring_to_string(&mut env, &adopted_identity)?;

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
        // ③ 身份：meta.docKey 与回传 docKey 一致（缺身份的旧 meta 拒写）；
        // ④ 代次：meta.gen 与页面回传的已采用代次一致（codex R7 #8）——脏稿
        //    拒收新代时页面停在旧代，latest 已指向同内容新代；不校验代次就会
        //    按新代 meta 的文件身份保存旧代草稿，把 B 覆盖掉。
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
        // 页面实际采用的代次 gen 合法性（三元组 hex；防按回传串构造路径）。
        let adopted_gen_trim = adopted_gen.trim();
        if adopted_gen_trim.is_empty()
            || adopted_gen_trim.split('-').count() != 3
            || adopted_gen_trim
                .split('-')
                .any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Err("文档代数无效，请重新打开文档后再保存".into());
        }
        // codex R8 #7：脏稿拒收新代时页面仍停在被采用的旧代，而再次打开同一
        // 未变文件会发布新代（contentId/路径相同）。校验采用代次 meta 的不可变
        // 事实（身份 / 摘要 / 路径 / 可写 / 工作区根）与 latest meta 一致即可
        // 安全推进；事实不同才是真正的新版本，仍拒绝以免旧代草稿写进新对象。
        let payload_dir = home.join("doc_task");
        if payload_dir
            .join(format!("revoked-{doc_key}-{adopted_gen_trim}.json"))
            .is_file()
        {
            return Err("文档代数已更新（存在未采用的新版本），请重新打开文档后再保存".into());
        }
        let adopted_meta_path = payload_dir.join(format!("meta-{doc_key}-{adopted_gen_trim}.json"));
        let adopted_value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&adopted_meta_path)
                .map_err(|_| "文档代数已失效，请重新打开文档后再保存".to_string())?,
        )
        .map_err(|e| format!("采用的文档代数元数据损坏: {e}"))?;
        let meta_str = |value: &serde_json::Value, key: &str| -> Option<String> {
            value.get(key).and_then(|x| x.as_str()).map(str::to_string)
        };
        if adopted_value.get("docKey").and_then(|x| x.as_str()) != Some(doc_key.as_str())
            || adopted_value.get("writable").and_then(|x| x.as_bool()) != Some(true)
            || adopted_value.get("path").and_then(|x| x.as_str()) != Some(rel_path.as_str())
        {
            return Err("采用的文档代数元数据不一致，请重新打开文档后再保存".into());
        }
        let latest_meta_identity = meta_str(&meta_value, "identity").unwrap_or_default();
        let latest_meta_sha = meta_str(&meta_value, "sha256").unwrap_or_default();
        let adopted_meta_identity = meta_str(&adopted_value, "identity").unwrap_or_default();
        let adopted_meta_sha = meta_str(&adopted_value, "sha256").unwrap_or_default();
        let latest_meta_base = meta_str(&meta_value, "base");
        let adopted_meta_base = meta_str(&adopted_value, "base");
        let expected_sha_norm = expected_sha256.trim().to_ascii_lowercase();
        // 快照发布失败后的「已采用身份」回退（codex R7 #52 / R8 #8 / R9 #8）：
        // 先读持久化回退记录，但它必须同时绑定**采用的代次**与**页面基线摘要**
        // （sha256 == expected）；旧代/旧摘要的残留记录一律忽略，不再污染新代。
        // 回退不可用（例如写回退失败）时采用 Activity 随请求带回的已安装身份
        // （由上次保存响应原样传递，不来自 JS 页面）；再否则用 meta 身份。
        let adopted_identity_path = payload_dir.join(format!("adopted-{doc_key}.json"));
        let fallback_identity = std::fs::read_to_string(&adopted_identity_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|value| {
                let gen_matches =
                    value.get("gen").and_then(|x| x.as_str()) == Some(adopted_gen_trim);
                let sha_matches = value
                    .get("sha256")
                    .and_then(|x| x.as_str())
                    .is_some_and(|sha| sha.eq_ignore_ascii_case(&expected_sha_norm));
                if !gen_matches || !sha_matches {
                    return None;
                }
                value
                    .get("identity")
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|identity| !identity.is_empty())
                    .map(str::to_string)
            });
        let activity_identity = adopted_identity_hint.trim();
        let identity_facts_match = !latest_meta_identity.is_empty()
            && !latest_meta_sha.is_empty()
            && !adopted_meta_identity.is_empty()
            && !adopted_meta_sha.is_empty()
            && adopted_meta_identity == latest_meta_identity
            && adopted_meta_sha == latest_meta_sha
            && adopted_meta_base == latest_meta_base;
        if !identity_facts_match {
            // codex R9 #8：保存成功但快照发布失败后，Activity 停在旧代 A 而
            // 身份/digest 已推进到 B；重开 B 发布的新代若与已确认的 fallback
            // 身份+digest 完全匹配，允许推进保存（否则脏稿永久卡死）。
            let acknowledged_identity = fallback_identity
                .as_deref()
                .or_else(|| (!activity_identity.is_empty()).then_some(activity_identity));
            let fallback_matches_latest = acknowledged_identity
                .is_some_and(|identity| identity == latest_meta_identity)
                && !expected_sha_norm.is_empty()
                && latest_meta_sha.eq_ignore_ascii_case(&expected_sha_norm)
                && adopted_meta_identity != latest_meta_identity
                && adopted_meta_base == latest_meta_base;
            if !fallback_matches_latest {
                return Err("文档代数已更新（存在未采用的新版本），请重新打开文档后再保存".into());
            }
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
            rclaw_store::SessionStore::open(rclaw_store::fs::Layout::new(home.join("agent")))
                .map_err(|e| format!("打开文档索引库失败: {e}"))?;
        if latest_meta_identity.is_empty() {
            return Err("任务元数据缺少文件身份，请重新打开文档后再保存".into());
        }
        let meta_identity = latest_meta_identity.as_str();
        let meta_identity_owned = fallback_identity
            .or_else(|| (!activity_identity.is_empty()).then(|| activity_identity.to_string()))
            .unwrap_or_else(|| meta_identity.to_string());
        // codex R9 #7：把采纳 meta 的 chat 身份传入阻塞保存，锁内按会话当前
        // 归属项目重新授权（与 media_doc_write 同一口径）。
        let meta_chat = meta_value
            .get("chatId")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let chat_id_arg = (!meta_chat.trim().is_empty()).then_some(meta_chat.trim());
        let (new_sha256, new_identity) =
            crate::commands::save_workspace_doc_with_lock_blocking_and_index(
                &base,
                &rel_path,
                content.as_bytes(),
                &expected_sha256,
                &meta_identity_owned,
                &session_store,
                &home,
                chat_id_arg,
            )?;

        // 发布新代：docKey 沿用打开时签发的身份（P0-2 修正——不能按 path 重算，
        // 否则带 chatId 打开的文档会发布到另一张任务卡的命名空间）。
        let extension = rel_path
            .rsplit('.')
            .next()
            .unwrap_or("md")
            .to_ascii_lowercase();
        let meta_doc_id = meta_value
            .get("docId")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let meta_blob = meta_value
            .get("blob")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        // codex R9 #48：沿用打开 meta 的来源消息 id，新代发布不得丢失查看记账的
        // message-id 区分依据。
        let meta_msg_id = meta_value
            .get("msgId")
            .and_then(|x| x.as_str())
            .unwrap_or("");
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
            &new_identity,
            meta_doc_id,
            meta_blob,
            meta_chat,
            meta_msg_id,
        ) {
            Ok(published) => published,
            // P1-5：工作区已落盘——不能回滚工作区（那才是真丢稿）。返回 ok+新基线
            // +snapshotError，前端保留新基线并提示旧快照（系统打开读旧载荷）。
            // codex R7 #52 / R8 #8：把新安装对象身份 + 采用的代次 + 新基线摘要
            // 持久化为回退记录；写失败不再静默（附在 snapshotError 里），新身份
            // 仍随响应传回 Activity（后续请求可凭它继续保存）。
            Err(publish_error) => {
                let fallback_error = write_adopted_identity(
                    &home,
                    &doc_key,
                    adopted_gen_trim,
                    &new_identity,
                    &new_sha256,
                )
                .err();
                let mut snapshot_error = format!("保存成功，但任务窗快照刷新失败: {publish_error}");
                if let Some(error) = fallback_error {
                    snapshot_error.push_str(&format!(
                        "（已采用身份持久化失败: {error}；新身份已随响应返回）"
                    ));
                }
                return Ok(serde_json::json!({
                    "ok": true,
                    "sha256": new_sha256,
                    "identity": new_identity,
                    "snapshotError": snapshot_error,
                }));
            }
        };
        // 发布成功：meta 已带新身份，清除可能残留的「已采用身份」记录。
        let _ = std::fs::remove_file(&adopted_identity_path);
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
            "identity": new_identity,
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

/// 原子持久化「已采用身份」（codex R7 #52 / R8 #8）：工作区替换成功而任务窗快照
/// 发布失败时记录本次安装的对象身份，并绑定采用的代次 `gen` 与新基线摘要
/// `sha256`（下次保存按 `gen` + 页面基线摘要核对才采用；发布成功/新代发布清除）。
/// 返回写入结果——调用方不再静默忽略失败。
fn write_adopted_identity(
    home: &std::path::Path,
    doc_key: &str,
    adopted_gen: &str,
    identity: &str,
    sha256: &str,
) -> Result<(), String> {
    use std::io::Write as _;
    let dir = home.join("doc_task");
    let path = dir.join(format!("adopted-{doc_key}.json"));
    let tmp = dir.join(format!(
        "adopted-{doc_key}.{}.tmp",
        rclaw_sync::ids::random_hex::<8>()
    ));
    let body = serde_json::json!({
        "identity": identity,
        "sha256": sha256,
        "gen": adopted_gen,
        "at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
    })
    .to_string();
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入已采用身份失败: {error}"));
    }
    Ok(())
}

/// 单次读取并核对载荷字节（codex R10 #14）：打开句柄 → 校验普通文件 → 有界
/// 读入 → 只对这份已读字节计算 SHA-256 并与 meta 基线比对；不做「先哈希再按
/// 路径重读」两次读取，避免两次读取之间载荷被替换导致字节与摘要/基线不一致。
fn read_verified_payload_bytes(
    payload: &str,
    expected_sha: &str,
) -> Result<Option<Vec<u8>>, String> {
    use sha2::{Digest as _, Sha256};
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let expected = expected_sha.trim().to_ascii_lowercase();
    if expected.is_empty() {
        return Ok(None);
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(payload)
        .map_err(|e| format!("读取载荷失败: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("读取载荷失败: {e}"))?;
    if !meta.is_file() {
        return Ok(None);
    }
    let mut out = Vec::new();
    file.take(64 * 1024 * 1024 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("读取载荷失败: {e}"))?;
    if out.len() > 64 * 1024 * 1024 {
        return Ok(None);
    }
    let digest: [u8; 32] = Sha256::digest(&out).into();
    if digest_hex(&digest) != expected {
        return Ok(None);
    }
    Ok(Some(out))
}

/// 任务窗「系统打开」的可写编辑快照（codex R9 #3）：把采用代次的载荷按内容
/// 摘要核对后复制进**可恢复快照存储**（`<home>/.doc_open/<snapshot_id>/`，与
/// 桌面文档浏览器系统打开同一存储、同一 `.rclaw-open-meta.json` 归属登记），
/// 再经既有 Java 桥（ACTION_EDIT + 读写授权）交给外部编辑器。
///
/// 旧实现在任务窗私有目录建副本并随 `onDestroy` 递归删除——外部编辑器已保存的
/// 改动随任务关闭一起销毁（codex R9 #3）。现在快照登记进可恢复存储后**不再有
/// 任何随 Activity 生命周期的删除路径**：只有桌面侧「检查 → 导回/另存副本/显式
/// 清理」流程才会移除它（documents.rs 同一套令牌核对）。
///
/// 任何一步失败（宿主上下文缺失 / meta 失效 / 摘要不符 / 目录不可建 / 桥不可用）
/// 都返回 false，调用方回退只读打开——绝不落未登记的可写副本。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_openDocEditSnapshotExternal(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    doc_key: JString<'_>,
    adopted_gen: JString<'_>,
) -> jboolean {
    let launched = (|| -> Result<bool, String> {
        let doc_key = jstring_to_string(&mut env, &doc_key)?;
        let adopted_gen = jstring_to_string(&mut env, &adopted_gen)?;
        let doc_key = doc_key.trim();
        let adopted_gen = adopted_gen.trim();
        if doc_key.is_empty()
            || doc_key.chars().any(|c| !c.is_ascii_alphanumeric())
            || adopted_gen.split('-').count() != 3
            || adopted_gen
                .split('-')
                .any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Ok(false);
        }
        let home = apk_home().ok_or_else(|| "宿主上下文未就绪".to_string())?;
        let payload_dir = home.join("doc_task");
        if payload_dir
            .join(format!("revoked-{doc_key}-{adopted_gen}.json"))
            .is_file()
        {
            return Ok(false);
        }
        let meta_path = payload_dir.join(format!("meta-{doc_key}-{adopted_gen}.json"));
        let meta: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&meta_path).map_err(|e| format!("读取任务元数据失败: {e}"))?,
        )
        .map_err(|e| format!("任务元数据损坏: {e}"))?;
        if meta.get("writable").and_then(|x| x.as_bool()) != Some(true) {
            return Ok(false);
        }
        let payload = meta.get("payload").and_then(|x| x.as_str()).unwrap_or("");
        if payload.is_empty() {
            return Ok(false);
        }
        // codex R10 #14：快照字节与摘要必须来自**同一次读取**，基线取这份实际
        // 复制字节的摘要（A），绝不用索引当前版本（可能已被外部更新为 B）——
        // 否则对 A 的外部编辑导回时会拿 B 的版本作基线覆盖 B。
        let meta_sha = meta
            .get("sha256")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let Some(bytes) = read_verified_payload_bytes(payload, &meta_sha)? else {
            return Ok(false);
        };
        let digest = meta_sha;
        let rel_path = meta.get("path").and_then(|x| x.as_str()).unwrap_or("");
        let root_key = meta.get("base").and_then(|x| x.as_str()).unwrap_or("");
        let meta_identity = meta
            .get("identity")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let requested_doc_id = meta
            .get("docId")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        // codex R10 #15：可写快照必须绑定到**已验证的索引记录 ID**——授予外部
        // 编辑前按 meta 的文档身份（root+path+对象身份）解析/复核索引 ID；解析
        // 失败（无记录/身份不符/只有空 docId）一律回退只读，绝不注册无主快照。
        if meta_identity.is_empty() || root_key.is_empty() || rel_path.is_empty() {
            return Ok(false);
        }
        let session =
            rclaw_store::SessionStore::open(rclaw_store::fs::Layout::new(home.join("agent")))
                .map_err(|e| format!("打开文档索引库失败: {e}"))?;
        let docs = session.documents();
        let record = if !requested_doc_id.is_empty() {
            docs.get(&requested_doc_id)
                .map_err(|e| format!("读取文档记录失败: {e}"))?
        } else {
            docs.find_by_path(root_key, rel_path)
                .map_err(|e| format!("读取文档记录失败: {e}"))?
        };
        let Some(record) = record else {
            return Ok(false);
        };
        if record.doc_id.trim().is_empty()
            || record.kind != "file"
            || record.status != "available"
            || record.root_key != root_key
            || record.rel_path != rel_path
            || record.file_identity.trim().is_empty()
            || record.file_identity.trim() != meta_identity
        {
            return Ok(false);
        }
        let doc_id = record.doc_id.clone();
        // 基线 = 实际复制进快照的载荷字节摘要（与 documents.rs 导回侧对 payload
        // 字节与 baseline 的校验对齐）。
        let baseline_version = digest.clone();
        let extension = rel_path
            .rsplit('.')
            .next()
            .unwrap_or("md")
            .to_ascii_lowercase();
        let safe_name = {
            let leaf = rel_path
                .rsplit('/')
                .next()
                .unwrap_or("")
                .rsplit('\\')
                .next()
                .unwrap_or("")
                .replace(['\u{0000}', ':'], "_");
            let trimmed = leaf.trim();
            if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
                format!("document.{extension}")
            } else {
                trimmed.to_string()
            }
        };
        // 可恢复快照存储：<home>/.doc_open/<snapshot_id>/（与桌面同一基地址）。
        let base = {
            let base = home.join(".doc_open");
            std::fs::create_dir_all(&base).map_err(|e| format!("创建快照存储失败: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));
            }
            base.canonicalize()
                .map_err(|e| format!("解析快照存储失败: {e}"))?
        };
        for _ in 0..8 {
            let snapshot_id = format!("task-{}", rclaw_sync::ids::random_hex::<10>());
            let dir = base.join(&snapshot_id);
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    let dir_canon = dir
                        .canonicalize()
                        .map_err(|e| format!("解析快照目录失败: {e}"))?;
                    if !dir_canon.starts_with(&base) {
                        return Ok(false);
                    }
                    let file_name = format!(
                        "edit-{}-{safe_name}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis())
                            .unwrap_or(0)
                    );
                    let dest = dir_canon.join(&file_name);
                    use std::io::Write as _;
                    let mut out = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&dest)
                        .map_err(|e| format!("写入编辑快照失败: {e}"))?;
                    out.write_all(&bytes)
                        .map_err(|e| format!("写入编辑快照失败: {e}"))?;
                    out.sync_all()
                        .map_err(|e| format!("同步编辑快照失败: {e}"))?;
                    drop(out);
                    let meta_json = serde_json::json!({
                        "snapshot_id": snapshot_id,
                        "doc_id": doc_id,
                        "root_key": root_key,
                        "rel_path": rel_path,
                        "name": safe_name,
                        "snapshot_name": file_name,
                        "baseline_version": baseline_version,
                        "original_sha256": digest,
                        "created_at": std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0),
                        "kind": "file",
                    });
                    let meta_file_path = dir_canon.join(".rclaw-open-meta.json");
                    let mut meta_out = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&meta_file_path)
                        .map_err(|e| format!("写入编辑快照归属失败: {e}"))?;
                    meta_out
                        .write_all(meta_json.to_string().as_bytes())
                        .map_err(|e| format!("写入编辑快照归属失败: {e}"))?;
                    meta_out
                        .sync_all()
                        .map_err(|e| format!("同步编辑快照归属失败: {e}"))?;
                    drop(meta_out);
                    // 交给既有 Java 桥（ACTION_EDIT + 读写授权，FileProvider 由
                    // Java 侧解析）。rel 相对 filesDir——home 不在 files 下时
                    // （RCLAW_HOME 重定向）失败并回退只读，绝不给未授权路径。
                    let files_dir = rclaw_android::host_context().map(|c| c.files_dir);
                    let Some(files_dir) = files_dir else {
                        return Ok(false);
                    };
                    let rel = dest
                        .strip_prefix(&files_dir)
                        .map_err(|_| "编辑快照不在应用私有目录内".to_string())?
                        .to_string_lossy()
                        .into_owned();
                    return rclaw_android::open_media_editable_under_files(&rel)
                        .map(|_| true)
                        .map_err(|e| format!("拉起外部编辑器失败: {e}"));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!("创建编辑快照目录失败: {error}")),
            }
        }
        Ok(false)
    })();
    match launched {
        Ok(true) => JNI_TRUE,
        _ => JNI_FALSE,
    }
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
            // 冷启动恢复可能哈希大文件：移出 Activity 主线程，后台线程复用同一把
            // 发布锁；发布进行中则跳过，避免阻塞启动或误判活跃下载。
            let _ = std::thread::Builder::new()
                .name("rclaw-dl-recover".to_string())
                .spawn(move || {
                    if let Ok(_publish_guard) = DOWNLOAD_PUBLISH_LOCK.try_lock() {
                        recover_stale_download_journals(&journal_dir);
                    }
                });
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

/// 普通文件（非链接）的 SHA-256 hex（codex R9 #49：查看记账前对磁盘载荷真实
/// 字节哈希复核，不再只查载荷存在）。
fn hash_regular_file_sha256(path: &str) -> Result<String, String> {
    use sha2::{Digest as _, Sha256};
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).map_err(|e| format!("读取载荷失败: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("读取载荷失败: {e}"))?;
    if !meta.is_file() {
        return Err("载荷不是普通文件".to_string());
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("读取载荷失败: {e}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(digest_hex(&digest))
}

/// sync_ref 记录 sync_path 里的来源消息行 id（`sid\u{1f}message_id\u{1f}path`
/// 编码，codex R9 #48：查看记账的 message-id 区分用；与 documents.rs 侧同构）。
fn sync_ref_record_message_id(record: &rclaw_store::document::DocumentRecord) -> Option<i64> {
    let sync_path = record.sync_path.as_deref()?;
    let mut fields = sync_path.splitn(3, '\u{1f}');
    let (_sid, message_id, path) = (fields.next()?, fields.next()?, fields.next()?);
    if path.is_empty() {
        return None;
    }
    message_id.parse::<i64>().ok()
}

/// 文档任务窗查看确认（codex R7 #46）：页面完成展示 / 系统最近任务重激活后，
/// Activity 在**页面成功渲染出内容**后携带实际采用的代次与**渲染内容摘要**回报
/// 一次查看（codex R7 #46 / R8 #40 / R9 #49）：原生端只在对应 meta（gen 独占
/// 文件名）真实存在、元数据自洽、**磁盘载荷字节哈希 = meta 基线摘要 = 页面回传
/// 摘要（非空）**，且能绑定到**精确文档记录身份**时才记一次查看：
/// - 工作区文件：索引记录的文件对象身份必须与采用 meta 的 identity 一致
///   （同路径替换/重扫前换对象不得把旧任务计到新记录上）；
/// - 同步附件引用：按 blob + 来源会话 + **完整存储路径**（优先 meta.docId）绑定
///   到 sync_ref 记录，绝不退回按路径/basename 匹配同名的本地工作区文件。
/// - codex R9 #48：meta 携带的来源消息 id（msgId）存在时，候选记录的来源消息
///   必须与之一致；任何已提供标识字段不一致一律不记，绝不回退唯一候选。
/// 启动拉起本身不计数；绑定不上/歧义/摘要不符一律返回 false（不误记）。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_reportDocTaskViewed(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    doc_key: JString<'_>,
    adopted_gen: JString<'_>,
    rendered_sha256: JString<'_>,
) -> jboolean {
    let outcome = (|| -> Result<bool, String> {
        let doc_key = jstring_to_string(&mut env, &doc_key)?;
        let adopted_gen = jstring_to_string(&mut env, &adopted_gen)?;
        let rendered_sha = jstring_to_string(&mut env, &rendered_sha256)?;
        let doc_key = doc_key.trim();
        let adopted_gen = adopted_gen.trim();
        // codex R9 #49：渲染摘要必须是非空 64 位 hex——空摘要/格式不对一律不记账
        //（decode 失败的页面拿不出已渲染字节的哈希，Kotlin 侧也已拒空）。
        let rendered_norm = rendered_sha.trim().to_ascii_lowercase();
        if doc_key.is_empty() || adopted_gen.is_empty() {
            return Ok(false);
        }
        if rendered_norm.len() != 64 || !rendered_norm.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(false);
        }
        // 标识合法性：doc_key/gen 都是 Rust 产出的 hex/十六进制三元组，不允许
        // 路径分隔符（防按回传串构造出越界 meta 文件名）。
        if doc_key.chars().any(|c| !c.is_ascii_alphanumeric())
            || adopted_gen.split('-').count() != 3
            || adopted_gen
                .split('-')
                .any(|part| part.is_empty() || !part.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Ok(false);
        }
        let home = apk_home().ok_or_else(|| "宿主上下文未就绪".to_string())?;
        let payload_dir = home.join("doc_task");
        if payload_dir
            .join(format!("revoked-{doc_key}-{adopted_gen}.json"))
            .is_file()
        {
            return Ok(false);
        }
        let meta_path = payload_dir.join(format!("meta-{doc_key}-{adopted_gen}.json"));
        let value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&meta_path).map_err(|e| format!("读取任务元数据失败: {e}"))?,
        )
        .map_err(|e| format!("任务元数据损坏: {e}"))?;
        // 采用代次必须真实对应本 meta（文件名 + JSON 内 gen/docKey 一致）且载荷
        // 是非链接普通文件。
        if value.get("docKey").and_then(|x| x.as_str()) != Some(doc_key)
            || value.get("gen").and_then(|x| x.as_str()) != Some(adopted_gen)
        {
            return Ok(false);
        }
        let payload = value.get("payload").and_then(|x| x.as_str()).unwrap_or("");
        let payload_ok = !payload.is_empty()
            && std::fs::symlink_metadata(payload)
                .map(|meta| meta.is_file() && !meta.file_type().is_symlink())
                .unwrap_or(false);
        if !payload_ok {
            return Ok(false);
        }
        // codex R9 #49：meta 基线摘要非空且与页面回传的渲染摘要一致，再对**磁盘
        // 载荷真实字节**哈希复核（不再只查载荷存在）——三者一致才允许记账。
        let meta_sha = value
            .get("sha256")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if meta_sha.is_empty() || meta_sha != rendered_norm {
            return Ok(false);
        }
        let payload_digest = hash_regular_file_sha256(payload)?;
        if payload_digest != rendered_norm {
            return Ok(false);
        }
        let base = value.get("base").and_then(|x| x.as_str()).unwrap_or("");
        let rel = value.get("path").and_then(|x| x.as_str()).unwrap_or("");
        let blob = value.get("blob").and_then(|x| x.as_str()).unwrap_or("");
        let chat_id = value
            .get("chatId")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim();
        let doc_id_hint = value
            .get("docId")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim();
        let identity = value
            .get("identity")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim();
        // codex R9 #48：meta 携带的来源消息 id（打开时从索引来源解析并持久化）。
        // R11：严格区分「未提供」与「格式非法」——缺失/null/空串是合法缺省，
        // 其余非法值（非字符串、解析失败、<=0）一律 fail-closed 不记查看，
        // 不能退化成 None 变成通配接受任意来源记录。
        let msg_id: Option<i64> = match value.get("msgId") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    match trimmed.parse::<i64>() {
                        Ok(id) if id > 0 => Some(id),
                        _ => return Ok(false),
                    }
                }
            }
            Some(_) => return Ok(false),
        };
        let session =
            rclaw_store::SessionStore::open(rclaw_store::fs::Layout::new(home.join("agent")))
                .map_err(|e| format!("打开文档索引库失败: {e}"))?;
        let docs = session.documents();
        let record: Option<rclaw_store::document::DocumentRecord> = if !blob.trim().is_empty() {
            // 同步附件引用：精确匹配 sync_ref（blob + 来源会话 + **完整存储路径**，
            // codex R9 #48：basename 相等不算 exact 路径匹配）；优先 meta.docId
            //（打开时解析出的精确记录），绝不匹配同名工作区文件；meta 带来源
            // 消息 id 时还要对上同一消息（记录 sync_path 内嵌的消息行 id）。
            let path_norm = rel.replace('\\', "/");
            let path_norm = path_norm.trim_start_matches('/');
            let matches_sync_path = |record: &rclaw_store::document::DocumentRecord| -> bool {
                let tail = record
                    .sync_path
                    .as_deref()
                    .and_then(|sync_path| sync_path.rsplit('\u{1f}').next())
                    .unwrap_or("")
                    .replace('\\', "/");
                let tail = tail.trim_start_matches('/');
                !path_norm.is_empty() && tail == path_norm
            };
            let message_matches = |record: &rclaw_store::document::DocumentRecord| -> bool {
                match msg_id {
                    None => true,
                    Some(expected) => sync_ref_record_message_id(record) == Some(expected),
                }
            };
            if !doc_id_hint.is_empty() {
                match docs.get(doc_id_hint).map_err(|e| e.to_string())? {
                    Some(record)
                        if record.kind == "sync_ref"
                            && record.status == "available"
                            && record.sync_blob.as_deref() == Some(blob.trim())
                            && (chat_id.is_empty()
                                || record.sync_chat.as_deref() == Some(chat_id))
                            && matches_sync_path(&record)
                            && message_matches(&record) =>
                    {
                        Some(record)
                    }
                    _ => None,
                }
            } else {
                let records = docs.list_records(true, true).map_err(|e| e.to_string())?;
                let matched: Vec<rclaw_store::document::DocumentRecord> = records
                    .into_iter()
                    .filter(|record| {
                        record.kind == "sync_ref"
                            && record.status == "available"
                            && record.sync_blob.as_deref() == Some(blob.trim())
                            && (chat_id.is_empty() || record.sync_chat.as_deref() == Some(chat_id))
                            && matches_sync_path(record)
                            && message_matches(record)
                    })
                    .collect();
                if matched.len() == 1 {
                    matched.into_iter().next()
                } else {
                    None
                }
            }
        } else {
            // 工作区文件：必须绑定活动索引记录且**对象身份**与采用 meta 一致。
            if base.is_empty() || rel.is_empty() || identity.is_empty() {
                return Ok(false);
            }
            let record = if !doc_id_hint.is_empty() {
                docs.get(doc_id_hint).map_err(|e| e.to_string())?
            } else {
                docs.find_by_path(base, rel).map_err(|e| e.to_string())?
            };
            let Some(record) = record.filter(|record| {
                record.kind == "file"
                    && record.status == "available"
                    && record.root_key == base
                    && record.rel_path == rel
                    && !record.file_identity.is_empty()
                    && record.file_identity == identity
            }) else {
                return Ok(false);
            };
            // codex R9 #48：meta 带来源消息 id 时，记录的会话来源必须对上同一
            // 消息（同会话同路径另一条消息的记录不得入选）。
            if let Some(expected) = msg_id {
                let origins = docs
                    .list_origins(&record.doc_id)
                    .map_err(|e| e.to_string())?;
                let hit = origins.iter().any(|origin| {
                    origin.origin_type == "conversation"
                        && (chat_id.is_empty() || origin.chat_id == chat_id)
                        && origin.message_id == Some(expected)
                });
                if !hit {
                    return Ok(false);
                }
            }
            Some(record)
        };
        let Some(record) = record else {
            return Ok(false);
        };
        docs.record_view(
            &record.doc_id,
            &format!("task-{}", rclaw_sync::ids::random_hex::<10>()),
            chrono::Utc::now().timestamp_millis(),
        )
        .map_err(|e| e.to_string())
    })();
    match outcome {
        Ok(true) => JNI_TRUE,
        _ => JNI_FALSE,
    }
}
