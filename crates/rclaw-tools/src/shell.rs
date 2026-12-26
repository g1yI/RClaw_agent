//! 命令执行工具：在 agent 存储目录内运行 shell 命令。
//!
//! 安全约束：
//! - 工作目录必须落在 agent 存储根目录内；
//! - 命令有长度、超时和输出大小上限；
//! - stdout/stderr 分别截断，避免把无限输出灌进上下文。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command as TokioCommand;
use tokio::time::timeout;

use crate::files::helpers::{join_project_path, join_workspace_path};
use crate::shell_jobs::{spawn_background_job, ShellJobTable};
use crate::{truncate::HeadTailBuffer, Tool, ToolResult};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
// Long-running skills may perform several bounded network retries. Callers
// still have to opt in explicitly; the default remains 30 seconds.
const MAX_TIMEOUT_MS: u64 = 1_500_000;
const MAX_COMMAND_BYTES: usize = 8192;
const MAX_STREAM_BYTES: usize = 64 * 1024;
/// 后台任务输出目录（相对 agent 存储根）。
pub(crate) const JOBS_DIR_NAME: &str = ".shell-jobs";

pub struct Shell {
    base: PathBuf,
    jobs: ShellJobTable,
}

impl Shell {
    pub fn new(base: PathBuf) -> Self {
        Shell {
            base,
            jobs: ShellJobTable::new(),
        }
    }

    /// 与一个 [`ShellPoll`] 共享后台任务表（`ToolRegistry::with_defaults` 用）。
    pub fn with_job_table(base: PathBuf, jobs: ShellJobTable) -> Self {
        Shell { base, jobs }
    }

    /// 后台任务表的共享句柄（嵌入方/测试用它把 [`crate::ShellPoll`] 接到同一张表）。
    pub fn job_table(&self) -> ShellJobTable {
        self.jobs.clone()
    }

    fn jobs_dir(&self) -> PathBuf {
        self.base.join(JOBS_DIR_NAME)
    }
}

#[async_trait]
impl Tool for Shell {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Execute an ordinary project or system shell command. 已读取的 Skill 包脚本必须改用 Manifest 动态专用工具，不得在 shell 中手写其脚本路径或参数。cwd outside agent storage requires unrestricted access."
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to run. Keep it short and explicit."
                },
                "cwd": {
                    "type": "string",
                    "description": format!("Working directory: absolute, or relative to {}/ (outside it requires unrestricted access). Defaults to the agent storage root.", base_str(&self.base))
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_TIMEOUT_MS,
                    "description": format!("Timeout in milliseconds. Default {DEFAULT_TIMEOUT_MS}, max {MAX_TIMEOUT_MS}. Ignored when background=true.")
                },
                "background": {
                    "type": "boolean",
                    "description": "Run detached in background: returns a job_id immediately (timeout_ms is ignored). Poll output and exit status with shell_poll."
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, input: Value) -> ToolResult {
        let command = match get_str(&input, "command") {
            Some(s) if !s.trim().is_empty() => s,
            _ => return ToolResult::err("缺少非空 'command' 字段"),
        };
        if command.len() > MAX_COMMAND_BYTES {
            return ToolResult::err(format!(
                "command 过长（{} 字节 > 上限 {MAX_COMMAND_BYTES}）",
                command.len()
            ));
        }

        let timeout_ms = match parse_timeout_ms(&input) {
            Ok(ms) => ms,
            Err(e) => return e,
        };

        let cwd = match resolve_cwd(&self.base, get_str(&input, "cwd")).await {
            Ok(p) => p,
            Err(e) => return e,
        };

        // 从 scrub 到 spawn 持有 env 读锁，与宿主注入凭据的写锁互斥。
        let spawn_guard = crate::env_guard::spawn_read_guard();
        let mut cmd = shell_command(command);
        cmd.current_dir(&cwd);
        apply_runtime_env(&mut cmd, &input);

        // T1 后台命令：立即返回 job_id，进程脱离等待、stdout+stderr 合并落盘；
        // 轮询走 shell_poll(job_id)。timeout_ms 不适用于后台任务。
        if get_bool(&input, "background") {
            return match spawn_background_job(
                &self.jobs,
                &self.jobs_dir(),
                command.to_string(),
                cmd,
            ) {
                Ok(spawn) => {
                    // 头部字段必须单行：多行命令/含换行路径不能伪造额外的
                    // status:/job_id: 头部行（换行转义为字面 \n/\r）。
                    let command_label = command.replace('\r', "\\r").replace('\n', "\\n");
                    let cwd_label = cwd
                        .to_string_lossy()
                        .replace('\\', "/")
                        .replace('\r', "\\r")
                        .replace('\n', "\\n");
                    let output_label = spawn
                        .output_path
                        .to_string_lossy()
                        .replace('\\', "/")
                        .replace('\r', "\\r")
                        .replace('\n', "\\n");
                    let job_id = spawn.job_id.clone();
                    let mut result = ToolResult::ok(format!(
                        "status: started\ncommand: {command_label}\ncwd: {cwd_label}\njob_id: {}\noutput file: {output_label}\n\n\
                         后台任务已启动（stdout+stderr 合并落盘）。用 shell_poll(job_id=\"{}\") \
                         查看输出头尾与最终退出码；终态轮询会自动移出进程表。",
                        spawn.job_id,
                        spawn.job_id
                    ));
                    // 结构化生命周期元数据：调用方在脱敏/spill 之前消费，不依赖
                    // 可能被长输出截断或 spill 前导破坏的文本头部。
                    result.metadata = Some(serde_json::json!({
                        "pending_work": {
                            "namespace": "shell",
                            "tool": "shell",
                            "existing_only": false,
                            "payload": {
                                "status": "started",
                                "job_id": job_id,
                            },
                        }
                    }));
                    result
                }
                Err(e) => ToolResult::err(e),
            };
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // 让包装 shell 自成进程组：超时 / 取消时按组 SIGKILL 才能连带 python、node
            // 等真正干活的孙进程一起终止（见 ForegroundChild）。
            cmd.as_std_mut().process_group(0);
        }

        let spawn_result = cmd.spawn();
        // spawn 已返回：立即放锁，后续 await 不持有 !Send 的 guard。
        drop(spawn_guard);
        let child = match spawn_result {
            Ok(child) => child,
            Err(e) => {
                return ToolResult::err(format!("命令启动失败: {e}"));
            }
        };
        let mut guard = ForegroundChild {
            child,
            readers: Vec::new(),
            finished: false,
        };

        let stdout = guard.child.stdout.take();
        let stderr = guard.child.stderr.take();
        let stdout_task = tokio::spawn(async move {
            match stdout {
                Some(out) => read_limited(out, MAX_STREAM_BYTES).await,
                None => Ok((String::new(), 0, false)),
            }
        });
        let stderr_task = tokio::spawn(async move {
            match stderr {
                Some(err) => read_limited(err, MAX_STREAM_BYTES).await,
                None => Ok((String::new(), 0, false)),
            }
        });
        guard.readers = vec![stdout_task.abort_handle(), stderr_task.abort_handle()];

        let mut timed_out = false;
        let status = match timeout(Duration::from_millis(timeout_ms), guard.child.wait()).await {
            Ok(Ok(status)) => Some(status),
            Ok(Err(e)) => {
                return ToolResult::err(format!("等待命令结束失败: {e}"));
            }
            Err(_) => {
                timed_out = true;
                guard.kill_tree().await;
                None
            }
        };
        // 包装进程已退出 / 已被整树终止：之后不再触发兜底（正常退出后仍存活的派生后台进程
        // 属用户意图，交给 join_reader 的宽限逻辑处理而不杀）。
        guard.finished = true;

        let (stdout, stdout_total, stdout_truncated) = join_reader(stdout_task).await;
        let (stderr, stderr_total, stderr_truncated) = join_reader(stderr_task).await;
        let content = render_result(ShellRenderResult {
            command,
            cwd: &cwd,
            exit_code: status.map(|s| s.code()),
            timed_out,
            stdout: &stdout,
            stdout_total,
            stdout_truncated,
            stderr: &stderr,
            stderr_total,
            stderr_truncated,
        });

        if timed_out || status.is_some_and(|s| !s.success()) {
            ToolResult::err(content)
        } else {
            ToolResult::ok(content)
        }
    }
}

fn get_str<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(|v| v.as_str())
}

fn get_bool(input: &Value, key: &str) -> bool {
    input.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

/// 子进程运行时环境：RCLAW_SOURCE_CHANNEL 透传。
///
/// 所有外部 channel 共用媒体沙箱，但 marker 前缀不同；来源必须来自本轮
/// 运行时保留字段。先清除进程级旧值，避免并发/后续 turn 把文件回执给错误 channel；
/// 有界 ASCII 校验与 marker/能力变量语法保持一致，避免把任意文本带入子进程环境。
/// 前台与后台两条路径共用。
fn apply_runtime_env(cmd: &mut TokioCommand, input: &Value) {
    cmd.env_remove("RCLAW_SOURCE_CHANNEL");
    if let Some(source_channel) = get_str(input, "_rclaw_source_channel")
        .map(str::trim)
        .filter(|value| {
            let mut bytes = value.bytes();
            !value.is_empty()
                && value.len() <= 64
                && bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
    {
        cmd.env("RCLAW_SOURCE_CHANNEL", source_channel);
    }
}

fn parse_timeout_ms(input: &Value) -> Result<u64, ToolResult> {
    let Some(v) = input.get("timeout_ms") else {
        return Ok(DEFAULT_TIMEOUT_MS);
    };
    let Some(ms) = v.as_u64() else {
        return Err(ToolResult::err("timeout_ms 必须是正整数"));
    };
    if ms == 0 || ms > MAX_TIMEOUT_MS {
        return Err(ToolResult::err(format!(
            "timeout_ms 必须在 1..={MAX_TIMEOUT_MS} 之间"
        )));
    }
    Ok(ms)
}

/// 解析 `cwd`：缺省为 agent 根；相对拼写相对 agent 根（与文件工具同一规则，见
/// [`join_workspace_path`]——否则会相对【进程】的当前目录解析，随 cd 漂移：`cwd:"memory"`
/// 要么指到进程目录下的同名目录、要么以一个裸相对串去弹窗）。
async fn resolve_cwd(base: &Path, cwd: Option<&str>) -> Result<PathBuf, ToolResult> {
    // 轮级工作目录三态（codex r1 P0-02）：Unavailable fail-closed——命令执行前即拒绝，
    // 不静默回落存储根跑命令。Project 态默认 cwd = 项目工作目录（docs v3 §4.2）；
    // 显式入参仍优先；相对 cwd 在 Project 态按项目目录拼（P1-04：不走根名前缀旧语法）。
    match crate::access::current_turn_workspace() {
        crate::access::TurnWorkspace::Unavailable(reason) => {
            return Err(ToolResult::err(format!(
                "项目工作目录不可用（{reason}）：本轮不回落到存储目录，命令执行已停止；\
                 请在设置›项目管理修正该项目的目录后重试"
            )));
        }
        crate::access::TurnWorkspace::Storage => {}
        crate::access::TurnWorkspace::Project(_) => {}
    }
    let fallback_cwd =
        crate::access::current_turn_cwd().map(|value| value.to_string_lossy().into_owned());
    let cwd = cwd.or(fallback_cwd.as_deref());
    // 解析基准（docs v3 §4.2）：Project 态相对 cwd 相对项目工作目录；显式绝对
    // 路径保持原义。join 的基准基座 = cwd（无 cwd 入参时即 base，行为不变）。
    let join_base = crate::access::current_turn_cwd().unwrap_or_else(|| base.to_path_buf());
    let path = match cwd {
        Some(s) if !s.trim().is_empty() => match crate::access::current_turn_cwd() {
            Some(project_cwd) => join_project_path(&project_cwd, s)?,
            None => join_workspace_path(&join_base, s)?,
        },
        _ => join_base.clone(),
    };
    // Unrestricted（max 权限）直放任意目录；工作区内直放；工作区外在宿主注册了
    // 确认钩子时（桌面版）弹窗询问用户，允许才放行——见 [`ensure_path_allowed`]。
    // （Project 态双基座授权在 ensure_path_allowed 内部处理。）
    crate::access::ensure_path_allowed(
        base,
        &path,
        crate::access::PathOp::ShellCwd,
        &format!("cwd 必须位于 {}/ 之下且不能包含 '..'", base_str(base)),
    )
    .await?;
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_dir() => Ok(path),
        Ok(_) => Err(ToolResult::err("cwd 不是目录")),
        Err(e) => Err(ToolResult::err(format!("cwd 不可访问: {e}"))),
    }
}

fn base_str(base: &Path) -> String {
    base.to_string_lossy().replace('\\', "/")
}

#[cfg(windows)]
fn shell_command(command: &str) -> TokioCommand {
    use std::os::windows::process::CommandExt;

    let mut cmd = TokioCommand::new("cmd");
    cmd.arg("/D").arg("/S").arg("/C");
    // std::process::Command 的常规 arg 转义遵循 CommandLineToArgvW，而 cmd.exe
    // 使用自己的引号规则。直接 `.arg(command)` 会把含双引号的整条命令再次转义，
    // 使 Python 等子进程收到字面量 `"`，例如把 `"reports/中文 文件.md"`
    // 当成文件名的一部分。/S /C 配合 raw_arg 的一对外层引号交给 cmd 自己解析。
    cmd.as_std_mut().raw_arg(format!("\"{command}\""));
    cmd
        // `read_limited` 按 UTF-8 解码工具输出；Windows Python 默认常用 GBK，
        // 中文或 emoji 既可能乱码，也可能在写 stdout 时直接抛 UnicodeEncodeError。
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUTF8", "1");
    // GUI 宿主没有控制台：本次直接创建的 `cmd.exe` 会新分配可见窗口。
    // CREATE_NO_WINDOW 只作用于本次 CreateProcess，不是可继承属性——`cmd` 再启动的
    // python/node 等 console 子孙进程仍可能新建窗口（完整进程树隐藏需要隐藏 console，
    // 属已知边界）。CLI 自带控制台时不加，保留 Ctrl+C 语义。
    if let Some(flags) = crate::no_window_creation_flags(crate::has_attached_console()) {
        cmd.creation_flags(flags);
    }
    // 宿主注入的敏感环境变量（如 gbrain 凭据）不对任意 shell 命令开放。
    crate::env_guard::scrub_tokio_command(&mut cmd);
    cmd
}

#[cfg(not(windows))]
fn shell_command(command: &str) -> TokioCommand {
    // APK 宿主（进程环境带 RCLAW_ANDROID=1，与 rclaw_runtime::HostKind 同约定）
    // 没有 login 环境：toybox sh 固定在 /system/bin，PATH 视 ROM 可能缺系统路径
    // ——绝对路径启动并兜底补 PATH，保证脚本内 tar/unzip 等可解析；且不用 -l
    // （避免 source 系统rc的噪音）。Termux 与桌面维持 `sh -lc` 原语义。
    let apk_host = std::env::var("RCLAW_ANDROID").is_ok_and(|value| value.trim() == "1");
    let mut cmd = if apk_host {
        let mut cmd = TokioCommand::new("/system/bin/sh");
        cmd.arg("-c");
        let needs_path = match std::env::var_os("PATH") {
            Some(path) => !path
                .to_string_lossy()
                .split(':')
                .any(|entry| entry == "/system/bin"),
            None => true,
        };
        if needs_path {
            let fallback: &str = "/system/bin:/system/xbin:/vendor/bin:/product/bin";
            let path = match std::env::var_os("PATH") {
                Some(existing) => {
                    let mut joined = std::ffi::OsString::from("/system/bin:");
                    joined.push(&existing);
                    joined
                }
                None => std::ffi::OsString::from(fallback),
            };
            cmd.env("PATH", path);
        }
        cmd
    } else {
        let mut cmd = TokioCommand::new("sh");
        cmd.arg("-lc");
        cmd
    };
    // 宿主注入的敏感环境变量（如 gbrain 凭据）不对任意 shell 命令开放。
    crate::env_guard::scrub_tokio_command(&mut cmd);
    cmd.arg(command);
    cmd
}

/// 前台命令的进程树兜底。`kill_on_drop` / `child.kill()` 只能杀到 `cmd.exe` / `sh` 这一层
/// 包装进程：超时或工具 future 被取消（turn 取消、运行时关停）后，真正干活的孙进程
/// （python、node、编译器……）会继续跑完，长期占住 CPU / 内存，两个输出读取任务也因管道
/// 不 EOF 而一直挂着。未正常收尾（`finished == false`）即整树终止并中止读取任务。
struct ForegroundChild {
    child: tokio::process::Child,
    readers: Vec<tokio::task::AbortHandle>,
    finished: bool,
}

impl ForegroundChild {
    /// 超时路径：先整树终止（Windows 的 taskkill 需在包装进程仍存活时遍历），再回收包装进程。
    async fn kill_tree(&mut self) {
        if let Some(pid) = self.child.id() {
            let _ = timeout(
                Duration::from_secs(5),
                tokio::task::spawn_blocking(move || kill_process_tree(pid)),
            )
            .await;
        }
        let _ = self.child.kill().await;
    }
}

impl Drop for ForegroundChild {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Some(pid) = self.child.id() {
            kill_process_tree(pid);
        }
        for reader in &self.readers {
            reader.abort();
        }
    }
}

/// 整树终止：Windows 用 `taskkill /T`（按父子关系遍历，故须在包装进程仍存活时调用）；
/// Unix 对进程组发 SIGKILL（前台命令 spawn 时已 `process_group(0)` 自成一组）。
fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(unix)]
    {
        // SAFETY：仅向自己 spawn 且尚未回收（PID 不会被复用）的进程组发送信号。
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

/// 流式读取子进程输出：头尾各半保留（HeadTailBuffer），内存有界，持续排空管道。
///
/// 返回（截断后文本，原始总字节数，是否截断）。中段省略标记已内嵌在文本里。
async fn read_limited<R>(mut reader: R, max: usize) -> std::io::Result<(String, usize, bool)>
where
    R: AsyncRead + Unpin,
{
    let mut buf = HeadTailBuffer::new(max);
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.push(&chunk[..n]);
    }
    let out = buf.finish();
    Ok((out.text, out.total_bytes, out.truncated))
}

/// 子进程退出后等待读取任务收尾的宽限。读取任务与子进程并发排空管道，退出时最多只剩
/// 管道缓冲区那点尾巴；但若管道被脱离的孙进程继承（`cmd &`、`start`、守护进程），EOF
/// 永远不来——没有上限就会把这次工具调用、进而整个 turn 永久挂住。
const READER_DRAIN_GRACE: Duration = Duration::from_secs(5);

async fn join_reader(
    mut task: tokio::task::JoinHandle<std::io::Result<(String, usize, bool)>>,
) -> (String, usize, bool) {
    match timeout(READER_DRAIN_GRACE, &mut task).await {
        Ok(Ok(Ok(r))) => r,
        Ok(Ok(Err(e))) => (format!("[读取输出失败: {e}]"), 0, false),
        Ok(Err(e)) => (format!("[读取输出任务失败: {e}]"), 0, false),
        Err(_elapsed) => {
            task.abort();
            (
                "[子进程已退出，但输出管道仍被其派生的后台进程占用，已停止等待读取；\
                 需要长驻进程请用 background=true]"
                    .to_string(),
                0,
                false,
            )
        }
    }
}

struct ShellRenderResult<'a> {
    command: &'a str,
    cwd: &'a Path,
    exit_code: Option<Option<i32>>,
    timed_out: bool,
    stdout: &'a str,
    stdout_total: usize,
    stdout_truncated: bool,
    stderr: &'a str,
    stderr_total: usize,
    stderr_truncated: bool,
}

fn render_result(result: ShellRenderResult<'_>) -> String {
    let status = if result.timed_out {
        "timeout".to_string()
    } else {
        match result.exit_code {
            Some(Some(code)) => code.to_string(),
            Some(None) => "terminated_by_signal".to_string(),
            None => "unknown".to_string(),
        }
    };
    let mut out = format!(
        "status: {status}\ncommand: {command}\ncwd: {cwd}\n",
        command = result.command,
        cwd = result.cwd.to_string_lossy().replace('\\', "/")
    );
    // 截断采用头尾各半：诊断信息（traceback/错误汇总）集中在输出尾部，保头截断
    // 正好把它切掉；中段省略标记与原始字节数内嵌在正文里，模型可按需取回中段。
    out.push_str("\n[stdout]\n");
    out.push_str(result.stdout);
    if result.stdout_truncated {
        out.push_str(&format!(
            "\n[stdout truncated: original {} bytes, first/last halves kept]\n",
            result.stdout_total
        ));
    }
    out.push_str("\n[stderr]\n");
    out.push_str(result.stderr);
    if result.stderr_truncated {
        out.push_str(&format!(
            "\n[stderr truncated: original {} bytes, first/last halves kept]\n",
            result.stderr_total
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rclaw_core::ToolAccess;
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    fn base() -> PathBuf {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("agent");
        std::fs::create_dir_all(&p).unwrap();
        std::mem::forget(dir);
        p
    }

    #[tokio::test]
    async fn shell_executes_command_in_base() {
        let b = base();
        let shell = Shell::new(b);
        #[cfg(windows)]
        let command = "echo hello";
        #[cfg(not(windows))]
        let command = "printf hello";

        let r = shell.execute(json!({ "command": command })).await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("hello"), "{}", r.content);
        assert!(r.content.contains("status: 0"), "{}", r.content);
    }

    #[tokio::test]
    async fn shell_exposes_runtime_source_channel_to_child_process() {
        let b = base();
        let shell = Shell::new(b);
        #[cfg(windows)]
        let command = "echo %RCLAW_SOURCE_CHANNEL%";
        #[cfg(not(windows))]
        let command = "printf %s \"$RCLAW_SOURCE_CHANNEL\"";

        let r = shell
            .execute(json!({
                "command": command,
                "_rclaw_source_channel": "future-channel"
            }))
            .await;

        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("future-channel"), "{}", r.content);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_configures_python_for_utf8_output_on_windows() {
        let b = base();
        let shell = Shell::new(b);

        let r = shell
            .execute(json!({
                "command": "echo %PYTHONIOENCODING% %PYTHONUTF8%"
            }))
            .await;

        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("utf-8 1"), "{}", r.content);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_preserves_cmd_quoting_for_arguments_with_spaces() {
        let b = base();
        let shell = Shell::new(b);

        let r = shell
            .execute(json!({
                "command": "for %I in (\"quoted value\") do @echo %~I"
            }))
            .await;

        assert!(!r.is_error, "{}", r.content);
        assert!(
            r.content.contains("[stdout]\nquoted value\r\n"),
            "{}",
            r.content
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_reads_a_quoted_unicode_path() {
        let b = base();
        let dir = b.join("中文 目录");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("报告 文件.txt"), "path-ok").unwrap();
        let shell = Shell::new(b);

        let r = shell
            .execute(json!({
                "command": "type \"中文 目录\\报告 文件.txt\""
            }))
            .await;

        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("[stdout]\npath-ok"), "{}", r.content);
    }

    #[tokio::test]
    async fn shell_rejects_cwd_outside_base() {
        let b = base();
        let shell = Shell::new(b);
        let outside = std::env::temp_dir().to_string_lossy().to_string();
        let r = shell
            .execute(json!({ "command": "echo no", "cwd": outside }))
            .await;
        assert!(r.is_error);
        assert!(r.content.contains("cwd 必须位于"), "{}", r.content);
    }

    /// 相对 `cwd` 相对 agent 根解析（与文件工具同一规则），不是相对进程的当前目录；
    /// 带根目录名前缀的旧式写法不重复拼接。
    #[tokio::test]
    async fn shell_resolves_relative_cwd_against_the_agent_root() {
        let b = base();
        std::fs::create_dir_all(b.join("memory")).unwrap();
        let base_name = b.file_name().unwrap().to_string_lossy().into_owned();
        for cwd in ["memory", &format!("{base_name}/memory")] {
            let resolved = resolve_cwd(&b, Some(cwd))
                .await
                .unwrap_or_else(|e| panic!("{cwd}: {}", e.content));
            assert_eq!(resolved, b.join("memory"), "{cwd}");
        }
        let err = resolve_cwd(&b, Some("missing")).await.unwrap_err();
        assert!(err.content.contains("cwd 不可访问"), "{}", err.content);
        let err = resolve_cwd(&b, Some("../elsewhere")).await.unwrap_err();
        assert!(err.content.contains("cwd 必须位于"), "{}", err.content);
    }

    #[tokio::test]
    async fn shell_allows_cwd_outside_base_with_unrestricted_access() {
        let b = base();
        let shell = Shell::new(b);
        let outside = tempfile::tempdir().unwrap();
        let cwd = outside.path().to_string_lossy().to_string();
        let r = crate::access::scope_access(ToolAccess::Unrestricted, async move {
            shell
                .execute(json!({ "command": "echo max", "cwd": cwd }))
                .await
        })
        .await;
        assert!(!r.is_error, "{}", r.content);
        assert!(r.content.contains("max"), "{}", r.content);
    }

    #[tokio::test]
    async fn shell_reports_nonzero_exit_as_error() {
        let b = base();
        let shell = Shell::new(b);
        #[cfg(windows)]
        let command = "exit /b 7";
        #[cfg(not(windows))]
        let command = "exit 7";

        let r = shell.execute(json!({ "command": command })).await;
        assert!(r.is_error);
        assert!(r.content.contains("status: 7"), "{}", r.content);
    }

    #[tokio::test]
    async fn read_limited_drains_after_truncating() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let payload = vec![b'x'; MAX_STREAM_BYTES * 2];
        let writer_task = tokio::spawn(async move {
            writer.write_all(&payload).await.unwrap();
        });

        let (out, total, truncated) = read_limited(reader, MAX_STREAM_BYTES).await.unwrap();

        assert!(truncated);
        assert_eq!(total, MAX_STREAM_BYTES * 2);
        // 头尾各半保留 + 中段省略标记：总长度必须落在预算附近，且不能吞掉尾部。
        assert!(out.len() < MAX_STREAM_BYTES + 200, "{}", out.len());
        assert!(out.contains("bytes omitted"), "{}", out);
        tokio::time::timeout(Duration::from_secs(1), writer_task)
            .await
            .expect("reader should keep draining so writer can finish")
            .unwrap();
    }

    #[tokio::test]
    async fn read_limited_keeps_tail_for_tracebacks() {
        // 保头截断会切掉尾部 traceback；头尾截断必须保住它。
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut payload = vec![b'.'; MAX_STREAM_BYTES * 2];
        payload.extend_from_slice(b"\nTraceback (most recent call last): boom");
        let writer_task = tokio::spawn(async move {
            writer.write_all(&payload).await.unwrap();
        });

        let (out, _total, truncated) = read_limited(reader, MAX_STREAM_BYTES).await.unwrap();
        assert!(truncated);
        assert!(
            out.ends_with("Traceback (most recent call last): boom"),
            "{}",
            &out[out.len().saturating_sub(200)..]
        );
        tokio::time::timeout(Duration::from_secs(1), writer_task)
            .await
            .expect("reader should keep draining so writer can finish")
            .unwrap();
    }

    #[tokio::test]
    async fn background_shell_returns_job_id_and_poll_reports_completion() {
        let b = base();
        let shell = Shell::new(b.clone());
        let poll =
            crate::shell_jobs::ShellPoll::with_table(shell.job_table(), b.join(".shell-jobs"));
        let command = "echo bg-output";

        let started = shell
            .execute(serde_json::json!({ "command": command, "background": true }))
            .await;
        assert!(!started.is_error, "{}", started.content);
        assert!(
            started.content.contains("status: started"),
            "{}",
            started.content
        );
        let job_id = started
            .content
            .lines()
            .find_map(|line| line.strip_prefix("job_id: "))
            .expect("启动结果应包含 job_id 行")
            .trim()
            .to_string();
        assert!(job_id.starts_with("job-"), "{}", job_id);

        // 轮询直到终态（最多 ~10s）。
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(30001),
            serde_json::json!("1"),
        ] {
            let bad = poll
                .execute(serde_json::json!({"job_id":job_id, "wait_ms":invalid}))
                .await;
            assert!(bad.is_error);
        }
        let p = poll
            .execute(serde_json::json!({ "job_id": job_id, "wait_ms": 10000 }))
            .await;
        assert!(!p.is_error, "{}", p.content);
        assert!(p.content.contains("status: 0"), "{}", p.content);
        assert!(p.content.contains("bg-output"), "{}", p.content);

        // 终态轮询已把任务移出进程表；文件仍在，可继续查询（untracked）。
        let again = poll.execute(serde_json::json!({ "job_id": job_id })).await;
        assert!(!again.is_error, "{}", again.content);
        assert!(
            again.content.contains("unknown_untracked"),
            "{}",
            again.content
        );

        // 未知 job_id → 报错。
        let missing = poll
            .execute(serde_json::json!({ "job_id": "job-does-not-exist" }))
            .await;
        assert!(missing.is_error, "{}", missing.content);
    }
}
