//! 长 Turn 用户插队 / 中断架构：`TurnManager` + 每会话活动 turn 任务。
//!
//! # 背景
//! 旧 `AgentLoop` 是「单 turn 串行」模型：从 inbound 取一条消息 → 完整跑完 `handle_turn`
//! → 才取下一条。长 turn（如股票 skill 调 Python 脚本）期间用户新输入只能进 inbound 队列，
//! 既进不了正在运行的 LLM 上下文，也中断不了正在执行的 skill / tool。
//!
//! # 本模块的解法
//! - 用户新输入先作为「控制事件」进入该会话的活动 turn，**不立即写 canonical session**。
//! - 全局 agent loop 不再跑完整 turn，只负责收消息 + [`TurnManager::route`]；
//!   真正的 LLM / tool 执行放进对应会话的活动 turn 任务。
//! - 普通消息的同一个 `(channel, chat_id)` 至多一个活动 turn（即 per-session 单写者），
//!   保证 session 写入顺序可控；带 job id 的 Cron 消息按 job 隔离，可并行执行后回复到同一会话。
//! - `/cancel` 在路由层优先识别：取消当前回复目标下的全部 running turn，不污染 inbound、
//!   不写 session。
//! - 只有在「协议安全点」才把插队补充注入当前 `messages` / session。
//! - 用可配置的全局信号量限制顶层 turn 并发；后台 review 不写 session、只使用受限工具集
//!   且带超时，避免阻塞下一轮用户 turn。
//!
//! # 取消实现策略（surgical）
//! 不改动 `Provider` / `Tool` trait 签名，而是在活动 turn 任务里用 `tokio::select!`
//! 把 LLM 调用 / 工具执行 / 信号量等待 future 与 `cancel.cancelled()` 同台竞争：
//! - 取消 LLM 流：select 走 cancel 分支 → `chat_stream` future 被 drop → reqwest 流被 drop →
//!   HTTP 连接关闭，`on_text` 不再被调用；门禁前缓冲的 partial 会被丢弃且不落盘。
//! - 取消工具执行：select 走 cancel 分支 → `execute_tools` future 被 drop → 内部 `Shell` 的
//!   子进程靠 `kill_on_drop(true)` 随 future drop 被 kill。
//!
//! 这样既满足文档「可取消」，又不波及 llm / tools 两个 crate。

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::{Read as IoRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::future::join_all;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use rclaw_core::{
    BusMessage, ChatRequest, ContentBlock, Message, MessageSource, Role, ToolSchema, CHANNEL_CLI,
    CHANNEL_NAPCAT, CHANNEL_SYSTEM, CHANNEL_WEIXIN, CHANNEL_WXBOT,
};
use rclaw_llm::{LlmError, LlmErrorClass, Provider};
use rclaw_store::fs::Layout;
use rclaw_store::memory::MemoryStore;
use rclaw_store::session::SessionStore;
use rclaw_store::skills::build_summaries;
use rclaw_store::{redact_sensitive_shell_command, redact_sensitive_text, resolve_within_base};
use rclaw_tools::{
    MemoryTool, SkillListTool, SkillManageTool, SkillReadTool, SkillUsageStore, ToolRegistry,
    ToolResult,
};

use crate::context;
use crate::dynamic_tools::{SkillCatalog, SkillInvocation};
use crate::options::AgentOptions;
use crate::slash::SlashRegistry;

mod commands;
pub use commands::{classify_command, is_control_command, CommandClass};
mod media;
mod run;
/// 工具调用的结构化观察事件（宿主会话面板「工具调用可展开观察」）。
pub mod tool_events;
mod tool_execution;
use media::*;
pub(crate) use run::{
    ArchivedEffect, LoopDecision, Run, RunAdapter, MAX_COMPLETION_GATE_REJECTIONS,
    REPEATED_TOOL_CALL_LIMIT,
};

mod state;
pub(crate) use media::{
    agent_result_reports_media_publish_attempt, claims_media_delivery, finalize_media_reply,
    is_media_control_line, media_channel_available, revalidated_pending_media_markers,
    skill_package_label, validated_media_markers_from_agent_result,
    validated_media_markers_from_tool_result,
};
pub(crate) use state::TurnState;
pub(crate) use tool_execution::{
    execute_tool_batch, is_candidate_patch_tool_allowed, is_subagent_blocked_tool,
    ToolExecutionContext, ToolExecutionPolicy, WitnessGuard,
};

mod compression;
mod in_turn;
mod output;
mod review;
pub mod rewind;

/// 工具结果落盘 + 引用句柄（ZCode artifact 策略，第十二轮）：见 [`artifact`] 模块文档。
pub(crate) mod artifact;

use compression::*;
use output::*;
use review::*;

pub(crate) use output::{
    build_loop_circuit_result, is_potential_skill_entry_path, load_package_skill,
    normalize_absolute_lexical_path, normalize_agent_tool_path, patch_runtime_source_channel,
    PackageSkillLoad, ToolExecutionMessages,
};

mod effect;
mod external_action;

use external_action::*;

mod gate;
mod history;
/// 多端同步与 turn 的接缝：合入登记、`/sync`、带范围的 `/clear`。
mod sync;
mod web_turn;
use gate::QuiescenceGate;
use history::HistoryLoader;
pub use sync::{CleanupGuard, MergeGuard, SyncControl};

pub(crate) use effect::{
    shell_command_attempts_media_publisher, shell_command_runs_media_publisher,
    untrusted_publish_media_command_error,
};

/// 包级 Skill 说明是指令，不应绕过常规 read 的上下文预算无限载入。
const MAX_PACKAGE_SKILL_BYTES: usize = 256 * 1024;
/// 已有媒体门禁认可的 Skill 发布脚本；shell 与 Manifest 入口共用此列表。
pub(crate) const TRUSTED_MEDIA_PUBLISHER_SCRIPTS: &[&str] = &[
    "glm-master-skill/scripts/publish_media.py",
    "evaluate-fund/scripts/md2html.py",
    "glmv-stock-analyst/scripts/md2html.py",
    "glmv-stock-analyst/scripts/export_report.py",
];

// ---------------------------------------------------------------------------
// 会话键
// ---------------------------------------------------------------------------

/// 唯一确定一个活动 turn 的会话键。
///
/// 不同通道 / 不同会话天然解耦：`(cli, console)` 与 `(weixin, wx_user_123)` 互不影响，
/// 各自维护自己的活动 turn。带身份的 Cron 再按 `job_id` 解耦，使回复到同一外部会话的
/// 不同定时任务也能独立执行。`/cancel` 按 `(channel, chat_id)` 取消该回复目标下的全部任务。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TurnKey {
    pub channel: String,
    pub chat_id: String,
    /// 带身份的 Cron 消息按 job 分执行通道；普通消息与旧式无身份 Cron 为 `None`。
    pub cron_job_id: Option<String>,
}

impl TurnKey {
    /// 由一条总线消息得到它所属的会话键。
    pub fn from_msg(msg: &BusMessage) -> Self {
        TurnKey {
            channel: msg.channel.clone(),
            chat_id: msg.chat_id.clone(),
            cron_job_id: msg.cron_job_id().map(str::to_string),
        }
    }
}

/// Reject state-dependent duplicate/conflicting Skill writes before any call in the batch runs.
pub(crate) fn preflight_skill_manage_batch(
    calls: &[rclaw_core::ToolCall],
) -> HashMap<usize, String> {
    let mut mutations = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        if call.name != "skill_manage" {
            continue;
        }
        let Ok(input) = serde_json::from_str::<Value>(&call.input) else {
            continue;
        };
        let name = input
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let action = input
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !name.is_empty() && !action.is_empty() {
            mutations.push((index, name.to_string(), action.to_string()));
        }
    }
    if mutations.len() == 1 && calls.iter().any(|call| call.name == "read") {
        let (index, name, action) = &mutations[0];
        return HashMap::from([(
            *index,
            format!(
                "Rejected skill_manage {name}:{action} before execution: read results from the same model batch are not visible to the model yet. Observe the read result, then submit exactly one skill_manage mutation in the next response."
            ),
        )]);
    }
    if mutations.len() < 2 {
        return HashMap::new();
    }
    let mut rejected = HashMap::new();
    let actions = mutations
        .iter()
        .map(|(_, name, action)| format!("{name}:{action}"))
        .collect::<Vec<_>>()
        .join(" -> ");
    let error = format!(
        "Rejected every skill_manage call in this model batch before execution: it contains multiple state-dependent Skill mutations ({actions}). Run exactly one skill_manage mutation, observe its result, then re-read and decide the next mutation. Never use create/delete as an activation or placeholder operation."
    );
    for (index, _, _) in mutations {
        rejected.insert(index, error.clone());
    }
    rejected
}

/// 本轮实际执行过联网搜索：只看本轮区 `[turn_start..]`（本轮 user 消息 + 之后追加
/// 的消息）。`turn_start` 由轮内压缩流程维护——压缩会按 `compressed_head ++ 本轮
/// 尾区` 重建 `messages` 并缩短头区，固定下标（压缩前的 `messages.len()`）会越界
/// panic 或切错范围（2026-12-16 dsh r3 P0）。
fn turn_executed_web_search(messages: &[Message], turn_start: usize) -> bool {
    slice_executed_web_search(&messages[turn_start.min(messages.len())..])
}

/// 给定消息切片里【实际执行过】联网搜索：`web_search` 的 `ToolUse` 必须有同 id
/// 且非「已中断」占位 / 循环熔断合成结果的 `ToolResult` 才算数——请求了但被同批
/// 取消、循环熔断（整批未执行）的调用不能算联网（2026-12-16 codex r1 / dsh r5：
/// ToolUse 只证明模型请求了调用，不证明它执行了）。切片只含本轮消息；历史轮的
/// 调用块不进来。
pub(crate) fn slice_executed_web_search(messages: &[Message]) -> bool {
    let mut requested: Vec<&str> = Vec::new();
    for message in messages {
        for block in &message.content {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                // 联网面 = 聚合入口 web_search + 各后端直连工具（zhipu_search /
                // tavily_search / deepseek_search / doubao_*_search / tavily_extract，
                // 复用 context 的权威映射，别处加直连工具这里自动跟上）。
                if name == "web_search" || crate::context::search_tool_backend(name).is_some() {
                    requested.push(id.as_str());
                }
            }
        }
    }
    if requested.is_empty() {
        return false;
    }
    requested.iter().any(|id| {
        messages.iter().any(|message| {
            message.content.iter().any(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => {
                    tool_use_id == *id
                        && !content
                            .contains(rclaw_store::ABORTED_TOOL_RESULT_PLACEHOLDER)
                        // 循环熔断的合成结果（整批未执行）同样不算执行过。
                        && !content.starts_with(output::LOOP_CIRCUIT_OPEN_PREFIX)
                }
                _ => false,
            })
        })
    })
}

/// 从冻结的 provider 快照取本轮模型元数据（provider 名 / 模型 / 思考档位 + 联网
/// 标记），供最终回复 / 取消确认与 `message_model_meta` 侧表**同一事务**落库。
/// 快照缺失（自定义 provider 未装配完整）时返回 None，侧表不写。
///
/// 档位直接复用选择器同一口径 [`crate::thinking::model_meta_for`]（内部走
/// `current_for`）：关闭思考（含 effort=none）映射到该模型实际可选的档位；只有
/// 开关型模型（选项含 `enabled`）显式开启才标 `enabled`；其余无档位（服务端默认）
/// 保持 None——消息下方标签与底栏选择器永远显示同一状态（2026-12-16 dsh r2 P2）。
fn turn_model_meta(
    turn_provider: &Arc<dyn rclaw_llm::Provider>,
    web_search: bool,
) -> Option<rclaw_store::ModelMetaRecord> {
    crate::thinking::model_meta_for(turn_provider.as_ref(), web_search)
}

fn render_skills(layout: &Layout) -> String {
    let mut skills = build_summaries(layout);
    skills.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.path.cmp(&b.path))
    });

    if skills.is_empty() {
        return "当前没有可用的 skill。".to_string();
    }

    // 一条 skill 一行有序列表项：聊天窗按 Markdown 渲染，段落里的单换行会被折成空格，
    // 原先「标题 + 缩进两行」的写法在手机上会糊成一整段。
    let mut lines: Vec<String> = Vec::with_capacity(skills.len());
    for (index, skill) in skills.iter().enumerate() {
        let title = skill.title.split_whitespace().collect::<Vec<_>>().join(" ");
        let package = skill_package_label(layout, &skill.path, &title)
            .map(|package| format!("（所属技能包：{package}）"))
            .unwrap_or_default();
        let description = skill
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let description = if description.is_empty() {
            "未提供功能描述"
        } else {
            &description
        };
        lines.push(format!(
            "{}. {title}{package} — 功能：{description}",
            index + 1
        ));
    }
    format!(
        "当前支持的 skill（共 {} 个）：\n\n{}",
        skills.len(),
        lines.join("\n")
    )
}

/// 渲染当前注册的全部工具名称与说明（`/tools` 命令用）。
///
/// 直接复用运行时 `ToolRegistry` 的 schema，保证与 Agent 实际可调用的工具清单一致。
/// 按名称排序便于查阅；只显示工具名与说明，不暴露 JSON Schema 细节。
fn render_tools(schemas: &[ToolSchema]) -> String {
    if schemas.is_empty() {
        return "当前没有可用的工具。".to_string();
    }
    let mut sorted: Vec<&ToolSchema> = schemas.iter().collect();
    sorted.sort_by_key(|schema| schema.name.to_lowercase());
    // 一个工具一行有序列表项（同 render_skills）：条目内换行在 Markdown 里会折成空格，
    // 说明文本先压成单行，避免把列表冲散。
    let lines: Vec<String> = sorted
        .iter()
        .enumerate()
        .map(|(index, schema)| {
            let description = schema
                .description
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let description = if description.is_empty() {
                "未提供说明".to_string()
            } else {
                description
            };
            format!("{}. {} — {description}", index + 1, schema.name)
        })
        .collect();
    format!(
        "当前支持的工具（共 {} 个）：\n\n{}",
        lines.len(),
        lines.join("\n")
    )
}

/// 把任意文本包成 Markdown 围栏代码块：聊天窗按 Markdown 渲染，裸文本的单换行会被折成
/// 空格、行首的 `#` / `-` / `1.` 会被当成标题或列表，代码块则逐行原样保留。围栏长度取
/// 正文里最长连续反引号 + 1（至少 3），正文自带的 ``` 不会提前闭合围栏。
fn fenced_block(body: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in body.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}text\n{body}\n{fence}")
}

/// 把字节数格式化为人类可读的 B / KB / MB。
fn format_bytes(n: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    if n >= MB {
        format!("{:.1} MB", n as f64 / MB as f64)
    } else if n >= KB {
        format!("{:.1} KB", n as f64 / KB as f64)
    } else {
        format!("{} B", n)
    }
}

/// 非 shell 工具调用的进度摘要（`name` 或 `name → 摘要`）：
/// 文件类工具带路径与行数增减，web_search 带检索词，其余仅工具名。
/// 桌面端按「 → 」切分后渲染成动作流水（图标 / 标签 / 路径 / +/- 行数）。
fn tool_call_brief(name: &str, input: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(input) else {
        return name.to_string();
    };
    let str_field = |key: &str| {
        v.get(key)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };
    let line_count = |key: &str| {
        v.get(key)
            .and_then(|x| x.as_str())
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };
    match name {
        "read" | "list" | "grep" | "delete" => {
            let p = str_field("path");
            if p.is_empty() {
                name.to_string()
            } else {
                format!("{name} → {p}")
            }
        }
        "write" => {
            let p = str_field("path");
            if p.is_empty() {
                return name.to_string();
            }
            let added = line_count("content");
            format!("{name} → {p} +{added}")
        }
        "edit" => {
            let p = str_field("path");
            if p.is_empty() {
                return name.to_string();
            }
            let added = line_count("new_string");
            let removed = line_count("old_string");
            format!("{name} → {p} +{added} -{removed}")
        }
        "web_search" => {
            let q = str_field("search_query");
            if q.is_empty() {
                name.to_string()
            } else {
                // 单行化，避免检索词里的换行破坏进度消息的单行约定。
                let first_line = q.lines().next().unwrap_or("");
                format!("{name} → {first_line}")
            }
        }
        "browser_navigate" => {
            let brief = str_field("query");
            let brief = if brief.is_empty() {
                str_field("url")
            } else {
                brief
            };
            if brief.is_empty() {
                name.to_string()
            } else {
                format!("{} → {}", name, brief.lines().next().unwrap_or(""))
            }
        }
        _ => name.to_string(),
    }
}

/// `/log` 的用法提示。
fn log_usage() -> String {
    "/log 子命令：\n\
     \n\
     - /log — 列出日志文件（数量、名称、大小）\n\
     - /log get <名称> — 查看日志内容（超过 20KB 仅显示末尾）\n\
     - /log del <名称> — 删除单个日志\n\
     - /log del all confirm — 删除全部日志（需确认）"
        .to_string()
}

/// 把日志文件名解析到 logs_dir 内的路径，拒绝目录穿越（分隔符 / `..` / 绝对路径）。
fn resolve_log_name(logs_dir: &Path, name: &str) -> std::result::Result<PathBuf, String> {
    if name.is_empty() {
        return Err("缺少日志文件名。用法：/log get <名称>".to_string());
    }
    let clean = name.replace('\\', "/");
    // 结构校验：必须恰好是一个普通路径分量。Windows 下 `C:rclaw.toml` 这类盘符相对路径
    // 既无分隔符也不算 is_absolute，但 `logs_dir.join` 会整段换成它（落到 C: 盘当前目录），
    // 靠 `/log get` / `/log del` 就能读删 logs 目录之外的文件；`:` 同时挡 NTFS 备用数据流。
    let mut components = Path::new(name).components();
    let single_normal = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if clean.contains('/')
        || clean.contains("..")
        || name.contains(':')
        || !single_normal
        || Path::new(name).is_absolute()
    {
        return Err(format!(
            "非法日志文件名「{name}」：仅允许 agent/logs 目录内的文件名。"
        ));
    }
    let path = logs_dir.join(name);
    if path.parent() != Some(logs_dir) {
        return Err(format!(
            "非法日志文件名「{name}」：仅允许 agent/logs 目录内的文件名。"
        ));
    }
    // 拒绝符号链接：日志只应是 logs_dir 内的普通文件。/log get 会把文件复制进共享 media 沙箱
    // 并经当前媒体 channel 外发，若放行指向 logs_dir 之外（如 /etc/passwd）的符号链接，
    // 会被诱导读取并外泄沙箱外数据。resolve_log_name 仅做词法校验，这里补符号链接拦截。
    if matches!(std::fs::symlink_metadata(&path), Ok(meta) if meta.is_symlink()) {
        return Err(format!(
            "非法日志文件名「{name}」：不能是指向 logs 目录之外的符号链接。"
        ));
    }
    Ok(path)
}

/// 抽成纯函数便于单测。删除全部 memory + sessions 不可逆，故要求显式二次确认，避免误触。
fn clear_confirmed(content: &str) -> bool {
    let mut words = content
        .trim()
        .strip_prefix('/')
        .unwrap_or("")
        .split_whitespace();
    words.next(); // 跳过命令名 "clear"
    match words.next() {
        Some(w) => {
            let w = w.to_ascii_lowercase();
            w == "confirm" || w == "yes"
        }
        None => false,
    }
}

/// 安全闸：`dir` 必须是位于 `base` 下、且**非 reparse point** 的真实目录，否则拒绝清空。
///
/// 比对 `canonicalize(dir)`（跟随 dir 自身的 symlink/junction）与「`canonicalize(base)` + dir
/// 相对 base 的后缀」（dir 应当所在的物理位置）。二者【相等】才放行。
///
/// 为什么用相等而非 `starts_with`（P2 修复）：旧 `starts_with(base)` 只挡「junction 指向 base
/// 之外」；若 `agent/memory` 被替换成指向 `agent/skills`（base 之内）的 junction，
/// `canonicalize` 仍以 base 为前缀 → 改用相等判定后，任何 reparse point（无论指向 base 内外）
/// 都会因 `canonicalize(dir)` 偏离「base_c + 后缀」而被拒。Windows junction 是 reparse mount
/// point，[`std::fs::FileType::is_symlink`] 检测不到，但 `canonicalize` 会跟随它，故此法有效。
///
/// `dir` 不存在则放行（无可清内容、也无危险）。
fn ensure_dir_is_real(
    dir: &std::path::Path,
    base: &std::path::Path,
) -> std::result::Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let suffix = dir
        .strip_prefix(base)
        .map_err(|_| format!("{dir:?} 不在 agent base {base:?} 之下，已拒绝清空"))?;
    let base_c =
        std::fs::canonicalize(base).map_err(|e| format!("解析 base {base:?} 失败: {e}"))?;
    let expected = base_c.join(suffix); // dir 应当所在的物理位置（不跟随 dir 自身 reparse）
    let actual = std::fs::canonicalize(dir).map_err(|e| format!("解析路径 {dir:?} 失败: {e}"))?;
    if actual != expected {
        return Err(format!(
            "{dir:?} 是符号链接/junction（解析到 {actual:?}，预期应为 {expected:?}），已拒绝清空"
        ));
    }
    Ok(())
}

/// 跨 turn 回执账本的字符串字段截断界（字符字节）。
const EFFECT_LEDGER_INPUT_MAX: usize = 2000;

/// 终局形态（codex 设计评审 Fix5）：交付与记账的单一事实来源，由出站前的
/// final_text / warned_delivery 派生——cron 状态符、goal 审计、技能记账一律 match
/// 本枚举，不再各自解读三变量组合。唯一例外：cron ✅ 符还要求交付正文不带
/// 运行时披露块（`disclosed_delivery`），那是展示层口径，不改变记账形态。
#[derive(Clone, Copy, PartialEq, Debug)]
enum TerminalKind {
    /// 完成闸门全过，内容受支持地交付。
    Supported,
    /// 完成闸门拒绝耗尽，内容已随警告交付但未获验证。
    Unverified,
    /// 无内容交付（错误文案出站）。
    Rejected,
}

/// `/goal` 阶段审计决策（docs/goal-stage-continuation.md）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoalDecisionKind {
    Continue,
    Blocked,
    Met,
}

/// 结构化阶段审计输出：字段严格解析，缺项/前后矛盾 → 解析失败（按 blocked 处理）。
#[derive(Debug, Clone)]
struct GoalAuditDecision {
    decision: GoalDecisionKind,
    completed: Vec<String>,
    remaining: Vec<String>,
    evidence: Vec<String>,
    next_step: Option<String>,
    reason: String,
}

/// 构造模型请求那一刻捕获的目标版本快照：原值 + 本地单调代次（同目标同毫秒重设
/// 也能区分）。审计返回后以及清除时都要与现库比对，旧请求不得拿新目标继续/清除。
#[derive(Debug, Clone, PartialEq, Eq)]
struct GoalSnapshot {
    objective: String,
    created_at: i64,
    generation: i64,
}

/// 单 turn 内的阶段进度（不持久化进目标 kv；重启/换设备后以原目标 + 历史重新核验）。
#[derive(Debug, Clone, Default)]
struct GoalTurnProgress {
    objective: String,
    completed: Vec<String>,
    evidence: Vec<String>,
    next_step: Option<String>,
    stage_bodies: Vec<String>,
    seen_fingerprints: HashSet<String>,
    audit_count: u32,
    audit_total_ms: u64,
    pause_reason: Option<String>,
    /// 进度绑定的目标快照与会话行：目标替换/会话重建后不能继承旧阶段进度。
    bound_snapshot: Option<GoalSnapshot>,
    bound_record_id: Option<i64>,
    /// 已计入进展的产物当前内容版本（小写产物 token → sha256），防止仅改写
    /// 证据措辞（verified→checked）就制造新进展重复自动推进。
    verified_artifacts: std::collections::HashMap<String, String>,
    /// 已计入阶段进展的成功副作用回执 id；见新回执才算新工作。
    seen_receipt_ids: HashSet<String>,
    /// 本 turn 已落库的阶段进展正文行 id：仅在最终聚合回复成功落库后才隐藏。
    stage_row_ids: Vec<i64>,
}

impl GoalTurnProgress {
    fn bind(&mut self, snapshot: &GoalSnapshot, record_id: Option<i64>) {
        if self.bound_snapshot.as_ref() != Some(snapshot) || self.bound_record_id != record_id {
            *self = GoalTurnProgress {
                objective: snapshot.objective.clone(),
                bound_snapshot: Some(snapshot.clone()),
                bound_record_id: record_id,
                ..Default::default()
            };
        }
    }

    fn record(&mut self, decision: &GoalAuditDecision) {
        for item in &decision.completed {
            if !self.completed.contains(item) {
                self.completed.push(item.clone());
            }
        }
        for item in &decision.evidence {
            if !self.evidence.contains(item) {
                self.evidence.push(item.clone());
            }
        }
        if let Some(next) = &decision.next_step {
            self.next_step = Some(next.clone());
        }
    }

    /// 进展指纹只由可核对证据集合决定（不受 next_step 改写影响）。
    fn fingerprint(decision: &GoalAuditDecision) -> String {
        let mut evidence: Vec<String> = decision
            .evidence
            .iter()
            .map(|item| goal_normalize_evidence(item))
            .filter(|item| !item.is_empty())
            .collect();
        evidence.sort();
        evidence.dedup();
        evidence.join("\u{1f}")
    }

    /// 新进展只认三类独立事实：新的成功副作用回执、产物当前版本变化（首次见
    /// 到或内容摘要变化）、或原始要求覆盖数增加。单纯改写旧证据措辞不再制造
    /// 新进展（否则同一产物/步骤能反复消耗自动推进预算）。
    fn has_new_progress(
        &self,
        decision: &GoalAuditDecision,
        layout: &Layout,
        effect_receipt_ids: &[String],
    ) -> bool {
        if effect_receipt_ids
            .iter()
            .any(|id| !self.seen_receipt_ids.contains(id))
        {
            return true;
        }
        for item in &decision.evidence {
            for token in goal_artifact_tokens(item) {
                let key = token.to_lowercase();
                let Some((version, _, _)) = goal_artifact_facts(&token, layout) else {
                    continue;
                };
                if self.verified_artifacts.get(&key) != Some(&version) {
                    return true;
                }
            }
        }
        if self.objective.is_empty() {
            return false;
        }
        let old_covered = goal_completed_coverage_count(&self.objective, &self.completed);
        let mut merged = self.completed.clone();
        for item in &decision.completed {
            if !merged.contains(item) && goal_claim_backed_by_evidence(item, &decision.evidence) {
                merged.push(item.clone());
            }
        }
        let new_covered = goal_completed_coverage_count(&self.objective, &merged);
        new_covered > old_covered
    }

    fn record_observed_state(
        &mut self,
        decision: &GoalAuditDecision,
        layout: &Layout,
        effect_receipt_ids: &[String],
    ) {
        for id in effect_receipt_ids {
            self.seen_receipt_ids.insert(id.clone());
        }
        for item in &decision.evidence {
            for token in goal_artifact_tokens(item) {
                if let Some((version, _, _)) = goal_artifact_facts(&token, layout) {
                    self.verified_artifacts
                        .insert(token.to_lowercase(), version);
                }
            }
        }
    }

    fn is_repeated(&self, decision: &GoalAuditDecision) -> bool {
        let fp = Self::fingerprint(decision);
        !fp.is_empty() && self.seen_fingerprints.contains(&fp)
    }

    fn mark_fingerprint(&mut self, decision: &GoalAuditDecision) {
        self.seen_fingerprints.insert(Self::fingerprint(decision));
    }
}

fn goal_normalize_evidence(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn is_cjk_char(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

/// 从文本提取可核对锚点：完整路径/文件名 token（含 `.` `/` `\` `-` `_`）、
/// ASCII 词/数字与中文二元组。路径 token 不再拆成 `md` 这类子词，避免
/// `a.md` 与 `b.md` 共享锚点。
fn goal_evidence_anchors(text: &str) -> HashSet<String> {
    let lower = text.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    let mut out = HashSet::new();
    let mut i = 0usize;
    let is_token_char =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\');
    while i < chars.len() {
        let c = chars[i];
        if is_token_char(c) {
            let start = i;
            while i < chars.len() && is_token_char(chars[i]) {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            let token = raw
                .trim_matches(|ch: char| matches!(ch, '.' | '-' | '/'))
                .to_string();
            if token.is_empty() {
                continue;
            }
            let is_path_like = token.contains('.') || token.contains('/') || token.contains('\\');
            if is_path_like {
                if token.chars().count() >= 2 {
                    out.insert(token);
                }
            } else if token.chars().count() >= 2 || token.chars().any(|ch| ch.is_ascii_digit()) {
                out.insert(token);
            } else if token.chars().all(|ch| ch.is_ascii_alphabetic()) {
                // 单字母阶段标识（A/B/C）也作为独立锚点。
                out.insert(token);
            }
            continue;
        }
        if is_cjk_char(c) && i + 1 < chars.len() && is_cjk_char(chars[i + 1]) {
            out.insert(chars[i..=i + 1].iter().collect());
        }
        i += 1;
    }
    out
}

fn goal_artifact_tokens(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let is_sep = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\''
                    | '`'
                    | '<'
                    | '>'
                    | '|'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '「'
                    | '」'
                    | '《'
                    | '》'
                    | '，'
                    | '。'
                    | '；'
                    | '：'
                    | '！'
                    | '？'
                    | '、'
                    | ','
                    | ';'
                    | ':'
                    | '!'
                    | '?'
            )
    };
    let prefixes = [
        "已生成",
        "已创建",
        "已完成",
        "已保存",
        "已修改",
        "已更新",
        "已输出",
        "生成",
        "创建",
        "完成",
        "保存",
        "修改",
        "更新",
        "输出",
        "文件",
        "产物",
        "交付物",
        "结果",
        "见",
        "是",
    ];
    let suffixes = [
        "已生成",
        "已创建",
        "已完成",
        "已保存",
        "已存在",
        "已更新",
        "生成",
        "存在",
        "完成",
    ];
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if is_sep(chars[i]) {
            i += 1;
            continue;
        }
        let begin = i;
        while i < chars.len() && !is_sep(chars[i]) {
            i += 1;
        }
        let raw: String = chars[begin..i].iter().collect();
        let mut candidate = raw
            .trim_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '。' | '；' | '：'))
            .to_string();
        if candidate.is_empty() || candidate.contains("://") {
            continue;
        }
        loop {
            let before = candidate.clone();
            for prefix in prefixes {
                if let Some(rest) = candidate.strip_prefix(prefix) {
                    if !rest.is_empty() {
                        candidate = rest.to_string();
                        break;
                    }
                }
            }
            for suffix in suffixes {
                if let Some(rest) = candidate.strip_suffix(suffix) {
                    if !rest.is_empty() {
                        candidate = rest.to_string();
                        break;
                    }
                }
            }
            if candidate == before {
                break;
            }
        }
        if goal_looks_like_artifact(&candidate) {
            out.push(candidate);
        }
    }
    out.sort();
    out.dedup();
    out
}

fn goal_looks_like_artifact(token: &str) -> bool {
    if token.is_empty() || token.chars().count() > 260 {
        return false;
    }
    let file_part = token
        .rsplit(|c: char| c == '/' || c == '\\')
        .next()
        .unwrap_or(token);
    if let Some((stem, ext)) = file_part.rsplit_once('.') {
        if !stem.is_empty()
            && !ext.is_empty()
            && ext.chars().count() <= 12
            && ext.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return true;
        }
    }
    (token.contains('/') || token.contains('\\')) && file_part.chars().any(|c| !c.is_ascii_digit())
}

fn goal_completed_coverage_count(objective: &str, completed: &[String]) -> usize {
    goal_requirement_fragments(objective)
        .iter()
        .filter(|fragment| {
            completed
                .iter()
                .any(|item| goal_text_covers_requirement(fragment, item))
        })
        .count()
}

/// 完整产物 token 边界匹配（宿主大小写规则 + Unicode 感知边界）。
fn goal_contains_artifact(haystack: &str, token: &str) -> bool {
    run::artifact_token_mentioned(haystack, token)
}

/// 按授权根顺序逐段校验父组件后才访问最终对象（先 symlink_metadata 完整路径会
/// 在拒绝前触发越界/网络重定向查找）；返回 (版本 sha256, 大小, 修改时间)。
fn goal_artifact_facts(token: &str, layout: &Layout) -> Option<(String, i64, i64)> {
    let path = Path::new(token);
    if token.is_empty()
        || token.starts_with('/')
        || token.contains(':')
        || path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
                    | std::path::Component::CurDir
            )
        })
    {
        return None;
    }
    let components: Vec<&std::ffi::OsStr> = path
        .components()
        .map(|component| match component {
            std::path::Component::Normal(segment) => Some(segment),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    if components.is_empty() {
        return None;
    }
    let (storage_root, project_root) = runtime_workspace_roots(layout);
    // 证据只按本轮实际产出工作区核验：项目轮里缺失的文件不能回退到存储根同名文件，
    // 工作区不可用时直接判为无法核验。
    let roots: Vec<PathBuf> = match rclaw_tools::access::current_turn_workspace() {
        rclaw_tools::access::TurnWorkspace::Project(cwd) => {
            vec![cwd.canonicalize().unwrap_or(cwd)]
        }
        rclaw_tools::access::TurnWorkspace::Storage => vec![storage_root],
        rclaw_tools::access::TurnWorkspace::Unavailable(_) => return None,
    };
    let _ = project_root;
    for root in roots {
        let mut cur = root.clone();
        let mut ok = true;
        for (index, segment) in components.iter().enumerate() {
            cur.push(segment);
            let Ok(meta) = std::fs::symlink_metadata(&cur) else {
                ok = false;
                break;
            };
            if runtime_is_redirect_meta(&meta) {
                ok = false;
                break;
            }
            if index + 1 < components.len() {
                if !meta.is_dir() {
                    ok = false;
                    break;
                }
            } else if meta.is_file() {
                if let Ok((version, size, modified_at)) =
                    rclaw_store::document::file_version_and_facts(&cur)
                {
                    return Some((version, size, modified_at));
                }
            } else {
                ok = false;
            }
        }
        if !ok {
            continue;
        }
    }
    None
}

fn goal_artifact_exists(token: &str, layout: &Layout) -> bool {
    goal_artifact_facts(token, layout).is_some()
}

/// 每条原始要求都必须有一条可核对证据绑定到对应交付上下文（候选正文/阶段正文），
/// 而不是“证据数量够多、但都堆在第一条要求上”。
fn goal_requirements_evidence_bound(
    objective: &str,
    completed: &[String],
    evidence: &[String],
    candidate: &str,
    stage_bodies: &[String],
    receipts: &str,
) -> bool {
    let fragments = goal_requirement_fragments(objective);
    let contexts: Vec<String> = std::iter::once(candidate.to_string())
        .chain(stage_bodies.iter().cloned())
        .collect();
    let _ = completed;
    fragments.iter().all(|fragment| {
        let artifacts = goal_artifact_tokens(fragment);
        evidence.iter().any(|item| {
            // 证据条目自身必须直接覆盖该要求（不能只因为交付正文同时提到两个
            // 文件名，就把同一份证据算到两条要求上），且在交付/阶段上下文或成功
            // 回执中有可核对出处。
            if goal_text_covers_requirement(fragment, item)
                && contexts
                    .iter()
                    .any(|context| goal_evidence_grounded(item, context, receipts))
            {
                return true;
            }
            // 无产物要求的证据允许通过覆盖该要求的交付/阶段上下文绑定（阶段审计
            // 证据常只写标签如「阶段 A 结果」，而正文才写出对应要求）；点名产物
            // 的要求仍必须由证据条目自身直接点中产物，不能用上下文正文替代。
            artifacts.is_empty()
                && contexts.iter().any(|context| {
                    goal_text_covers_requirement(fragment, context)
                        && goal_evidence_grounded(item, context, receipts)
                })
        })
    })
}

fn goal_sanitize_text(text: &str) -> String {
    strip_media_control_lines(text).trim().to_string()
}

/// 目标要求的每个产物都必须经文件系统存在性核验或本轮成功 write/edit 回执确认。
fn goal_required_artifacts_verified(objective: &str, layout: &Layout, run: &Run) -> bool {
    goal_requirement_fragments(objective)
        .iter()
        .flat_map(|fragment| goal_artifact_tokens(fragment))
        .all(|token| {
            goal_artifact_exists(&token, layout) || run.successful_write_receipt_mentions(&token)
        })
}

/// 审计声称完成的条目是否至少与一条证据直接对应（防止仅凭一句无证据的
/// “已完成”推进阶段覆盖计数）。
fn goal_claim_backed_by_evidence(claim: &str, evidence: &[String]) -> bool {
    evidence.iter().any(|item| {
        goal_text_covers_requirement(claim, item) || goal_text_covers_requirement(item, claim) || {
            let claim_anchors = goal_evidence_anchors(claim);
            let item_anchors = goal_evidence_anchors(item);
            claim_anchors.iter().any(|anchor| {
                anchor.chars().count() >= 2
                    && !goal_is_generic_requirement_anchor(anchor)
                    && item_anchors.contains(anchor)
            })
        }
    })
}

/// 下一步必须对应审计列出的未完成事项之一。
fn goal_next_step_matches_remaining(remaining: &[String], next_step: &str) -> bool {
    let next = next_step.trim();
    if next.is_empty() {
        return false;
    }
    let next_artifacts = goal_artifact_tokens(next);
    let next_anchors: Vec<String> = goal_evidence_anchors(next)
        .into_iter()
        .filter(|anchor| anchor.chars().count() >= 2 && !goal_is_generic_requirement_anchor(anchor))
        .collect();
    remaining.iter().any(|item| {
        let item = item.trim();
        if item.is_empty() {
            return false;
        }
        if goal_text_covers_requirement(item, next) || goal_text_covers_requirement(next, item) {
            return true;
        }
        if next_artifacts
            .iter()
            .any(|token| goal_contains_artifact(item, token))
        {
            return true;
        }
        if !next_anchors.is_empty() {
            let item_anchors = goal_evidence_anchors(item);
            if next_anchors
                .iter()
                .any(|anchor| item_anchors.contains(anchor))
            {
                return true;
            }
        }
        false
    })
}

fn goal_evidence_grounded(evidence: &str, candidate: &str, receipts: &str) -> bool {
    let norm = goal_normalize_evidence(evidence);
    if norm.is_empty() {
        return false;
    }
    let candidate_norm = goal_normalize_evidence(candidate);
    let receipts_norm = goal_normalize_evidence(receipts);
    let artifacts = goal_artifact_tokens(evidence);
    if !artifacts.is_empty() {
        // 证据点名文件/路径时，必须每个路径都能在交付正文或工具回执里找到，
        // 不接受只共享扩展名/无关锚点的空泛匹配。
        return artifacts.iter().all(|token| {
            goal_contains_artifact(candidate, token) || goal_contains_artifact(receipts, token)
        });
    }
    norm.len() >= 4 && (candidate_norm.contains(&norm) || receipts_norm.contains(&norm))
}
/// 从目标文本拆分原始要求条目（编号列表 / 分号 / 「先…再…最后」）。
/// 不截断条目数：目标里的每一条原始要求都必须保留，否则完成度会被低估。
fn goal_requirement_fragments(objective: &str) -> Vec<String> {
    let trimmed = objective.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let raw_lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut list_items: Vec<(usize, String)> = Vec::new();
    let mut last_list_line = 0usize;
    for (index, line) in raw_lines.iter().enumerate() {
        let stripped = line
            .trim_start_matches(|c: char| {
                c.is_ascii_digit() || matches!(c, '.' | ')' | '、' | '-' | '*' | '•')
            })
            .trim();
        let is_list = line.starts_with("- ")
            || line.starts_with("* ")
            || line.starts_with("• ")
            || line.chars().next().is_some_and(|c| c.is_ascii_digit())
                && (line.contains('.') || line.contains(')') || line.contains('、'));
        if is_list && !stripped.is_empty() {
            list_items.push((index, stripped.to_string()));
            last_list_line = index;
        }
    }
    if list_items.len() >= 2 {
        let list_map: std::collections::HashMap<usize, String> =
            list_items.iter().cloned().collect();
        let mut fragments: Vec<String> = Vec::new();
        // 列表前/列表间/列表后的非列表正文行（例如「还要生成 c.md」）同样是原始
        // 要求：除明显的标题引导行（以冒号结尾/纯泛化标题）外全部保留，避免分解
        // 不确定时静默丢弃验收条件。
        for (index, line) in raw_lines.iter().enumerate() {
            let trimmed_line = line.trim();
            if let Some(item) = list_map.get(&index) {
                if !fragments.iter().any(|existing| existing == item) {
                    fragments.push(item.clone());
                }
                continue;
            }
            if trimmed_line.is_empty() {
                continue;
            }
            let lower = trimmed_line.to_lowercase();
            let core = trimmed_line
                .trim_end_matches([':', '：'])
                .trim()
                .to_lowercase();
            let standalone_heading = matches!(
                core.as_str(),
                "要求"
                    | "任务"
                    | "步骤"
                    | "阶段"
                    | "目标"
                    | "要求如下"
                    | "任务如下"
                    | "步骤如下"
                    | "具体步骤"
                    | "具体步骤如下"
                    | "具体如下"
                    | "计划"
                    | "说明"
                    | "注意事项"
                    | "requirements"
                    | "tasks"
                    | "steps"
            );
            let ends_with_colon = trimmed_line.ends_with(':') || trimmed_line.ends_with('：');
            let structural_lead = ends_with_colon
                && goal_action_verbs(&core).is_empty()
                && goal_artifact_tokens(core.as_str()).is_empty()
                && (core.ends_with("如下")
                    || core.ends_with("步骤")
                    || core.ends_with("要求")
                    || core.ends_with("任务")
                    || core.ends_with("目标"));
            let heading = standalone_heading || structural_lead;
            let _ = lower;
            if !heading && !fragments.iter().any(|existing| existing == trimmed_line) {
                fragments.push(trimmed_line.to_string());
            }
        }
        if fragments.is_empty() {
            return vec![trimmed.to_string()];
        }
        return fragments;
    }
    let _ = last_list_line;
    let mut normalized = trimmed.to_string();
    for marker in [
        "以及", "然后", "接着", "最后", "和", "、", "+", "；", ";", "，", ",", "再", "\n",
    ] {
        normalized = normalized.replace(marker, "\u{1f}");
    }
    let fragments: Vec<String> = normalized
        .split('\u{1f}')
        .map(|part| {
            part.trim()
                .trim_start_matches("先")
                .trim()
                .trim_end_matches("三个阶段")
                .trim()
                .to_string()
        })
        .filter(|part| {
            !part.is_empty()
                && part != "阶段"
                && part != "三个阶段"
                && part != "依次完成"
                && part != "完成"
        })
        .collect();
    if fragments.is_empty() {
        vec![trimmed.to_string()]
    } else {
        fragments
    }
}

fn goal_requirement_count(objective: &str) -> usize {
    goal_requirement_fragments(objective).len().max(1)
}

fn goal_is_generic_requirement_anchor(anchor: &str) -> bool {
    matches!(
        anchor,
        "生成"
            | "撰写"
            | "整理"
            | "核对"
            | "列出"
            | "完成"
            | "执行"
            | "处理"
            | "进行"
            | "开始"
            | "继续"
            | "创建"
            | "写入"
            | "输出"
            | "保存"
            | "检查"
            | "测试"
            | "准备"
            | "提供"
            | "帮助"
            | "需要"
            | "阶段"
            | "任务"
            | "目标"
            | "要求"
            | "文件"
            | "内容"
            | "结果"
            | "一个"
            | "这个"
            | "那个"
            | "然后"
            | "接着"
            | "最后"
            | "以及"
            | "并且"
            | "同时"
            | "所有"
            | "全部"
            | "工作"
            | "问题"
            | "现在"
            | "可以"
            | "是否"
            | "或者"
            | "我们"
            | "你们"
            | "他们"
            | "什么"
            | "怎么"
            | "如何"
            | "write"
            | "wrote"
            | "writing"
            | "written"
            | "create"
            | "created"
            | "make"
            | "update"
            | "updated"
            | "delete"
            | "remove"
            | "send"
            | "read"
            | "check"
            | "checking"
            | "fix"
            | "run"
            | "running"
            | "build"
            | "explain"
            | "help"
            | "finish"
            | "complete"
            | "completed"
            | "need"
            | "want"
            | "the"
            | "a"
            | "an"
            | "to"
            | "of"
            | "in"
            | "on"
            | "at"
            | "for"
            | "and"
            | "or"
            | "with"
            | "from"
            | "by"
            | "as"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "this"
            | "that"
            | "these"
            | "those"
            | "it"
            | "its"
            | "my"
            | "your"
            | "our"
            | "their"
            | "please"
            | "then"
            | "also"
            | "all"
            | "any"
            | "me"
            | "we"
            | "you"
            | "they"
            | "will"
            | "can"
            | "do"
            | "not"
            | "no"
            | "yes"
            | "ok"
            | "okay"
            | "if"
            | "so"
            | "than"
            | "after"
            | "before"
            | "about"
            | "into"
            | "over"
            | "under"
            | "just"
            | "very"
            | "more"
            | "most"
            | "some"
            | "one"
            | "two"
            | "three"
    )
}

fn goal_text_covers_requirement(requirement: &str, completed: &str) -> bool {
    let req = goal_normalize_evidence(requirement);
    let done = goal_normalize_evidence(completed);
    if req.is_empty() || done.is_empty() {
        return false;
    }
    // 点名了产物（文件/路径）的要求必须用精确产物身份匹配：不能靠共享动词
    // “生成”把 a.md 的证据算到 b.md 头上。
    let req_artifacts = goal_artifact_tokens(requirement);
    if !req_artifacts.is_empty() {
        return req_artifacts
            .iter()
            .all(|token| goal_contains_artifact(completed, token));
    }
    if done.contains(&req) {
        return true;
    }
    if req.contains(&done) && done.chars().count() >= 4 {
        return true;
    }
    let req_anchors = goal_evidence_anchors(requirement);
    let done_anchors = goal_evidence_anchors(completed);
    req_anchors.iter().any(|anchor| {
        done_anchors.contains(anchor)
            && anchor.chars().count() >= 2
            && !goal_is_generic_requirement_anchor(anchor)
    })
}

/// 目标授权判定用的动作类别（中文直接子串匹配，英文按 ASCII 词边界）。
fn goal_action_verbs(text_lower: &str) -> Vec<&'static str> {
    const VERBS: &[&str] = &[
        "生成",
        "创建",
        "撰写",
        "编写",
        "写入",
        "写",
        "保存",
        "输出",
        "导出",
        "导入",
        "下载",
        "上传",
        "发送",
        "转发",
        "分享",
        "删除",
        "移除",
        "清理",
        "清空",
        "修改",
        "编辑",
        "更新",
        "重命名",
        "移动",
        "复制",
        "覆盖",
        "执行",
        "运行",
        "启动",
        "停止",
        "重启",
        "关闭",
        "打开",
        "读取",
        "列出",
        "查询",
        "搜索",
        "访问",
        "登录",
        "注册",
        "提交",
        "推送",
        "合并",
        "部署",
        "发布",
        "安装",
        "卸载",
        "压缩",
        "解压",
        "格式化",
        "回滚",
        "恢复",
        "同步",
        "打印",
        "编译",
        "构建",
        "测试",
        "检查",
        "修复",
        "审计",
        "评审",
        "确认",
        "批准",
        "分析",
        "整理",
        "核对",
        "总结",
        "调用",
        "请求",
        "支付",
        "购买",
        "取消",
        "继续",
        "完成",
    ];
    const EN_VERBS: &[&str] = &[
        "delete",
        "remove",
        "create",
        "write",
        "update",
        "edit",
        "save",
        "send",
        "upload",
        "download",
        "run",
        "execute",
        "install",
        "uninstall",
        "commit",
        "push",
        "merge",
        "deploy",
        "publish",
        "rename",
        "move",
        "copy",
        "start",
        "stop",
        "restart",
        "close",
        "open",
        "read",
        "list",
        "query",
        "search",
        "call",
        "request",
        "access",
        "login",
        "register",
        "pay",
        "cancel",
        "clear",
        "format",
        "rollback",
        "restore",
        "export",
        "import",
        "sync",
        "share",
        "forward",
        "print",
        "build",
        "test",
        "check",
        "fix",
        "review",
        "continue",
        "finish",
        "compile",
    ];
    let tokens: HashSet<&str> = text_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let mut out = Vec::new();
    for verb in VERBS {
        if text_lower.contains(verb) {
            out.push(*verb);
        }
    }
    for verb in EN_VERBS {
        if tokens.contains(verb) {
            out.push(*verb);
        }
    }
    out
}

fn goal_clauses(text: &str) -> Vec<String> {
    text.split(|c: char| {
        matches!(
            c,
            '。' | '！' | '!' | '？' | '?' | '；' | ';' | '，' | ',' | '\n' | '\r'
        )
    })
    .map(|clause| clause.trim().to_string())
    .filter(|clause| !clause.is_empty())
    .collect()
}

fn goal_clause_prohibitive(clause: &str) -> bool {
    let mut cleaned = clause.to_lowercase();
    for forgiving in [
        "不要忘记",
        "别忘了",
        "不要忘了",
        "don't forget",
        "do not forget",
    ] {
        cleaned = cleaned.replace(forgiving, " ");
    }
    [
        "不要",
        "不得",
        "禁止",
        "严禁",
        "别",
        "不能",
        "不可",
        "勿",
        "不许",
        "无需",
        "不用",
        "不必",
        "do not",
        "don't",
        "never",
        "avoid",
        "must not",
        "not allowed",
        "no need",
    ]
    .iter()
    .any(|word| cleaned.contains(word))
}

fn goal_next_step_looks_completed(next_lower: &str) -> bool {
    [
        "已生成",
        "已创建",
        "已完成",
        "已保存",
        "已修改",
        "已更新",
        "已输出",
        "已删除",
        "已写入",
        "已提交",
        "已推送",
        "已部署",
        "已安装",
        "已经",
        "successfully",
        "completed",
        "already",
    ]
    .iter()
    .any(|word| next_lower.contains(word))
}

/// 授权子句里的动作/锚点匹配：英文按 ASCII 词边界整词匹配（`read` 不得命中
/// `already`、`ali` 不得命中 `alice`），中文保持子串匹配。
fn goal_clause_mentions_action(clause_lower: &str, action: &str) -> bool {
    if action.is_ascii() {
        clause_lower
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|token| token == action)
    } else {
        clause_lower.contains(action)
    }
}

fn goal_next_step_authorized(objective: &str, user_authorized: &str, next_step: &str) -> bool {
    let next_lower = next_step.trim().to_lowercase();
    if next_lower.is_empty() || goal_next_step_looks_completed(&next_lower) {
        return false;
    }
    let generic: &[&str] = &[
        "继续",
        "下一步",
        "执行",
        "开始",
        "然后",
        "接着",
        "下一步执行",
        "继续执行",
        "进行",
        "处理",
        "完成",
        "推进",
        "下一步：",
    ];
    if generic.contains(&next_lower.as_str()) {
        return false;
    }
    // 只信原始目标与用户显式授权（含本轮插队）；按子句区分肯定授权与禁止子句，
    // 禁止子句里的操作永远不能为下一步背书（“只生成 a.md，不要删除 a.md”）。
    let source = format!("{objective}\n{user_authorized}");
    let clauses = goal_clauses(&source);
    let positive: Vec<String> = clauses
        .iter()
        .filter(|clause| !goal_clause_prohibitive(clause))
        .cloned()
        .collect();
    let prohibitive: Vec<String> = clauses
        .iter()
        .filter(|clause| goal_clause_prohibitive(clause))
        .cloned()
        .collect();
    if positive.is_empty() {
        return false;
    }
    let actions = goal_action_verbs(&next_lower);
    let artifacts: Vec<String> = goal_artifact_tokens(next_step);
    let required_anchors: Vec<String> = goal_evidence_anchors(next_step)
        .into_iter()
        .filter(|anchor| anchor.chars().count() >= 2 && !goal_is_generic_requirement_anchor(anchor))
        .collect();
    let clause_authorizes_all = |clause: &str| -> bool {
        let clause_lower = clause.to_lowercase();
        if actions
            .iter()
            .any(|action| !goal_clause_mentions_action(&clause_lower, action))
        {
            return false;
        }
        if artifacts
            .iter()
            .any(|artifact| !goal_contains_artifact(clause, artifact))
        {
            return false;
        }
        let clause_anchors = goal_evidence_anchors(clause);
        required_anchors
            .iter()
            .all(|anchor| clause_anchors.contains(anchor))
    };
    if !positive.iter().any(|clause| clause_authorizes_all(clause)) {
        return false;
    }
    if prohibitive.iter().any(|clause| {
        let clause_lower = clause.to_lowercase();
        if !actions
            .iter()
            .any(|action| goal_clause_mentions_action(&clause_lower, action))
        {
            return false;
        }
        if artifacts.is_empty() {
            return true;
        }
        artifacts
            .iter()
            .any(|artifact| goal_contains_artifact(clause, artifact))
    }) {
        return false;
    }
    if actions.is_empty() && required_anchors.is_empty() {
        let next_norm = goal_normalize_evidence(next_step);
        return next_norm.len() >= 2
            && positive
                .iter()
                .any(|clause| goal_normalize_evidence(clause).contains(&next_norm));
    }
    !actions.is_empty() || !required_anchors.is_empty()
}

fn goal_completed_covers_objective(objective: &str, completed: &[String]) -> bool {
    let fragments = goal_requirement_fragments(objective);
    !fragments.is_empty()
        && fragments.iter().all(|fragment| {
            completed
                .iter()
                .any(|item| goal_text_covers_requirement(fragment, item))
        })
}
fn goal_text_has_unfinished_marker(text: &str) -> bool {
    let lower = text.to_lowercase();
    let markers = [
        "待确认",
        "等待确认",
        "等待用户",
        "待用户",
        "尚未完成",
        "还未完成",
        "留待",
        "稍后继续",
        "待补充",
        "等待中",
        "进行中",
        "todo",
        "pending",
    ];
    for marker in markers {
        let mut from = 0usize;
        while let Some(pos) = lower[from..].find(marker) {
            let abs = from + pos;
            let prefix_start = lower[..abs]
                .char_indices()
                .rev()
                .take(4)
                .last()
                .map(|(index, _)| index)
                .unwrap_or(0);
            let prefix = &lower[prefix_start..abs];
            let negated = prefix.ends_with('无')
                || prefix.ends_with("没有")
                || prefix.ends_with("不存在")
                || prefix.ends_with("不是");
            if !negated {
                return true;
            }
            from = abs + marker.len();
        }
    }
    false
}

fn goal_message_relevant(snapshot: &GoalSnapshot, content: &str) -> bool {
    let content = content.trim();
    if content.is_empty() {
        return false;
    }
    let lower = content.to_lowercase();
    let objective_lower = snapshot.objective.to_lowercase();
    let trimmed = lower.trim_matches(|c: char| {
        matches!(
            c,
            '。' | '.' | '！' | '!' | '?' | '？' | ',' | '，' | ' ' | '\n' | '\t'
        )
    });
    // 只有完全重复目标文本或包含完整目标（且目标不是很短）才算相关；短词
    // 子串匹配（如目标含 write、消息只有 write）不得绕过泛化词过滤。
    if trimmed == objective_lower
        || (objective_lower.chars().count() >= 6 && lower.contains(&objective_lower))
    {
        return true;
    }
    const EXACT_ACKS: &[&str] = &[
        "继续",
        "接着",
        "开始",
        "推进",
        "确认",
        "好的",
        "可以",
        "同意",
        "执行",
        "下一步",
        "好",
        "嗯",
        "行",
        "ok",
        "okay",
        "yes",
        "continue",
        "go",
        "proceed",
        "next",
        "go on",
        "继续吧",
        "开始吧",
        "照做",
        "按计划",
        "确认继续",
        "好的继续",
        "继续推进",
        "继续执行",
        "下一步吧",
    ];
    if EXACT_ACKS.contains(&trimmed) {
        return true;
    }
    // 续跑前缀不再无条件放行：`continue explaining` 这类无关短句必须走到下面
    // 的任务锚点重合检查；显式续跑命令由 EXACT_ACKS 精确命中。
    let generic_anchors: &[&str] = &[
        "完成",
        "任务",
        "目标",
        "阶段",
        "进行",
        "处理",
        "一下",
        "帮我",
        "这个",
        "那个",
        "然后",
        "最后",
        "开始",
        "继续",
        "输出",
        "生成",
        "文件",
        "测试",
        "报告",
        "整理",
        "撰写",
        "核对",
        "待办",
        "迁移",
        "通过",
        "检查",
        "确认",
        "执行",
        "工作",
        "内容",
        "结果",
        "问题",
        "现在",
        "可以",
        "一个",
        "需要",
        "是否",
        "或者",
        "以及",
        "我们",
        "你们",
        "他们",
        "怎么",
        "如何",
        "the",
        "a",
        "an",
        "is",
        "are",
        "was",
        "were",
        "be",
        "am",
        "to",
        "of",
        "in",
        "on",
        "at",
        "for",
        "and",
        "or",
        "but",
        "with",
        "without",
        "from",
        "by",
        "as",
        "this",
        "that",
        "these",
        "those",
        "it",
        "its",
        "i",
        "you",
        "he",
        "she",
        "we",
        "they",
        "me",
        "him",
        "her",
        "us",
        "them",
        "my",
        "your",
        "his",
        "our",
        "their",
        "what",
        "when",
        "where",
        "why",
        "how",
        "who",
        "which",
        "do",
        "does",
        "did",
        "done",
        "can",
        "could",
        "will",
        "would",
        "should",
        "shall",
        "may",
        "might",
        "must",
        "have",
        "has",
        "had",
        "not",
        "no",
        "yes",
        "ok",
        "okay",
        "please",
        "about",
        "into",
        "over",
        "under",
        "after",
        "before",
        "then",
        "than",
        "so",
        "if",
        "else",
        "also",
        "just",
        "very",
        "more",
        "most",
        "some",
        "any",
        "all",
        "one",
        "two",
        "three",
        "write",
        "wrote",
        "writing",
        "written",
        "create",
        "created",
        "creating",
        "make",
        "made",
        "update",
        "updated",
        "updating",
        "delete",
        "deleted",
        "removing",
        "remove",
        "removed",
        "send",
        "sent",
        "sending",
        "read",
        "reading",
        "check",
        "checks",
        "checking",
        "fix",
        "fixes",
        "fixing",
        "run",
        "runs",
        "running",
        "build",
        "builds",
        "building",
        "explain",
        "help",
        "finish",
        "finished",
        "complete",
        "completed",
        "need",
        "want",
    ];
    let objective_anchors = goal_evidence_anchors(&snapshot.objective);
    let content_anchors = goal_evidence_anchors(content);
    objective_anchors.iter().any(|anchor| {
        content_anchors.contains(anchor)
            && anchor.chars().count() >= 2
            && !generic_anchors.contains(&anchor.as_str())
    })
}

fn absorb_effective_intent(effective: &mut String, interjections: &[String]) {
    for text in interjections {
        if text.trim().is_empty() {
            continue;
        }
        if !effective.is_empty() {
            effective.push('\n');
        }
        effective.push_str(text);
    }
}

/// 审计调用结果（区别于「审计给出的决策」：超时/失败/不可解析都不能当可继续）。
enum GoalAuditOutcome {
    Decision(GoalAuditDecision),
    Cancelled,
    TimedOut,
    Failed(String),
    Unparseable,
}

/// 目标审计相关的文本裁剪（按字符）。
fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect::<String>() + "…"
    }
}

/// 把已完成的阶段正文（若最终候选未包含）并入交付文本，避免暂停/阻塞/达成等
/// 所有终态分支丢掉前序阶段成果。
fn goal_append_stage_bodies(reply: &str, stages: &[String]) -> String {
    let mut delivery = reply.to_string();
    let mut prefix = String::new();
    for stage in stages {
        let clean = goal_sanitize_text(stage);
        if clean.is_empty() || delivery.contains(&clean) {
            continue;
        }
        prefix.push_str(&clean);
        prefix.push_str("\n\n---\n\n");
    }
    if !prefix.is_empty() {
        delivery = format!("{prefix}{delivery}");
    }
    delivery
}

/// 中间进度通知文案（走 intermediate 通道，不冒充用户输入）。
fn goal_progress_notice(decision: &GoalAuditDecision) -> String {
    let done = decision
        .completed
        .last()
        .map(|item| clip_chars(&goal_sanitize_text(item), 160))
        .unwrap_or_else(|| "阶段完成".to_string());
    let tail = decision
        .next_step
        .as_deref()
        .map(|next| format!("；下一步：{}", clip_chars(&goal_sanitize_text(next), 200)))
        .unwrap_or_default();
    format!("🎯 {done}{tail}")
}

/// 用户是否在目标里明确要求「每阶段等我确认」（例如“每阶段确认”“逐步确认”）。
/// 处理否定（“不用每阶段确认”）与“每一步”等说法。
fn goal_requires_stage_confirmation(objective: &str) -> bool {
    let lower = objective.to_lowercase();
    let negations = [
        "don't wait for my confirmation",
        "do not wait for my confirmation",
        "don't wait for confirmation",
        "do not wait for confirmation",
        "no need to confirm",
        "no need for confirmation",
        "without my confirmation",
        "without confirmation",
        "without waiting for confirmation",
        "don't ask for confirmation",
        "do not ask for confirmation",
        "don't pause for confirmation",
        "do not pause for confirmation",
        "不用每阶段确认",
        "无需每阶段确认",
        "不要每阶段确认",
        "不必每阶段确认",
        "不用逐步确认",
        "不需要确认",
        "不用确认",
        "不用等我",
        "无需等我",
        "不用等确认",
        "不要等我确认",
        "无需确认",
        "不必确认",
        "不用每步确认",
        "不用每一步确认",
        "无需逐步确认",
    ];
    if negations.iter().any(|phrase| lower.contains(phrase)) {
        return false;
    }
    let stage = [
        "每阶段",
        "每个阶段",
        "每一步",
        "每步",
        "每个步骤",
        "逐步",
        "分步",
        "逐阶段",
        "阶段确认",
        "每完成一个阶段",
        "每完成一步",
        "每次阶段",
        "each stage",
        "every stage",
        "each step",
        "every step",
        "each phase",
        "every phase",
        "stage by stage",
        "step by step",
        "after each stage",
        "after every stage",
    ]
    .iter()
    .any(|word| lower.contains(word));
    let confirm = [
        "确认",
        "等我",
        "我同意",
        "允许后",
        "批准",
        "过目",
        "confirmation",
        "confirm",
        "my approval",
        "wait for me",
        "wait for my",
        "before proceeding",
        "ask me before",
    ]
    .iter()
    .any(|word| lower.contains(word));
    stage && confirm
}

/// 用户本轮消息是否明确要求暂停/停止推进：按时间顺序解析指令，解释/问答行
/// 不改写暂停决定；只有显式的后续恢复（“继续/恢复”）或否定（“不用暂停”）才
/// 撤销此前的暂停，避免“先暂停，告诉我如何检查”被“如何”误判成不暂停。
fn user_message_pauses_goal(content: &str) -> bool {
    let normalized = content.replace(
        ['。', '！', '!', '.', '，', ',', '；', ';', '：', ':'],
        "\n",
    );
    let clauses: Vec<String> = normalized
        .lines()
        .map(|line| line.trim().to_lowercase())
        .filter(|line| !line.is_empty())
        .collect();
    if clauses.is_empty() {
        return false;
    }
    let mut paused = false;
    for lower in clauses {
        let trimmed_line = lower
            .trim_matches(|c: char| matches!(c, '。' | '.' | '！' | '!' | '，' | ',' | ' ' | '\t'));
        let pause_phrases = [
            "先暂停",
            "先停下",
            "先停止",
            "先停",
            "暂停一下",
            "暂停吧",
            "暂停当前",
            "暂停推进",
            "暂停自动",
            "暂停任务",
            "暂停",
            "停一下",
            "停下吧",
            "停下来",
            "停止当前",
            "停止自动",
            "停止吧",
            "停止",
            "停下",
            "先别继续",
            "不要继续",
            "别继续了",
            "不要自动推进",
            "stop now",
            "pause now",
            "stop",
            "pause",
        ];
        let starts_with_pause_imperative = {
            let stripped_once =
                trimmed_line.trim_start_matches(|c: char| matches!(c, '请' | '先' | ' ' | '\t'));
            let stripped = stripped_once.strip_prefix("麻烦").unwrap_or(stripped_once);
            let stripped = stripped.strip_prefix("帮我").unwrap_or(stripped);
            let stripped = stripped.trim_start();
            pause_phrases
                .iter()
                .any(|phrase| trimmed_line.starts_with(phrase) || stripped.starts_with(phrase))
        };
        let is_question = trimmed_line.contains('?')
            || trimmed_line.contains('？')
            || [
                "怎么",
                "如何",
                "为什么",
                "什么",
                "在哪",
                "是否",
                "能否",
                "能不能",
                "可不可以",
                "吗",
                "呢",
                "条件",
            ]
            .iter()
            .any(|word| trimmed_line.contains(word));
        // 显式暂停祈使后紧跟「并/然后 + 告诉我/说明如何/怎么恢复」的双重意图
        // 句（如“先暂停代码检查并告诉我如何恢复”）仍按暂停处理；这是唯一允许
        // 问句成分不压过暂停祈使的窄例外，避免把“暂停是否可行/需要什么条件”
        // 误当成暂停指令。正常用逗号分隔的写法会被切成两句分别判定。
        let pause_imperative_with_question_tail = starts_with_pause_imperative
            && [
                "并告诉我",
                "并说明",
                "然后告诉我",
                "然后再告诉我",
                "再告诉我",
                "并且告诉我",
            ]
            .iter()
            .any(|phrase| trimmed_line.contains(phrase))
            && (trimmed_line.contains("如何") || trimmed_line.contains("怎么"));
        // 完整疑问谓词（?/？/吗/呢/是否/什么/条件/怎么/如何…）必须先于否定与
        // 祈使分支判断：任何疑问句都不得暂停或撤销暂停，避免“不用暂停是否可行”
        // 清掉已暂停状态。
        if is_question && !pause_imperative_with_question_tail {
            continue;
        }
        let negations = [
            "不用暂停",
            "不要暂停",
            "别暂停",
            "不用停止",
            "不要停止",
            "别停止",
            "无需暂停",
            "不用停",
            "别停",
            "不要停",
            "无须暂停",
            "不暂停",
            "don't pause",
            "do not pause",
            "don't stop",
            "do not stop",
        ];
        if negations.iter().any(|phrase| lower.contains(phrase)) {
            paused = false;
            continue;
        }
        // 显式暂停祈使优先：即使同一句后面接着“告诉我如何恢复”，仍视为暂停。
        if starts_with_pause_imperative {
            paused = true;
            continue;
        }
        if is_question {
            // 解释/提问行不得改写暂停状态（尤其不得用“继续…条件？”撤销暂停）。
            continue;
        }
        if is_unambiguous_resume_clause(trimmed_line) {
            paused = false;
            continue;
        }
        let explicit_pause = pause_phrases
            .iter()
            .filter(|phrase| !matches!(**phrase, "暂停" | "停止" | "停下" | "pause" | "stop"))
            .any(|phrase| lower.contains(phrase));
        if explicit_pause {
            paused = true;
            continue;
        }
        if pause_phrases.iter().any(|phrase| lower == *phrase) {
            paused = true;
            continue;
        }
        let tokens: Vec<&str> = lower
            .split(|c: char| c.is_whitespace() || matches!(c, '：' | ':' | '；' | ';' | '、'))
            .collect();
        if tokens
            .iter()
            .any(|token| matches!(*token, "暂停" | "停止" | "停下" | "pause" | "stop"))
        {
            paused = true;
        }
    }
    paused
}

/// 只接受明确的肯定式恢复指令（整句或“继续+少量填充词”）；带问题/条件/新任务
/// 内容的从句（如“继续需要什么条件？”“继续代码检查”）不算恢复。
fn is_unambiguous_resume_clause(trimmed_line: &str) -> bool {
    let trimmed = trimmed_line.trim_matches(|c: char| {
        matches!(
            c,
            '。' | '.' | '！' | '!' | '，' | ',' | ' ' | '\t' | '？' | '?'
        )
    });
    const EXACT: &[&str] = &[
        "继续",
        "继续吧",
        "继续推进",
        "继续执行",
        "继续下一步",
        "继续任务",
        "继续目标",
        "请继续",
        "请继续吧",
        "请继续执行",
        "请继续推进",
        "开始",
        "开始吧",
        "恢复",
        "恢复吧",
        "恢复执行",
        "恢复推进",
        "接着",
        "接着吧",
        "接着执行",
        "continue",
        "proceed",
        "go on",
        "resume",
        "please continue",
        "continue please",
        "proceed please",
    ];
    if EXACT.contains(&trimmed) {
        return true;
    }
    for prefix in [
        "继续", "恢复", "接着", "continue", "proceed", "resume", "go on",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let rest = rest.trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '，' | ',' | '：' | ':' | '！' | '!' | '。' | '.')
            });
            let rest = rest.trim_end_matches(|c: char| {
                c.is_whitespace() || matches!(c, '吧' | '了' | '啊' | '呀')
            });
            if rest.is_empty()
                || matches!(
                    rest,
                    "吧" | "了"
                        | "执行"
                        | "推进"
                        | "任务"
                        | "目标"
                        | "下一步"
                        | "please"
                        | "now"
                        | "execution"
                        | "next"
                        | "the task"
                        | "the goal"
                )
            {
                return true;
            }
        }
    }
    false
}

/// 用户是否显式撤销了“每阶段等我确认”的要求。
fn goal_confirmation_revoked(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "don't wait for my confirmation",
        "do not wait for my confirmation",
        "don't wait for confirmation",
        "do not wait for confirmation",
        "no need to confirm",
        "no need for confirmation",
        "without my confirmation",
        "without confirmation",
        "without waiting for confirmation",
        "don't ask for confirmation",
        "do not ask for confirmation",
        "don't pause for confirmation",
        "do not pause for confirmation",
        "不用每阶段确认",
        "无需每阶段确认",
        "不要每阶段确认",
        "不必每阶段确认",
        "不用逐步确认",
        "不需要确认",
        "不用确认",
        "不用等我",
        "无需等我",
        "不用等确认",
        "不要等我确认",
        "无需确认",
        "不必确认",
        "不用每步确认",
        "不用每一步确认",
        "无需逐步确认",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

fn goal_confirmation_scope_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "每阶段",
        "每个阶段",
        "每一步",
        "每步",
        "每个步骤",
        "逐步确认",
        "分步确认",
        "逐阶段",
        "阶段确认",
        "这个目标",
        "本次目标",
        "当前目标",
        "会话目标",
        "后续阶段",
        "下一阶段",
        "剩余阶段",
        "自动推进",
        "each stage",
        "every stage",
        "each step",
        "every step",
        "each phase",
        "every phase",
        "stage by stage",
        "step by step",
        "this goal",
        "current goal",
        "active goal",
        "session goal",
        "auto-advance",
        "automatic continuation",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

/// 纯确认指令（如“不用确认了”）：去掉撤销短语与填充词后不剩其他请求内容；
/// 带无关任务的消息（“查一下天气，不用确认”）不算适用，避免误改目标策略。
fn goal_confirmation_pure_command(text: &str) -> bool {
    let mut cleaned = text
        .to_lowercase()
        .trim_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '。' | '.' | '！' | '!' | '，' | ',' | '；' | ';' | '：' | ':' | '？' | '?'
                )
        })
        .to_string();
    if !goal_confirmation_revoked(&cleaned) {
        return false;
    }
    for phrase in [
        "don't wait for my confirmation",
        "do not wait for my confirmation",
        "don't wait for confirmation",
        "do not wait for confirmation",
        "no need to confirm",
        "no need for confirmation",
        "without my confirmation",
        "without confirmation",
        "without waiting for confirmation",
        "don't ask for confirmation",
        "do not ask for confirmation",
        "不用每阶段确认",
        "无需每阶段确认",
        "不要每阶段确认",
        "不必每阶段确认",
        "不用逐步确认",
        "不需要确认",
        "不用确认",
        "不用等我确认",
        "不要等我确认",
        "不用等我",
        "无需等我",
        "不用等确认",
        "无需确认",
        "不必确认",
        "不用每步确认",
        "不用每一步确认",
        "无需逐步确认",
    ] {
        cleaned = cleaned.replace(phrase, "");
    }
    for filler in [
        "了", "吧", "啊", "呀", "呢", "请", "那", "就", "都", "先", "以后", "之后", "后续", "默认",
        "自动", "目标", "阶段", "步骤", "任务", "还", "再", "也", "可以",
    ] {
        cleaned = cleaned.replace(filler, "");
    }
    cleaned.chars().all(|c| {
        c.is_whitespace() || matches!(c, '。' | '.' | '！' | '!' | '，' | ',' | '；' | ';')
    })
}

/// 询问句/疑问句不得改变持久化确认策略（`这个目标自动推进不用确认吗？` 是在
/// 提问，不是命令；否定祈使 `Do not wait for confirmation.` 仍按命令处理）。
fn goal_confirmation_is_question(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower.ends_with('?') || lower.ends_with('？') {
        return true;
    }
    if lower.contains('吗')
        || lower.contains("是否")
        || lower.contains("要不要")
        || lower.contains("能不能")
        || lower.contains("会不会")
        || lower.contains("可以吗")
    {
        return true;
    }
    let first_word = lower
        .split(|c: char| !c.is_ascii_alphabetic())
        .find(|word| !word.is_empty())
        .unwrap_or("");
    let negative_imperative = lower.starts_with("do not ")
        || lower.starts_with("don't ")
        || lower.starts_with("does not ");
    !negative_imperative
        && matches!(
            first_word,
            "do" | "does"
                | "did"
                | "is"
                | "are"
                | "was"
                | "were"
                | "can"
                | "could"
                | "should"
                | "would"
                | "will"
                | "shall"
                | "may"
                | "might"
                | "have"
                | "has"
                | "what"
                | "how"
                | "why"
                | "when"
                | "where"
                | "who"
                | "which"
        )
}

fn goal_confirmation_instruction_applicable(snapshot: &GoalSnapshot, text: &str) -> bool {
    if !goal_confirmation_revoked(text) && !goal_requires_stage_confirmation(text) {
        return false;
    }
    if goal_confirmation_is_question(text) {
        return false;
    }
    // 只有明确指向阶段确认/当前目标的指令或纯确认命令才改持久化策略；
    // 不能因为与目标共享某个泛词（或“以后”这类时间词）就误改。
    let _ = snapshot;
    goal_confirmation_scope_text(text) || goal_confirmation_pure_command(text)
}

/// 文档扩展名集合（交付物索引收录范围，与桌面文档浏览器一致）。
fn is_document_deliverable_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "markdown"
            | "txt"
            | "csv"
            | "tsv"
            | "json"
            | "jsonl"
            | "html"
            | "htm"
            | "pdf"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "rtf"
    )
}

fn document_ext_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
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

fn runtime_is_redirect_meta(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

fn runtime_host_rel_string(rel: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        let text = rel.to_str()?.replace('\\', "/");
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

fn runtime_rel_under(root: &Path, full: &Path) -> Option<String> {
    runtime_host_rel_string(full.strip_prefix(root).ok()?)
}

/// 词法剥离授权根前缀（Windows 统一 verbatim/普通路径与大小写；不访问文件系统；
/// 拒绝 `..` 等越界分量）。
fn runtime_strip_root_lexical(path: &Path, root: &Path) -> Option<String> {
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
        if Path::new(rel).components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return None;
        }
        Some(rel.replace('\\', "/"))
    }
    #[cfg(not(windows))]
    {
        let rel = path.strip_prefix(root).ok()?;
        if rel.as_os_str().is_empty()
            || rel.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return None;
        }
        runtime_host_rel_string(rel)
    }
}

fn path_has_redirect_between(root: &Path, target: &Path) -> bool {
    let Some(rel) = runtime_strip_root_lexical(target, root) else {
        return true;
    };
    let mut cur = root.to_path_buf();
    for component in Path::new(&rel).components() {
        cur.push(component);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if runtime_is_redirect_meta(&meta) => return true,
            Ok(_) => {}
            Err(_) => return true,
        }
    }
    false
}

fn is_internal_document_rel(rel: &str) -> bool {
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
        return !segments
            .iter()
            .skip(2)
            .any(|segment| DOCUMENT_OUTPUT_DIRS.contains(segment));
    }
    // 目录启发式只用于发现（is_registered_document_rel 仍要求输出位置）；显式
    // 文件工具写入/checkpoint 验证过的项目根 sales.json 等 JSON 交付物不得被这里
    // 一刀切排除（已知配置文件已在上面按名称排除）。
    false
}

/// 是否为约定的输出目录位置（根级输出目录，或 `skills/<技能>/<输出目录>/...`）。
/// 不能是路径里任意一段叫 reports/output：`notes/reports/private.md` 不在输出位置。
fn is_output_dir_rel(rel: &str) -> bool {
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

/// 已验证的显式生成（文件工具 write/edit/delete 或 checkpoint）可登记的交付物：
/// 只排除内部/配置路径与非法扩展名，不要求落在约定输出目录（如项目根 proposal.docx）。
fn is_deliverable_rel_anywhere(rel: &str) -> bool {
    !is_internal_document_rel(rel) && is_document_deliverable_ext(&document_ext_lower(rel))
}

/// 启发式发现（历史文本提及、目录扫描）只接受约定输出位置。
fn is_registered_document_rel(rel: &str) -> bool {
    is_deliverable_rel_anywhere(rel) && is_output_dir_rel(rel)
}

fn runtime_workspace_roots(layout: &Layout) -> (PathBuf, Option<PathBuf>) {
    let storage_root = layout
        .base
        .canonicalize()
        .unwrap_or_else(|_| layout.base.clone());
    let project_root = rclaw_tools::access::current_turn_cwd()
        .and_then(|cwd| cwd.canonicalize().ok())
        .filter(|root| *root != storage_root);
    (storage_root, project_root)
}

fn runtime_roots_list(
    storage_root: PathBuf,
    project_root: Option<PathBuf>,
) -> Vec<(PathBuf, String)> {
    let mut roots = Vec::new();
    if let Some(project) = project_root {
        let key = project.to_string_lossy().into_owned();
        roots.push((project, key));
    }
    let storage_key = storage_root.to_string_lossy().into_owned();
    if !roots.iter().any(|(_, key)| key == &storage_key) {
        roots.push((storage_root, storage_key));
    }
    roots
}

fn resolve_tool_candidate(raw: &str, turn_base: &Path, storage_mode: bool) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() || path.starts_with(turn_base) {
        return path.to_path_buf();
    }
    if storage_mode
        && turn_base
            .file_name()
            .is_some_and(|name| path.starts_with(name))
    {
        if let Some(parent) = turn_base.parent() {
            if !parent.as_os_str().is_empty() {
                return parent.join(path);
            }
        }
    }
    turn_base.join(path)
}

fn lexical_rel_under(root: &Path, joined: &Path) -> Option<String> {
    let full = if joined.is_absolute() {
        joined.to_path_buf()
    } else {
        root.join(joined)
    };
    let mut normalized = PathBuf::new();
    for component in full.components() {
        use std::path::Component;
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let rel = runtime_strip_root_lexical(&normalized, root)?;
    if rel.is_empty() || rel.split('/').any(|segment| segment == "..") {
        return None;
    }
    Some(rel)
}

fn verified_runtime_facts(canon: &Path, root: &Path) -> Option<(String, i64, i64, String)> {
    if !canon.starts_with(root) || path_has_redirect_between(root, canon) {
        return None;
    }
    let mut file = rclaw_tools::files::open_regular_file(canon).ok()?;
    let identity = rclaw_store::document::file_object_identity_from_handle(&file);
    if identity.is_empty() {
        return None;
    }
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified_at = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total: i64 = 0;
    loop {
        let read = match std::io::Read::read(&mut file, &mut buffer) {
            Ok(read) => read,
            Err(_) => return None,
        };
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as i64);
        sha2::Digest::update(&mut hasher, &buffer[..read]);
    }
    let version: String = sha2::Digest::finalize(hasher)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some((version, total, modified_at, identity))
}

/// 延迟登记前核对磁盘当前文件仍是工具回执捕获的同一对象与版本。
fn turn_effect_still_current(path: &Path, identity: &str, version: &str) -> bool {
    let Ok(mut file) = rclaw_tools::files::open_regular_file(path) else {
        return false;
    };
    let actual_identity = rclaw_store::document::file_object_identity_from_handle(&file);
    if actual_identity.is_empty() || actual_identity != identity {
        return false;
    }
    let meta = match file.metadata() {
        Ok(meta) if meta.is_file() => meta,
        _ => return false,
    };
    let _ = meta;
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match std::io::Read::read(&mut file, &mut buffer) {
            Ok(0) => break,
            Ok(read) => sha2::Digest::update(&mut hasher, &buffer[..read]),
            Err(_) => return false,
        }
    }
    let digest: String = sha2::Digest::finalize(hasher)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    digest == version.trim().to_ascii_lowercase()
}

/// 把本轮成功 write/edit/delete 的文件登记进内置文档索引（docs/document-browser-design.md）。
/// 解析失败/不在授权根/内部路径/普通项目文件一律静默跳过（索引是附加能力）。
#[allow(clippy::too_many_arguments)]
async fn register_turn_document_deliverables(
    session: &SessionStore,
    layout: &Layout,
    channel: &str,
    chat_id: &str,
    record_id: Option<i64>,
    assistant_id: i64,
    calls: &[rclaw_core::ToolCall],
    result: &Message,
    tool_metadata: &[Option<serde_json::Value>],
) {
    if calls.is_empty() {
        return;
    }
    let (turn_base, storage_mode) = match rclaw_tools::access::current_turn_workspace() {
        rclaw_tools::access::TurnWorkspace::Project(cwd) => (cwd, false),
        rclaw_tools::access::TurnWorkspace::Storage => (layout.base.clone(), true),
        rclaw_tools::access::TurnWorkspace::Unavailable(_) => return,
    };
    let (storage_root, project_root) = runtime_workspace_roots(layout);
    let roots = runtime_roots_list(storage_root, project_root);
    let blocks: Vec<(&str, bool)> = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => Some((content.as_str(), *is_error)),
            _ => None,
        })
        .collect();
    let documents = session.documents();
    for (index, (call, (_, is_error))) in calls.iter().zip(blocks.iter()).enumerate() {
        if *is_error || !matches!(call.name.as_str(), "write" | "edit" | "delete") {
            continue;
        }
        if call.name == "delete" {
            let Some(raw_path) =
                serde_json::from_str::<Value>(&call.input)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("path")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
            else {
                continue;
            };
            // 删除工具在删除前捕获的对象身份：延迟登记时只墓碑化同一对象对应的
            // 旧记录，同路径后来重建的新文档（不同身份/ID）绝不被误删。
            let Some(effect) = tool_metadata
                .get(index)
                .and_then(|value| value.as_ref())
                .and_then(Value::as_object)
            else {
                continue;
            };
            let Some(meta_path) = effect.get("path").and_then(Value::as_str) else {
                continue;
            };
            let Some(before_identity) = effect
                .get("before_identity")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            else {
                continue;
            };
            let joined = resolve_tool_candidate(meta_path, &turn_base, storage_mode);
            let lock = rclaw_tools::files::workspace_file_mutation_lock(meta_path);
            let _guard = lock.lock().await;
            // 文件已被删除，按词法规范路径定位旧登记并移入墓碑（不重建 / 不复用旧 ID）。
            for (root, root_key) in &roots {
                let Some(rel) = lexical_rel_under(root, &joined) else {
                    continue;
                };
                if !is_deliverable_rel_anywhere(&rel) {
                    continue;
                }
                if let Ok(Some(existing)) = documents.find_by_path(root_key, &rel) {
                    if existing.file_identity == before_identity {
                        if let Err(error) = documents.tombstone_if_identity(&existing) {
                            tracing::warn!("删除交付物墓碑化失败（{rel}）: {error}");
                        }
                    }
                }
                break;
            }
            let _ = raw_path;
            continue;
        }
        // write/edit：只信工具在持有路径锁期间捕获并在 ToolResult.metadata 返回的
        // 写前/写后身份、摘要与大小；不在整批结束/落库后再重开 pathname 取事实。
        let Some(effect) = tool_metadata
            .get(index)
            .and_then(|value| value.as_ref())
            .and_then(Value::as_object)
        else {
            continue;
        };
        let Some(meta_path) = effect.get("path").and_then(Value::as_str) else {
            continue;
        };
        let Some(version) = effect.get("version").and_then(Value::as_str) else {
            continue;
        };
        let Some(size) = effect.get("size").and_then(Value::as_i64) else {
            continue;
        };
        let Some(modified_at) = effect.get("modified_at").and_then(Value::as_i64) else {
            continue;
        };
        let Some(identity) = effect
            .get("identity")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        else {
            continue;
        };
        let before_identity = effect
            .get("before_identity")
            .and_then(Value::as_str)
            .unwrap_or("");
        if version.trim().is_empty() {
            continue;
        }
        let joined = resolve_tool_candidate(meta_path, &turn_base, storage_mode);
        let Some((root, root_key, rel)) = roots.iter().find_map(|(root, key)| {
            let rel = lexical_rel_under(root, &joined)?;
            if !is_deliverable_rel_anywhere(&rel) {
                return None;
            }
            Some((root.clone(), key.clone(), rel))
        }) else {
            continue;
        };
        let name = Path::new(meta_path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| rel.clone());
        let origin = rclaw_store::document::NewDocumentOrigin::conversation(
            channel,
            chat_id,
            record_id,
            Some(assistant_id),
        );
        // 延迟登记前重新拿同一把路径锁并核对当前磁盘对象仍是本次写入捕获的
        // 身份与版本；若期间又被其它回合/进程改写，直接跳过登记，绝不把旧回执
        // 覆盖到新文档记录上。
        let lock = rclaw_tools::files::workspace_file_mutation_lock(meta_path);
        let _guard = lock.lock().await;
        if !turn_effect_still_current(Path::new(meta_path), identity, version) {
            continue;
        }
        {
            let producer_key = format!("{}\u{0}{version}", root.join(&rel).to_string_lossy());
            let producers =
                OUTPUT_PRODUCER_LOCK.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
            producers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(producer_key, (channel.to_string(), chat_id.to_string()));
        }
        // 可信写入路径：仅在写前对象身份确为该可用记录时刷新既有记录；创建/
        // 重建成新对象时返回 false，改走带已验证身份的普通登记分配新 ID。
        match documents.update_trusted_existing(
            &root_key,
            &rel,
            size,
            version,
            modified_at,
            before_identity,
            identity,
            Some(&origin),
        ) {
            Ok(true) => {}
            Ok(false) => {
                if let Err(error) = documents.upsert_file_with_identity(
                    &root_key,
                    &rel,
                    &name,
                    &document_ext_lower(&rel),
                    size,
                    version,
                    modified_at,
                    identity,
                    Some(&origin),
                    true,
                ) {
                    tracing::warn!("交付物登记失败（{rel}）: {error}");
                }
            }
            Err(error) => tracing::warn!("交付物身份刷新失败（{rel}）: {error}"),
        }
    }
}

fn path_modified_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn normalize_document_candidate(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() || s.len() > 4096 || s.contains('\n') || s.contains('\r') {
        return None;
    }
    s = s.trim_matches(|c: char| {
        matches!(
            c,
            '<' | '>' | '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '“' | '”'
        )
    });
    if let Some(rest) = s.strip_prefix("file://") {
        s = rest;
    }
    if s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("mailto:")
        || s.starts_with("data:")
        || s.contains("://")
    {
        return None;
    }
    if let Some((head, tail)) = s.split_once(char::is_whitespace) {
        let tail = tail.trim_start();
        if tail.starts_with('"') || tail.starts_with('\'') {
            s = head;
        }
    }
    let s =
        s.trim_end_matches(|c: char| matches!(c, ',' | ';' | ')' | ']' | '}' | '。' | '，' | '；'));
    let s = s.strip_prefix("./").unwrap_or(s);
    if s.is_empty() || !is_document_deliverable_ext(&document_ext_lower(s)) {
        return None;
    }
    Some(s.to_string())
}

fn extract_document_path_candidates(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |raw: &str| {
        if let Some(path) = normalize_document_candidate(raw) {
            if !out.iter().any(|existing| existing == &path) {
                out.push(path);
            }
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

fn collect_known_output_dirs(turn_base: &Path, layout_base: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut add_base = |base: &Path| {
        for dir in ["output", "exports", "reports"] {
            let candidate = base.join(dir);
            if candidate.is_dir() && !path_has_redirect_between(base, &candidate) {
                dirs.push(candidate);
            }
        }
        let skills = base.join("skills");
        if skills.is_dir() && !path_has_redirect_between(base, &skills) {
            if let Ok(entries) = std::fs::read_dir(&skills) {
                for entry in entries.flatten() {
                    let skill_dir = entry.path();
                    let Ok(meta) = std::fs::symlink_metadata(&skill_dir) else {
                        continue;
                    };
                    if runtime_is_redirect_meta(&meta) || !meta.is_dir() {
                        continue;
                    }
                    for dir in DOCUMENT_OUTPUT_DIRS {
                        let candidate = skill_dir.join(dir);
                        if candidate.is_dir() && !path_has_redirect_between(base, &candidate) {
                            dirs.push(candidate);
                        }
                    }
                }
            }
        }
    };
    add_base(turn_base);
    if layout_base != turn_base {
        add_base(layout_base);
    }
    dirs
}

fn walk_output_files(dirs: &[PathBuf], mut visit: impl FnMut(&Path, &std::fs::Metadata)) {
    let mut stack: Vec<(PathBuf, usize)> = dirs.iter().map(|dir| (dir.clone(), 0)).collect();
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 6 || visited > 5000 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 5000 {
                break;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if runtime_is_redirect_meta(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push((path, depth + 1));
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if !is_document_deliverable_ext(&document_ext_lower(&path.to_string_lossy())) {
                continue;
            }
            visit(&path, &meta);
        }
    }
}

fn snapshot_output_files(dirs: &[PathBuf]) -> HashMap<String, (i64, i64)> {
    let mut out = HashMap::new();
    walk_output_files(dirs, |path, meta| {
        let key = path.to_string_lossy().into_owned();
        out.insert(key, (path_modified_ms(meta), meta.len() as i64));
    });
    out
}

fn collect_changed_output_files(
    dirs: &[PathBuf],
    before: &HashMap<String, (i64, i64)>,
    threshold_ms: i64,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_output_files(dirs, |path, meta| {
        if out.len() >= 200 {
            return;
        }
        let key = path.to_string_lossy().into_owned();
        let stamp = (path_modified_ms(meta), meta.len() as i64);
        let changed = match before.get(&key) {
            Some(previous) => *previous != stamp,
            None => stamp.0 >= threshold_ms.saturating_sub(1000),
        };
        if changed {
            out.push(path.to_path_buf());
        }
    });
    out
}

fn tauri_rt_spawn_blocking(task: impl FnOnce() + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(task);
    } else {
        std::thread::spawn(task);
    }
}

static OUTPUT_CLAIM_LOCK: std::sync::OnceLock<std::sync::Mutex<HashMap<String, u64>>> =
    std::sync::OnceLock::new();
static OUTPUT_CLAIM_TURN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
/// 已确认生产者（文件工具 write/edit 写入的 路径\0版本 → (channel, chat)）：
/// 并发回合的最终链接补录据此拒绝把别人产出的文件版本抢绑为自己的来源。
static OUTPUT_PRODUCER_LOCK: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, (String, String)>>,
> = std::sync::OnceLock::new();

/// 本轮结束时的交付物补录（write/edit 之外的脚本/技能/工作流产物）：只认「本轮前后
/// 输出目录差异 + 最终交付链接」且落在授权根内的普通文件；并发轮次先占者绑定会话，
/// 后来者只更新文件事实不抢来源。
#[allow(clippy::too_many_arguments)]
fn register_turn_document_outputs(
    session: &SessionStore,
    layout: &Layout,
    turn_base: PathBuf,
    roots: Vec<(PathBuf, String)>,
    channel: &str,
    chat_id: &str,
    record_id: Option<i64>,
    text: &str,
    turn_started_ms: i64,
    output_before: &HashMap<String, (i64, i64)>,
) {
    if text.trim().is_empty() {
        return;
    }
    let threshold = turn_started_ms;
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut mentioned_keys: HashSet<String> = HashSet::new();
    for raw in extract_document_path_candidates(text) {
        use std::path::Component;
        // 模型生成的路径在触碰文件系统前先做词法收窄：拒绝网络/UNC 路径、父目录
        // 穿越与未落在授权根内的绝对路径（Windows 上避免触发远端文件系统访问）。
        if raw.starts_with("//") || raw.starts_with("\\\\") {
            continue;
        }
        let model_path = PathBuf::from(&raw);
        let mut options: Vec<(PathBuf, PathBuf)> = Vec::new();
        if model_path.is_absolute() {
            if model_path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            {
                continue;
            }
            for (root, _) in &roots {
                if runtime_strip_root_lexical(&model_path, root).is_some()
                    && !path_has_redirect_between(root, &model_path)
                {
                    options.push((model_path.clone(), root.clone()));
                    break;
                }
            }
        } else {
            if model_path.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }) {
                continue;
            }
            let mut bases = vec![turn_base.clone()];
            if layout.base != turn_base {
                bases.push(layout.base.clone());
            }
            for base in bases {
                let joined = base.join(&model_path);
                for (root, _) in &roots {
                    if runtime_strip_root_lexical(&joined, root).is_some()
                        && !path_has_redirect_between(root, &joined)
                    {
                        options.push((joined, root.clone()));
                        break;
                    }
                }
            }
        }
        let mut chosen: Option<(PathBuf, PathBuf)> = None;
        for (candidate, root) in options {
            if candidate.exists() {
                chosen = Some((candidate, root));
                break;
            }
        }
        if let Some((candidate, _root)) = chosen {
            if let Ok(canon) = candidate.canonicalize() {
                mentioned_keys.insert(canon.to_string_lossy().into_owned());
                candidates.push(canon);
            }
        }
    }
    let dirs = collect_known_output_dirs(&turn_base, &layout.base);
    candidates.extend(collect_changed_output_files(
        &dirs,
        output_before,
        threshold,
    ));
    let turn_claim_id = OUTPUT_CLAIM_TURN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let claim_lock = OUTPUT_CLAIM_LOCK.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut seen = HashSet::new();
    let mut claimed_by_turn: Vec<String> = Vec::new();
    for path in candidates {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if runtime_is_redirect_meta(&meta) || !meta.is_file() {
            continue;
        }
        // 证据门槛：文件必须在本轮开始后有真实写入（或相对本轮前快照发生变化）。
        let key_before = path.to_string_lossy().into_owned();
        let stamp = (path_modified_ms(&meta), meta.len() as i64);
        let evidence = match output_before.get(&key_before) {
            Some(previous) => *previous != stamp,
            None => stamp.0 >= threshold.saturating_sub(1000),
        };
        if !evidence {
            continue;
        }
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        let key = canon.to_string_lossy().into_owned();
        if !seen.insert(key.clone()) {
            continue;
        }
        let Some((root, root_key)) = roots
            .iter()
            .find_map(|(root, key)| canon.starts_with(root).then(|| (root.clone(), key.clone())))
        else {
            continue;
        };
        let Some(rel) = runtime_rel_under(&root, &canon) else {
            continue;
        };
        if !is_registered_document_rel(&rel) {
            continue;
        }
        let path_lock = rclaw_tools::files::workspace_file_mutation_lock(&canon.to_string_lossy());
        let _path_guard = path_lock.blocking_lock();
        let Some((version, size, modified_at, observed_identity)) =
            verified_runtime_facts(&canon, &root)
        else {
            continue;
        };
        // 只有最终交付正文明确链接到该文件才具备来源归属证据；同时按
        // (路径, 版本) 占位，避免并发轮次互相认领或永久锁死后续新版本。
        let claim_key = format!("{key}\u{0}{version}");
        let owned_by_this_turn = {
            let mut claims = claim_lock.lock().unwrap_or_else(|e| e.into_inner());
            match claims.get(&claim_key) {
                Some(existing) if *existing != turn_claim_id => false,
                _ => {
                    claims.insert(claim_key.clone(), turn_claim_id);
                    claimed_by_turn.push(claim_key.clone());
                    true
                }
            }
        };
        let existing_before = session
            .documents()
            .find_by_path(&root_key, &rel)
            .ok()
            .flatten();
        let existing_has_current_origin = existing_before.as_ref().is_some_and(|doc| {
            doc.version == version
                && (doc.file_identity.is_empty() || doc.file_identity == observed_identity)
                && session
                    .documents()
                    .list_origins(&doc.doc_id)
                    .map(|origins| !origins.is_empty())
                    .unwrap_or(false)
        });
        let name = canon
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| rel.clone());
        // 生产者归属：优先看可信写入登记；没有则查写入该版本的 write/edit
        // checkpoint（文件工具产出）。若版本由别的会话产出，本回合即使最终文本
        // 链接了它也不得抢绑来源（避免并发回合互相认领）。
        let producer_key = format!("{}\u{0}{version}", canon.to_string_lossy());
        let registered_producer = OUTPUT_PRODUCER_LOCK
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&producer_key)
            .cloned();
        let producer = match registered_producer {
            Some(producer) => Some(producer),
            None => session
                .checkpoint_producer_for_version(&version, &root_key, &rel, record_id)
                .ok()
                .flatten(),
        };
        // 无生产回执/checkpoint 归属的并发脚本变更（producer=None）不归属任何
        // 回合：只有明确由本会话 write/edit 产出（producer=当前 channel/chat）的
        // 版本才允许最终文本链接补录来源，避免重叠回合抢占真实生产者的文件。
        let producer_matches_this_turn =
            producer
                .as_ref()
                .is_some_and(|(producer_channel, producer_chat)| {
                    producer_channel == channel && producer_chat == chat_id
                });
        let origin = (owned_by_this_turn
            && mentioned_keys.contains(&key)
            && !existing_has_current_origin
            && producer_matches_this_turn)
            .then(|| {
                rclaw_store::document::NewDocumentOrigin::conversation(
                    channel, chat_id, record_id, None,
                )
            });
        if let Some(origin) = origin.as_ref() {
            let _ = session.documents().upsert_file_with_identity(
                &root_key,
                &rel,
                &name,
                &document_ext_lower(&rel),
                size,
                &version,
                modified_at,
                &observed_identity,
                Some(origin),
                true,
            );
        } else {
            // 无明确交付链接/非本次来源：只更新文件事实，不赋予来源（保留已有来源）。
            let _ = session.documents().upsert_file_with_identity(
                &root_key,
                &rel,
                &name,
                &document_ext_lower(&rel),
                size,
                &version,
                modified_at,
                &observed_identity,
                None,
                true,
            );
        }
    }
    // 本 turn 的占位释放：后续 turn 可重新认领该文件，避免 first-claim 永久锁死。
    {
        let mut claims = claim_lock.lock().unwrap_or_else(|e| e.into_inner());
        for key in claimed_by_turn {
            if claims.get(&key) == Some(&turn_claim_id) {
                claims.remove(&key);
            }
        }
    }
}

/// 阻塞/审计失败时附在交付正文后的目标状态说明（保留目标并说明原因）。
fn compose_goal_pause_note(
    progress: &GoalTurnProgress,
    decision: Option<&GoalAuditDecision>,
    extra_reason: &str,
) -> String {
    let mut lines = vec!["🎯 目标仍在进行中（自动推进已暂停）".to_string()];
    if !progress.completed.is_empty() {
        let items: Vec<String> = progress
            .completed
            .iter()
            .map(|item| goal_sanitize_text(item))
            .filter(|item| !item.is_empty())
            .collect();
        if !items.is_empty() {
            lines.push(format!("已完成：{}", items.join("；")));
        }
    }
    if let Some(decision) = decision {
        let remaining: Vec<String> = decision
            .remaining
            .iter()
            .map(|item| goal_sanitize_text(item))
            .filter(|item| !item.is_empty())
            .collect();
        if !remaining.is_empty() {
            lines.push(format!("待办/阻塞：{}", remaining.join("；")));
        }
        if let Some(next) = &decision.next_step {
            let next = goal_sanitize_text(next);
            if !next.is_empty() {
                lines.push(format!("下一项：{next}"));
            }
        }
        let reason = goal_sanitize_text(&decision.reason);
        if !reason.is_empty() {
            lines.push(format!("原因：{reason}"));
        }
    }
    let extra_reason = goal_sanitize_text(extra_reason);
    if !extra_reason.is_empty() {
        lines.push(format!("说明：{extra_reason}"));
    }
    lines.push("可继续发消息推进，或 /goal clear 收尾。".to_string());
    lines.join("\n")
}

/// 完成闸门拒绝预算耗尽时的收尾形态（方案 B）。
///
/// 有非空候选回复 → 「顶部验证警告 + 回复原文」投递（first = final_text，second =
/// llm_error，两者并存：内容走出站、记账走失败）；候选为空/纯空白（如质量闸门
/// 用户轮终态回复的统一构造（r8 P1）：带原提交的 client_ref——同键换代后送达的
/// 旧轮次终态被前端按代次过滤丢弃，不再写进新代转录或误结算新轮次。cron 轮没有
/// 提交关联（桌面端也不按 client_ref 结算 cron 终态），保持不带。
fn final_reply_msg(msg: &BusMessage, text: String) -> BusMessage {
    let mut message = BusMessage::new(msg.channel.clone(), msg.chat_id.clone(), text);
    if !msg.is_cron_task() {
        if let Some(client_ref) = msg.client_ref() {
            message = message.with_client_ref(client_ref.to_string());
        }
    }
    message
}

fn fnv1a_hex(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// 为失败消息生成可重试的提交身份键（只含安全字符；与客户提交关联绑定）。
fn pending_unsaved_key(
    role: &str,
    channel: &str,
    chat_id: &str,
    client_ref: Option<&str>,
) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seed = format!(
        "{channel}\u{0}{chat_id}\u{0}{}\u{0}{}",
        client_ref.unwrap_or(""),
        chrono::Utc::now().timestamp_millis()
    );
    format!(
        "{role}-{}-{:x}",
        fnv1a_hex(&seed),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// 落库失败时把原消息保存到状态库私有待重试表（工作区工具/文件面板不可写）。
/// 成功返回提交身份键；失败返回 None。日志只记身份与原因分类，不记正文。
#[allow(clippy::too_many_arguments)]
fn save_pending_unsaved(
    session: &SessionStore,
    channel: &str,
    chat_id: &str,
    record_id: Option<i64>,
    require_absent: bool,
    role: &str,
    message: &Message,
    reason: &str,
    client_ref: Option<&str>,
    meta_kind: Option<&str>,
    model_meta: Option<&rclaw_store::session::ModelMetaRecord>,
    tail_message_id: i64,
    clear_epoch: i64,
    clear_generation: i64,
    stage_row_ids: &[i64],
) -> Option<String> {
    let key = pending_unsaved_key(role, channel, chat_id, client_ref);
    let record = rclaw_store::session::PendingCommitRecord {
        commit_key: key.clone(),
        channel: channel.to_string(),
        chat_id: chat_id.to_string(),
        role: role.to_string(),
        message: message.clone(),
        payload_sha256: String::new(),
        record_id,
        require_absent,
        tail_message_id,
        meta_kind: meta_kind.map(str::to_string),
        model_meta: model_meta.cloned(),
        reason: reason.to_string(),
        created_at: chrono::Utc::now().timestamp_millis(),
        clear_epoch,
        clear_generation,
        stage_row_ids: stage_row_ids.to_vec(),
    };
    match session.save_pending_commit(&record) {
        Ok(()) => Some(key),
        Err(error) => {
            tracing::warn!(reason, "待重试保存载荷写入失败: {error}");
            None
        }
    }
}

/// 项目工作目录 hint 校验（docs/projects-directory-design.md v3 §3.2/§5）。
///
/// hint 只可能来自桌面发送入口（与 `with_tool_access` 同级私有字段，外部文本无法
/// 伪造），但登记到派发之间目录可能被移动/删除/替换，必须按 §5 规则复核后才能
/// 生效；不通过返回 None（不静默换根——派生 None 且 hint 无效时本轮落 Storage，
/// 文案差异由 §4.4 系统提示补足）。
///
/// 规则与桌面 `validate_project_dir` 同源：绝对路径、存在且是目录（canonicalize
/// 跟随符号链接取物理落点）、非文件系统根、与存储 base 及其祖先与子树不重叠、
/// 非 RClaw 数据目录内（桌面存储 = `<data-home>/agent`，从 base 父目录推导）、不含同步保护区。
///
/// R11-P1-01：保存值与 hint 都是首次选择时 canonicalize 过的**物理落点**；开轮
/// 复解析后必须仍是同一落点——原位置在两轮之间被替换为指向别处的链接时，
/// canonicalize 会给出另一个目录，必须拒收（Unavailable）而不是静默换根。
///
/// R12-P1-01：分隔符/大小写归一**只在 Windows 做**。Unix 允许反斜杠作为普通
/// 文件名字符——全平台替换 `\`→`/` 会把 `team/\` 与 `team/` 折叠成同一个比较
/// 键，复解析到父目录时被错误接受。
/// R12-P1-02：物理路径无法无损转成 UTF-8（[`Path::to_str`] 为 None）时拒收——
/// `to_string_lossy` 会把非法字节折叠成 U+FFFD，让两个不同目录得到同一比较键。
fn physical_dir_matches_recorded(recorded: &str, resolved: &std::path::Path) -> bool {
    /// ASCII 大小写不敏感的前缀剥离（verbatim/UNC 标记大小写按 Windows 约定）。
    #[cfg(windows)]
    fn strip_prefix_ascii_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
        let head = text.get(..prefix.len())?;
        if head.eq_ignore_ascii_case(prefix) {
            Some(&text[prefix.len()..])
        } else {
            None
        }
    }
    fn normalize(text: &str) -> String {
        #[cfg(windows)]
        {
            let mut text = text.replace('\\', "/");
            // Windows canonicalize 的 verbatim 前缀（`\\?\C:\...` 与
            // `\\?\UNC\server\share\...`）与保存值的普通形态统一后再比较。
            // R13-P1-02：**不做大小写折叠**——Windows 支持按目录启用大小写敏感，
            // `Repo` 与 `repo` 可以是两个独立目录，统一小写会把链接改向折叠成
            // 同一键而错误接受。保存值与复解析值都来自 canonicalize（磁盘真实
            // 大小写），正常往返完全相等；大小写差异按保守拒收处理。
            if let Some(rest) = strip_prefix_ascii_ci(&text, "//?/unc/") {
                text = format!("//{rest}");
            } else if let Some(rest) = strip_prefix_ascii_ci(&text, "//?/") {
                text = rest.to_string();
            }
            while text.len() > 1 && text.ends_with('/') {
                text.pop();
            }
            text
        }
        #[cfg(not(windows))]
        {
            // Unix：按原生字符串精确比较，不做任何折叠/裁剪（大小写敏感、
            // 反斜杠是合法文件名字符）。
            text.to_string()
        }
    }
    let Some(resolved_text) = resolved.to_str() else {
        return false;
    };
    normalize(recorded) == normalize(resolved_text)
}

/// 项目工作目录值的统一校验（turn 侧工具基座与宿主文档卡读侧共用同一把尺子，
/// v2.8.82：读侧若各自放宽，两棵树的落点判断就会分叉）。规则见函数体：
/// trim 即拒 / 绝对路径 / canonicalize + 记录值一致 / 是目录 / 有父目录 /
/// 不与存储子树互含 / 不是 home 本体与 home 子树 / 目录下无 `sync`。
pub fn validate_workspace_hint(
    hint: &str,
    layout: &rclaw_store::fs::Layout,
) -> Option<std::path::PathBuf> {
    use std::path::Path;
    // R11-P1-02：目录值按原样解析。trim 会改写落点——末级目录名全是空白时被
    // 裁成父目录（把整层同级目录纳入默认写入范围），尾空白目录被绑到另一个
    // 同名目录。首尾含空白一律视为不可无损表示，fail-closed 不消费。
    if hint.trim() != hint {
        return None;
    }
    let raw = Path::new(hint);
    if raw.as_os_str().is_empty() || !raw.is_absolute() {
        return None;
    }
    let physical = raw.canonicalize().ok()?;
    // R11-P1-01：落点必须与保存值一致（见上）。
    if !physical_dir_matches_recorded(hint, &physical) {
        return None;
    }
    if !physical.is_dir() {
        return None;
    }
    physical.parent()?; // 文件系统根（无父目录）拒绝。
    let storage = layout
        .base
        .canonicalize()
        .unwrap_or_else(|_| layout.base.clone());
    if physical == storage || physical.starts_with(&storage) || storage.starts_with(&physical) {
        return None;
    }
    if let Some(home) = storage.parent() {
        if physical == home || physical.starts_with(home) {
            return None;
        }
    }
    if physical.join("sync").exists() {
        return None;
    }
    Some(physical)
}

/// R3-P3-05 + R4-P3-02：目录物理校验（canonicalize / is_dir / exists）移出
/// Tokio 工作线程——断开的网络盘会让这些同步调用占住 worker 到进入可取消的
/// 工具执行之前。取消语义三层：
/// ① 提交前预检取消（轮已停直接 None，不入队）；
/// ② 等待期间取消分支对**排队中**的任务 abort（不给阻塞池排队执行）；
/// ③ 闭包开始时复检令牌（刚出队就被取消的也不做无用 I/O）。
/// 已进入同步文件系统调用的任务无法靠 abort 打断（内核态，接受边界）；
/// 阻塞任务自身失败（join err）同样按校验失败收口（Unavailable）。
async fn validate_workspace_hint_off_thread(
    hint: &str,
    layout: &rclaw_store::fs::Layout,
    cancel: &CancellationToken,
) -> Option<std::path::PathBuf> {
    if cancel.is_cancelled() {
        return None;
    }
    let hint = hint.to_string();
    let layout = layout.clone();
    let token = cancel.clone();
    let mut task = tokio::task::spawn_blocking(move || {
        if token.is_cancelled() {
            return None;
        }
        validate_workspace_hint(&hint, &layout)
    });
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            task.abort();
            None
        }
        joined = &mut task => joined.ok().flatten(),
    }
}

/// hint 是否仍可消费（R3-P1-05 + R5-P1-02）：目标项目活跃 + 归属版本与发送
/// 时刻一致。有 hint 但目标 id 或版本缺失一律不可用（fail-closed；新发送路径
/// 总是成对携带，重放/门面路径不带 hint 不走到这里）。
fn workspace_hint_usable(
    projects: &rclaw_store::project::ProjectStore,
    channel: &str,
    chat_id: &str,
    msg: &BusMessage,
) -> bool {
    if msg.workspace_hint().is_none() {
        return false;
    }
    let project_ok = match msg.workspace_hint_project() {
        Some(project_id) => projects.project_is_active(project_id).unwrap_or(false),
        None => false,
    };
    if !project_ok {
        return false;
    }
    match msg.workspace_hint_version() {
        Some(sent) => projects
            .membership_version(channel, chat_id)
            .map(|current| current == sent)
            .unwrap_or(false),
        None => false,
    }
}

/// Project 态轮级提示段（docs/projects-directory-design.md v3 §4.4）：cwd + 存储
/// 根双绝对路径 + 相对路径/技能脚本/授权规则的差异说明。追加在基础提示之后——
/// 基础提示的「相对路径以 agent 存储根解析 / shell 默认 cwd 位于存储根」是
/// Storage 口径，本轮以本段为准。
/// 提示段里的路径编码（codex r1 P2-09）：路径是【数据】不是正文——剥离控制字符
/// （含换行，防目录名在提示里造出额外行/伪造条目），统一正斜杠；含空白或引号时
/// 用引号包裹并把内嵌双引号转义，避免提前闭合。
fn encode_prompt_path(p: &str) -> String {
    // R13-P3-04：分隔符归一仅 Windows——Unix 反斜杠是合法文件名字符，改成 '/'
    // 会让提示里的绝对路径指向父目录（授权根本身已正确保留，仅文案失真）。
    #[cfg(windows)]
    let source = p.replace('\\', "/");
    #[cfg(not(windows))]
    let source = p.to_string();
    let normalized: String = source.chars().filter(|c| !c.is_control()).collect();
    if normalized.contains(' ') || normalized.contains('"') {
        format!("\"{}\"", normalized.replace('"', "\\\""))
    } else {
        normalized
    }
}

pub(crate) fn append_workspace_prompt_section(
    mut system: String,
    cwd: &std::path::Path,
    layout: &Layout,
) -> String {
    let cwd_q = encode_prompt_path(&cwd.to_string_lossy());
    let base_q = encode_prompt_path(&layout.base.to_string_lossy());
    system.push_str(&format!(
        "\n\n## 本轮工作目录（项目模式）\n\n\
- 本轮文件工具（read/write/edit/list/delete/grep）与 shell 的工作根是 {cwd_q}：相对路径相对它解析，shell 未显式传 cwd 时默认也在它。\n\
- agent 存储根是 {base_q}：记忆、技能、会话状态等内部文件一律用存储区【绝对路径】或专用工具访问；不要把项目文件写进存储区。\n\
- 技能脚本路径用存储区绝对路径（如 {base_q}/skills/...）；调用文件工具 / shell 时本轮【不要】用相对 `skills/` 前缀——它现在指向项目目录。这条只约束工具调用的路径解析：回复正文里引用交付文件（给用户点的文档卡）仍按工作区相对路径书写，如 `skills/ai-berkshire/reports/报告.md`。\n\
- 授权：读取 {cwd_q} 与存储根自动放行；写入/编辑/删除仅允许 {cwd_q} 之内——写存储区需要确认（同一落点的同类操作在本轮内可能复用已授予的授权，不会每次重复询问）。\n\
- 项目目录被移走或替换时，文件操作会返回「项目目录不可用」，本轮不会自动换根。\n"
    ));
    system
}

/// Unavailable 态的提示段（codex r1 P0-02 配套）：让模型知道本轮文件/命令工具都会
/// 拒绝以及原因，能向用户解释并建议修正，而不是反复重试或臆测路径。
pub(crate) fn append_workspace_unavailable_section(mut system: String, reason: &str) -> String {
    let reason = reason
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>();
    system.push_str(&format!(
        "\n\n## 本轮工作目录（不可用）\n\n\
本项目配置了工作目录，但当前不可用（{reason}）：本轮所有文件工具与命令执行都会被拒绝，\
且不会回落到存储目录。请告知用户到 设置›项目管理 检查并修正该项目的目录；不要尝试改用其他路径绕过。\n"
    ));
    system
}

/// 拒绝的空回复）→ 维持纯错误路径。抽成纯函数便于单测。
fn gate_exhausted_outcome(
    finalized_reply: &str,
    reason: &str,
    quality_ok: bool,
) -> (Option<String>, Option<String>) {
    // 内部状态帧泄露独立复查：媒体认领闸门经 reject_completion 早退时 quality_ok
    // 恒为 true（未跑质量校验），不能只信它——警告前缀抵消不了泄露，凡候选带
    // 状态帧一律维持终局拒绝（codex r9/r10）。
    let leaked_frame = {
        let lower = finalized_reply.to_ascii_lowercase();
        lower.contains("<agent-status>") || lower.contains("<rclaw-runtime-context")
    };
    if !quality_ok || leaked_frame || finalized_reply.trim().is_empty() {
        (None, Some(format!("完成验证未通过：{reason}")))
    } else {
        (
            Some(format!("⚠️ 完成验证未通过：{reason}\n\n{finalized_reply}")),
            Some(format!("完成验证未通过：{reason}")),
        )
    }
}
/// 动作字段（memory 操作 / skill_manage action）截断界：对账只比较字面量
/// （add/replace/remove/create/…），超出纯属噪声。
const EFFECT_LEDGER_ACTION_MAX: usize = 64;
/// memory 批量操作的归档上限（去重后的动作种类数）。
const EFFECT_LEDGER_OPERATIONS_MAX: usize = 8;

/// 入账前把回执 input 缩减为动作与对象核对所需的最小【有效】JSON（动作类别保持
/// 归档时冻结值，不重判）。
///
/// shell 要 command、memory 要操作 action（去重限量，r5 #6：巨批重复 add 不得
/// 原样入账）、skill_manage 要 action 与 name/path（「guide.md 已写入」类声明按
/// 名字对账，codex r4 #5）、文件类工具留 path，其余工具连工具名就够了。两个约束：
/// ① 截断必须落在字符串值内部——直接按字节截序列化 JSON 通常把它截成非法 JSON，
/// 历史对账会整体失配（codex r2）；② 必须换新串——`String::truncate` 不还容量，
/// 16 条大文件内容照样驻留内存。动作类别已在归档时按完整输入冻结
/// （[`ArchivedEffect`]），不依赖缩减值重新判定。
fn reduce_ledger_receipt_input(mut archived: ArchivedEffect) -> ArchivedEffect {
    let parsed: Value = serde_json::from_str(&archived.receipt.input).unwrap_or(Value::Null);
    let string_at = |key: &str| {
        parsed
            .get(key)
            .and_then(Value::as_str)
            .map(truncate_ledger_string)
            .unwrap_or_default()
    };
    let truncated_action_at = |value: &Value| {
        value
            .get("action")
            .and_then(Value::as_str)
            .map(truncate_ledger_action)
            .unwrap_or_default()
    };
    let reduced = match archived.receipt.tool.as_str() {
        "shell" => json!({ "command": string_at("command") }),
        "memory" => match parsed.get("operations").and_then(Value::as_array) {
            Some(operations) => {
                let mut actions: Vec<Value> = Vec::new();
                for operation in operations {
                    let entry = json!({ "action": truncated_action_at(operation) });
                    if !actions.contains(&entry) {
                        actions.push(entry);
                    }
                    if actions.len() >= EFFECT_LEDGER_OPERATIONS_MAX {
                        break;
                    }
                }
                json!({ "operations": actions })
            }
            None => json!({ "action": truncated_action_at(&parsed) }),
        },
        "skill_manage" => match parsed.get("name").and_then(Value::as_str) {
            Some(name) => {
                json!({ "action": truncated_action_at(&parsed), "name": truncate_ledger_string(name) })
            }
            None => match parsed.get("path").and_then(Value::as_str) {
                Some(path) => json!({
                    "action": truncated_action_at(&parsed),
                    "path": truncate_ledger_string(path)
                }),
                None => json!({ "action": truncated_action_at(&parsed) }),
            },
        },
        _ => match parsed.get("path").and_then(Value::as_str) {
            Some(path) => json!({ "path": truncate_ledger_string(path) }),
            None => json!({}),
        },
    };
    archived.receipt.input = reduced.to_string();
    archived
}

fn truncate_ledger_string(value: &str) -> String {
    if value.len() <= EFFECT_LEDGER_INPUT_MAX {
        return value.to_string();
    }
    let mut end = EFFECT_LEDGER_INPUT_MAX;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn truncate_ledger_action(value: &str) -> String {
    if value.len() <= EFFECT_LEDGER_ACTION_MAX {
        return value.to_string();
    }
    let mut end = EFFECT_LEDGER_ACTION_MAX;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

/// 清空 state.sqlite 的会话状态与 memory/ 目录下的全部内容，返回人可读的清理摘要。
///
/// 会话状态走 [`SessionStore::clear_all_sessions`]（单事务删除消息 / 文件 checkpoint /
/// usage 锚点并 VACUUM；PlanRun / WorkflowRun 等 journal 不属于会话，保留）。记忆复用
/// [`rclaw_store::fs::clear_dir_contents`]（保留目录本身，删除文件 + 子目录）。
/// 删除后系统自愈：`read_long_term` 对缺失 MEMORY.md 返回空、写入路径经 `ensure_parent_dir`
/// 自动重建所需文件，故无需手动 re-init。遇到首个无法删除的条目即返回错误（已删的保持已删）。
///
/// memory 先经 [`ensure_dir_is_real`] 安全闸：拒绝 reparse point（symlink/junction），
/// 即便它指向 agent base 之内（防 memory → skills 这类 junction 把目标目录一并清掉）。
///
/// 阻塞函数（SQLite 删除 + VACUUM + 目录遍历删除）：调用方应放到 `spawn_blocking`。
///
/// 失败时带回 [`ClearFailure::sessions_cleared`]：会话删除事务是否已经提交——决定调用方
/// 要不要连带归零会话级运行期状态（安全闸 / 统计失败时什么都没删，不该动它）。
fn clear_agent_state(
    session: &SessionStore,
    layout: &Layout,
) -> std::result::Result<String, ClearFailure> {
    let before_delete = |message: String| ClearFailure {
        sessions_cleared: false,
        message,
    };
    ensure_dir_is_real(&layout.memory_dir, &layout.base).map_err(before_delete)?;
    let sessions = session
        .session_stats()
        .map(|stats| stats.active + stats.archived)
        .map_err(|e| before_delete(e.to_string()))?;
    session
        .clear_all_sessions()
        .map_err(|e| before_delete(e.to_string()))?;
    let memory =
        rclaw_store::fs::clear_dir_contents(&layout.memory_dir).map_err(|e| ClearFailure {
            sessions_cleared: true,
            message: e.to_string(),
        })?;
    Ok(format!(
        "- state.sqlite：删除 {sessions} 个会话（含当前会话）及其文件 checkpoint、用量锚点、会话目标与分叉血缘\n\
         - artifacts/：删除各会话的工具结果落盘目录（转录里的落盘句柄随之失效）\n\
         - memory/：删除 {memory} 个顶层条目（MEMORY.md、daily/、session_summaries/）\n\
         \n记忆与历史已重置；下一次写入会自动重建所需记录与文件。"
    ))
}

/// [`clear_agent_state`] 的失败信息。
struct ClearFailure {
    /// `state.sqlite` 的会话删除事务是否已提交（之后的 memory/ 清理才失败）。
    sessions_cleared: bool,
    message: String,
}

/// 纯函数：渲染 `/context` 回显（上下文窗口 / 已用 / 剩余 / 使用率）。
///
/// 抽成纯函数便于单测。窗口由 `opts.context_length` 决定（`0` = 未声明，按
/// `COMPRESSION_DEFAULT_ASSUMED_CONTEXT_LENGTH` 即 128K 假设）；同时展示会话历史 token 估算
/// 与完整请求压力估算（历史 + system prompt + 工具 schema）。压缩按完整请求压力触发。
///
/// 尾注见 [`context_footer`]：按压缩启用状态与 token 阈值是否生效分三种情况，避免误导——尤其
/// token 阈值 = 0（不会自动摘要化旧历史）时不能显示「约 0 token」。
fn render_context_usage(history_used: usize, request_used: usize, opts: &AgentOptions) -> String {
    let capacity = if opts.context_length > 0 {
        opts.context_length
    } else {
        crate::options::COMPRESSION_DEFAULT_ASSUMED_CONTEXT_LENGTH
    };
    let remaining = capacity.saturating_sub(request_used);
    let pct = if capacity > 0 {
        (request_used as f64 / capacity as f64 * 100.0).round() as usize
    } else {
        0
    };
    format!(
        "- 上下文窗口：{capacity} token\n\
         - 已用（历史估算）：{history_used} token\n\
         - 请求压力估算（历史 + system prompt + tools）：{request_used} token（{pct}%）\n\
         - 剩余：{remaining} token\n\
         \n\
         注：自动压缩按“请求压力估算”触发；历史估算单独展示，便于判断旧会话本身的体量。\n\
         \n\
         {footer}",
        footer = context_footer(opts)
    )
}

/// 上下文占用的数值快照（供桌面版状态面板等外部调用方轮询展示）。
#[derive(Debug, Clone, Copy)]
pub struct ContextUsageSnapshot {
    /// 会话历史 token 估算（不含 system prompt / 工具 schema）。
    pub history_used: u64,
    /// 请求压力估算（历史 + system prompt + 动态上下文 + 静态工具面）。与压缩触发用同一个
    /// 估算器与同一份工具面，但【纯启发式】：没有 turn 内记下的真实 usage 锚点
    /// （`anchored_estimate` 只在 TurnManager 里），长会话上可能与 `/context` 的锚定值有出入；
    /// Bot 会话的 `denied_tools` 收窄也不在此计入（面板展示的是主会话）。
    pub request_used: u64,
    /// 上下文窗口（`opts.context_length`，0 按 128K 假设，与 `/context` 一致）。
    pub context_length: u64,
}

/// 一个 turn 实际发出的【静态】工具面：注册表全量滤除用户禁用项（`request_schemas`）→ 滤除
/// `/search dis` 关掉的 backend 直连工具。Bot Mode 的 `denied_tools` 收窄由
/// [`TurnManager::request_tool_schemas`] 在此之上再做。
fn static_request_schemas(
    tools: &ToolRegistry,
    search: Option<&rclaw_tools::WebSearchControl>,
) -> Vec<ToolSchema> {
    let mut static_schema: Vec<ToolSchema> = tools.request_schemas();
    if let Some(control) = search {
        static_schema.retain(|schema| {
            context::search_tool_backend(&schema.name)
                .map(|backend| control.is_enabled(backend))
                .unwrap_or(true)
        });
    }
    static_schema
}

/// [`TurnManager::handle_context`] 的无锚数值版：同一套估算器与同一份静态工具面
/// （[`static_request_schemas`]），但不需要 TurnManager 句柄——输入全部是装配期可克隆的
/// 组件（桌面版 RunningAgent 都有）；没有 usage 锚点，见 [`ContextUsageSnapshot::request_used`]。
/// 历史读取失败时返回 `Err`（面板可显示错误而不是静默归零）。
///
/// 历史走 store 的只读视图（[`history::load_request_view_uncompressed`]，裁剪口径与
/// turn / `/context` 相同）：本函数供轮询调用方使用，会与活动 turn 的 load→append 并发
/// ——进程内共用一条连接（互斥锁串行），本次读最多排在 turn 的一笔短写事务之后，不会读到
/// 半截状态。
#[allow(clippy::too_many_arguments)]
pub fn estimate_context_usage(
    session: &SessionStore,
    memory: &MemoryStore,
    layout: &Layout,
    tools: &ToolRegistry,
    opts: &AgentOptions,
    channels: &rclaw_core::RuntimeChannelInfo,
    search: Option<&rclaw_tools::WebSearchControl>,
    channel: &str,
    chat_id: &str,
) -> Result<ContextUsageSnapshot, String> {
    let history = history::load_request_view_uncompressed(session, opts, channel, chat_id)
        .map_err(|e| format!("读取会话历史失败：{e}"))?;
    let history_used = estimate_history_tokens(&history) as u64;
    // 与 TurnManager::new 同源：system prompt 由同一构建器重建（含 web_search 描述段）。
    let system = context::build_system_prompt_for_tools(
        layout,
        memory,
        opts.recent_days,
        search,
        tools.schemas(),
    );
    let status = Run::new_with_base("检查当前上下文占用", opts.max_tool_iter, &layout.base);
    let catalog = SkillCatalog::new(layout);
    let mut request_messages = history;
    request_messages.push(context::inference_tail_message(
        layout,
        memory,
        opts.recent_days,
        &catalog,
        channel,
        chat_id,
        false,
        channels,
        opts.daemon,
        &status,
    ));
    // 工具面与 turn 实际发出的静态工具面同一口径（用户禁用项 / 关掉的搜索 backend 不计）。
    let request_used = estimate_request_tokens(
        Some(&system),
        &request_messages,
        &static_request_schemas(tools, search),
    ) as u64;
    let context_length = if opts.context_length > 0 {
        opts.context_length
    } else {
        crate::options::COMPRESSION_DEFAULT_ASSUMED_CONTEXT_LENGTH
    } as u64;
    Ok(ContextUsageSnapshot {
        history_used,
        request_used,
        context_length,
    })
}

/// `/context` 尾注：按压缩配置分三种情况，避免显示与系统实际行为不符。
///
/// - 压缩关闭（`session_compression_enabled = false`）：提示只做硬裁剪；
/// - token 阈值 > 0：显示 token 触发阈值（与「已用」同口径，故使用率与触发点直接可比）；
/// - token 阈值 = 0：token 触发已关闭，不会按阈值自动摘要化旧历史。显示禁用提示，而不是
///   误导性的「约 0 token」。
///
/// 阈值之外还有 reactive 压缩：模型报上下文超限时轮内就地压缩一次再重试（`in_turn`），
/// 不受阈值开关影响、只受压缩总开关影响——尾注一并说明，免得用户以为阈值是唯一触发点。
fn context_footer(opts: &AgentOptions) -> String {
    if !opts.session_compression_enabled {
        return "会话语义压缩已关闭：超过窗口时只做硬裁剪，不会摘要化旧历史。".to_string();
    }
    if opts.compression_threshold_tokens > 0 {
        return format!(
            "压缩触发阈值：约 {} token（超过即摘要化旧历史；模型报上下文超限时也会就地压缩一次再重试）。",
            opts.compression_threshold_tokens
        );
    }
    "压缩触发阈值未启用（token 阈值为 0）：不会按阈值自动摘要化旧历史；模型报上下文超限时仍会就地压缩一次再重试。".to_string()
}

// ---------------------------------------------------------------------------
// 插队事件
// ---------------------------------------------------------------------------

/// 用户在 turn 运行期间投递的「控制事件」。
///
/// MVP 只支持「普通补充文本」一种（按到达顺序处理，不做复杂合并）；「替换任务」
/// 等价于 cancel + 新 turn，可后续再单独建模。
#[derive(Debug)]
enum Interjection {
    /// 同一会话在 turn 运行期间到达的完整消息。
    ///
    /// 只有真实用户消息会在协议安全点作为补充注入当前 `messages`；cron / heartbeat 等
    /// 内部消息必须保留原始 [`MessageSource`]，等当前 turn 结束后重路由，避免被误持久化
    /// 成普通 user 文本。注意只有相同 [`TurnKey`] 才会进入这里；不同 `(channel, chat_id)`，
    /// 或同一回复目标但不同 `cron_job_id`，都会直接启动自己的 active turn。
    AppendMessage(BusMessage),
}

/// 一个活动会话当前的活动 turn 句柄（存放在 [`TurnManager::active`] map 里）。
struct ActiveTurn {
    /// 取消令牌：触发后 turn 任务在最近的 select! 处中止。
    cancel: CancellationToken,
    /// 向该 turn 投递插队事件的发送端（路由层持克隆副本，不阻塞地 `try_send`）。
    event_tx: mpsc::Sender<Interjection>,
    /// 该 turn 是否加载 / 持久化会话历史——`/compact` 落 boundary 前要让路的对象。普通 turn
    /// 与另一个 `/compact` 为 true；cron 轮次（`run_turn_inner` 的 `is_cron` 分支，含旧式
    /// 无 job id 的 cron 消息——它的键与普通 turn 同形，不能从键上推断）既不加载也不持久化
    /// 会话历史，为 false，同 chat 上跑着的 cron 任务不该把用户的 `/compact` 挡掉。
    touches_history: bool,
    /// 终局回复是否已经投递（outbound 已发出）：命令回复的忙碌判定据此区分「真的
    /// 在跑」与「终局已交付、外壳尚未清理」——后者若仍按忙碌算，紧随终局之后的命令
    /// 回复会被标成 intermediate，桌面端忙碌态翻不回来、排队消息全部卡住。
    final_delivered: bool,
    /// 该 turn 由哪一次 bot 交接派发（普通用户 turn / cron 为 None）。
    /// 交接级取消只匹配这一身份，迟到控制帧不会打中下一次派发。
    handoff_id: Option<u64>,
    /// 提交互斥：取消与最终写入共用同一把执行锁（取消先取锁再置令牌，
    /// 提交持锁复核取消态后写库），已接受的取消不可能被迟到提交覆盖（§19.1）。
    commit: Arc<Mutex<()>>,
    /// 登记的时刻。多端同步把运行了一阵的 turn 写进「运行提示」
    /// （见 [`TurnManager::long_running_sessions`]）。
    started: std::time::Instant,
    // 注意：不存放 turn 任务的 `JoinHandle`。tokio 的 spawned 任务在句柄 drop 时自动
    // detach（继续在后台跑），而取消走 `CancellationToken`（不用 join.abort()），故无需持有句柄。
}

/// [`TurnManager::spawn_turn`] / [`TurnManager::offer`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spawned {
    /// 消息有了去处：启动了新 turn，或交给了同 key 的活动 turn。
    Yes,
    /// 静默门被生命周期操作持有，现在无法启动：稍后重投（见 [`TurnManager::park`]）。
    /// 携带【挡停时刻】的未绑定门代（r60 P1-3）——park 入队沿用同一代次，
    /// 挡停与入队之间的门代推进不会把旧输入标成新代。
    GateHeld(u64),
    /// 多端同步正在往这个会话合入消息，会改历史的 turn 现在不能开始：稍后重投
    /// （见 [`TurnManager::park`]）。携带【挡停时刻】的未绑定门代（同上）。
    Merging(u64),
    /// 队列已满，消息被丢弃（票据已按 pending-only 收口；调用方不得当成功回执）。
    Dropped,
    /// 会话已确认删除：消息直接丢弃（不投递、不重投）。见
    /// [`TurnManager::forget_session`] / [`TurnManager::revive_session`]。
    Discarded,
}

/// `/compact` 登记进 active map 时使用的 `cron_job_id`（见 [`TurnManager::compact_active_key`]）。
const COMPACT_ACTIVE_JOB: &str = "/compact";

/// `/compact` 的 active 登记 + 静默门槽位守卫：Drop 时移除自己的 active 条目并释放槽位
/// （任何退出路径——正常返回、取消、panic——都不会留下僵尸条目或泄漏槽位）。
///
/// `_event_rx` 必须活到 Drop：`active_cancel_session` 把发送端已关闭的条目当僵尸清掉，
/// 接收端若先 drop，`/cancel` 就看不到这次压缩了。
///
/// 生命周期观察者：构造方在登记 active 后上报 `turn_begun`，这里在 Drop 里配对上报
/// `turn_ended`——与 active 条目同生命周期，panic / 取消 / 任一 early return 都不会
/// 让宿主的忙碌计数失配。`/compact` 不上报 terminal（它的结果是命令回复）。
struct CompactRegistration<'a> {
    manager: &'a TurnManager,
    key: TurnKey,
    event_tx: mpsc::Sender<Interjection>,
    _event_rx: mpsc::Receiver<Interjection>,
    /// 观察者回调用的消息身份（channel / chat_id，来源 User）。
    observed: BusMessage,
}

impl Drop for CompactRegistration<'_> {
    fn drop(&mut self) {
        self.manager
            .active_remove_if_same_event_tx(&self.key, &self.event_tx);
        self.manager.gate.end_turn();
        self.manager.observe_ended(&self.observed);
    }
}

// ---------------------------------------------------------------------------
// TurnManager
// ---------------------------------------------------------------------------

/// 活动会话的活动 turn 管理器：路由、取消、插队、单 turn 执行。
///
/// 全局只有一个实例（由 `AgentLoop` 持有 `Arc<TurnManager>`）。所有依赖（provider /
/// 存储 / 工具 / 选项 / outbound / 斜杠）都是可共享 / 可克隆的，方便克隆进每个 turn 任务。
/// [`TurnManager::fork_chat`] 的产物（桌面 chat_fork 命令与 `/fork` 报告共用的事实源）。
#[derive(Debug, Clone)]
pub struct ForkChatOutcome {
    pub new_chat_id: String,
    /// 复制进子会话的历史条数（活动视图前缀，含作为普通行保留的摘要正文）。
    pub copied: usize,
    /// 撤销的文件写入条数（0 = 锚点之后没有 checkpointed 写入）。
    pub restored_files: usize,
    /// 执行了文件回滚时 = 明细报告（每文件一行）；回滚失败时 = ⚠️ 警告文案；
    /// `None` = 锚点之后没有 checkpointed 写入，未执行回滚。
    pub restore_report: Option<String>,
    /// 文件回滚是否失败（分叉本身已成功，历史不回退）。
    pub restore_failed: bool,
}

/// `/workflow` 展开结果。
enum WorkflowExpansion {
    NotWorkflow,
    Usage,
    Expanded(String),
}

/// `Use the dynamic-workflows skill ...` 的展开正文（与 ZCode builtin-workflow-command 对齐）。
fn workflow_command_expansion(msg: &BusMessage) -> WorkflowExpansion {
    if msg.source() != MessageSource::User {
        return WorkflowExpansion::NotWorkflow;
    }
    // `/workflow` 展开会把 `content` 换成展开文（原文只在 `display_content`）；
    // 判定必须读原文，否则展开后的二次判定（Web 拒绝、重投）永远看不到命令头。
    workflow_expansion_of_text(msg.display_content())
}

/// 纯文本版 `/workflow` 判定（控制命令分类与 UI 分流共用同一份命令头规则）。
fn workflow_expansion_of_text(content: &str) -> WorkflowExpansion {
    let trimmed = content.trim();
    // 文档 §4.2：`/workflow` 大小写不敏感（`/Workflow` 也算）。
    const COMMAND: &str = "/workflow";
    let Some(rest) = trimmed
        .get(..COMMAND.len())
        .filter(|head| head.eq_ignore_ascii_case(COMMAND))
        .map(|_| &trimmed[COMMAND.len()..])
    else {
        return WorkflowExpansion::NotWorkflow;
    };
    // `/workflow-foo` 不是本命令。
    if rest.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
        return WorkflowExpansion::NotWorkflow;
    }
    let arguments = rest.trim();
    if arguments.is_empty() {
        return WorkflowExpansion::Usage;
    }
    // 首句自证「这是 /workflow 命令」：模型看到的是展开文而非 `/workflow` 原文，
    // `workflow_activation = "command"` 下的工具描述只认命令，不自证会被当成普通对话点名
    //（模型反过来让已经敲过命令的用户「请改用 /workflow」）。
    WorkflowExpansion::Expanded(format!(
        "{WORKFLOW_COMMAND_EXPANSION_LEAD}\n\n\
         {arguments}\n\n\
         Decide the subagent topology before writing any code: how many subagents, which of them\n\
         share a context, what result each one returns. Then write the script and call the\n\
         `CreateWorkflow` tool. Do not substitute the `Agent` tool and do not do the work inline."
    ))
}

/// `/workflow` 展开文的首句（自证命令来源 + 指向技能）。
pub(crate) const WORKFLOW_COMMAND_EXPANSION_LEAD: &str = "The user invoked the `/workflow` \
    command with the request below (treat it as the command, not as a prose request). Use the \
    `dynamic-workflows` skill to design and launch a dynamic workflow for it:";

/// 历史里持久化的 `/workflow` 原文在构造 LLM 请求时展开（保证后续轮次模型也看到展开文本）。
pub(crate) fn expand_persisted_workflow_message(text: &str) -> Option<String> {
    match workflow_command_expansion(&BusMessage::new("history", "history", text)) {
        WorkflowExpansion::Expanded(model) => Some(model),
        _ => None,
    }
}

/// `/goal <合法目标>` 的确定性展开（R3 P1-05）：UI 点击预检/确认与运行时派发共用
/// 同一份模型输入。
///
/// 只对「写入成功后即开始一轮」的 Set 返回展开文；Show/Clear/超长返回 `None`
///（它们只回执，不进入 turn，也不会被签票）。
pub fn goal_expansion_of_text(content: &str) -> Option<String> {
    let trimmed = content.trim();
    if classify_command(trimmed) != CommandClass::StartsTurn {
        return None;
    }
    match parse_goal_command(trimmed) {
        GoalCommand::Set(objective) => Some(TurnManager::goal_command_expansion(objective)),
        _ => None,
    }
}

/// `/goal` 子命令解析结果。
enum GoalCommand<'a> {
    /// 无参：查看当前目标。
    Show,
    /// `clear` / `done` / `完成` / `清除`：清除目标。
    Clear,
    /// 其余文本：设定（覆盖旧目标）。
    Set(&'a str),
}

/// `/export all` 的范围判定（R8 P2-05）：与命令头解析同一规则（`/` 后可有空白、
/// 命令名大小写不敏感）。权限、记录见证与导出范围必须共用这一处。
pub(super) fn export_all_requested(content: &str) -> bool {
    let after_slash = content
        .trim()
        .strip_prefix('/')
        .map(str::trim_start)
        .unwrap_or_else(|| content.trim());
    let mut parts = after_slash.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    if !name.eq_ignore_ascii_case("export") {
        return false;
    }
    parts
        .next()
        .unwrap_or("")
        .split_whitespace()
        .next()
        .is_some_and(|arg| arg.eq_ignore_ascii_case("all"))
}

/// `/goal <目标>` 的持久目标文本（非 Set 返回 None）。
///
/// 启动重投用它核对「同票执行结果」与旧票正文一致（R8 P1-02）：只有已经同事务
/// 提交过结果的 Set 才允许恢复，且恢复仍然走原有 claim CAS。
pub fn goal_set_objective(content: &str) -> Option<String> {
    match parse_goal_command(content) {
        GoalCommand::Set(objective) => Some(objective.trim().to_string()),
        _ => None,
    }
}

/// `/goal` 命令分发结果：是否需要把这条消息继续交给 turn 路由。
enum GoalCommandOutcome {
    /// 查询 / 清除 / 超长 / 写库失败：只回执，不进入 LLM。
    Reply(String),
    /// 目标已成功写入 kv：回执要求调用方先投递，再让消息继续进入 turn。
    Set { receipt: String, objective: String },
}

/// Web 首发 `/goal Set` 的完整提交见证（R8 P1-01）：写目标事务必须与票面冻结的
/// 账号/凭据发布身份/完整选择一致，且持久用户行正文就是这次解析的命令。
pub(crate) struct WebGoalWitness {
    pub send_id: String,
    pub fingerprint: String,
    pub publish_id: String,
    pub selection_json: String,
    pub command: String,
}

/// 解析 `/goal ...`。命令头规则与 `RuntimeCommand::parse` 一致：`/` 后可有空白、
/// 命令名大小写不敏感、`/goalx` 不是本命令。非 `/goal` 头沿用 `handle_goal` 的既有
/// fallback（把整段当作目标文本）——`dispatch` 已保证只有命令才调用到这里，fallback
/// 只服务于直接调用 `handle_goal` 的测试与防御性路径，避免出现第三套命令头口径。
fn parse_goal_command(content: &str) -> GoalCommand<'_> {
    let after_slash = content
        .trim()
        .strip_prefix('/')
        .map(str::trim_start)
        .unwrap_or_else(|| content.trim());
    let mut tokens = after_slash.splitn(2, char::is_whitespace);
    let name = tokens.next().unwrap_or("");
    let arg = if name.eq_ignore_ascii_case("goal") {
        tokens.next().unwrap_or("").trim()
    } else {
        after_slash.trim()
    };
    if arg.is_empty() {
        return GoalCommand::Show;
    }
    // ASCII 别名大小写不敏感（与命令名一致）；中文别名保持精确匹配。
    if arg.eq_ignore_ascii_case("clear")
        || arg.eq_ignore_ascii_case("done")
        || arg == "完成"
        || arg == "清除"
    {
        return GoalCommand::Clear;
    }
    GoalCommand::Set(arg)
}

/// turn 生命周期观察者（宿主侧状态展示用，如安卓前台服务通知的忙碌 / 完成提醒）。
///
/// 回调由运行时在**权威点**同步触发，宿主无需再从 outbound 文本或投递动作反推 turn
/// 是否存在：
/// - [`turn_begun`](Self::turn_begun)：turn 任务实际启动（active map 登记时；普通 turn
///   的回调处于 active map 锁内，`/compact` 的在锁外）；
/// - [`turn_terminal`](Self::turn_terminal)：终局回复**即将**写入 outbound（成功 / 失败
///   形态，含历史加载 / 消息落盘失败的早期终局；取消轮没有终局，panic 的 cron 轮按失败
///   形态有终局）；总在 `turn_ended` 之前；正常每个 turn 至多一次——唯一例外是 cron 轮
///   在终局已交付后 turn 主体才 panic，外壳会再按失败形态补报一次（与 outbound 的补报
///   一致）；`reply` 是回复正文（CLI 流式模式下该正文可能不再进 outbound，但观察者仍
///   能收到）；
/// - [`turn_ended`](Self::turn_ended)：turn 任务已结束（正常 / 取消 / panic 一律触发），
///   与 `turn_begun` 严格一一配对。
///
/// `/compact` 作为会话级 LLM 操作只上报 begun → ended（结果走命令回复，无 terminal），
/// 上报用的消息是内容为 `/compact`、来源 User 的占位 [`BusMessage`]。
/// 回调对所有来源（User / Cron / Heartbeat / Workflow / Agent 交接子轮）与所有渠道触发，
/// 过滤由宿主完成。实现必须轻量、不阻塞、不得回调运行时（begun 可能处于锁内）；实现
/// 内的 panic 会被运行时捕获并记录，不会影响 turn 本身。
///
/// 工具调用观察（默认空实现，宿主按需覆盖）：
/// - [`wants_tool_events`](Self::wants_tool_events)：宿主是否关心这条消息的工具事件
///   （默认全要）。运行时组装载荷前先问它——桌面宿主同时托管 napcat / 微信等通道，
///   只看桌面虚拟通道的会话，其余 turn 不必白做入参解析与裁剪；
/// - [`tool_calls_begun`](Self::tool_calls_begun)：一批 tool_calls 协议合法、即将执行
///   （熔断硬停 / 入参非法的批次不上报）；
/// - [`tool_calls_finished`](Self::tool_calls_finished)：该批结果已产生且（前台路径）已
///   落库，载荷带 assistant(tool_calls) 行 id。被 /cancel 打断的批次在取消清理把中断链
///   闭合落库后也补报一次（结果全为 aborted 占位）；持久化失败的批次没有 finished，
///   宿主以 `turn_ended` 收口「仍在进行」的条目。只覆盖主 turn 的工具调用；子代理
///   （Agent 工具）内部的工具调用不在主会话里，不上报。
///
/// 工具事件回调在 turn 任务上同步触发，而本轮的过程文本 / 思考流此前只是投进了 outbound
/// 队列（尚未送达通道）：宿主若要事件与过程消息保序，不能在回调里直接推给界面（否则
/// begun 会抢在本轮随附说明之前到达）。回调返回 `Some(控制消息)` 时，运行时在 turn 任务
/// 上把它 `send().await` 进本会话同一条 outbound 队列——与最终回复同档：满载时等位而非
/// 丢弃（过程文本 / 思考增量是 `try_send` 可丢档），顺序由单生产者 + 单队列保证；宿主在
/// 消费端凭自己的标记把它分流成界面事件。ReAct 环内等位期间 turn 被 `/cancel` 打断则
/// 放弃该条：被打断的批次由取消清理补报 finished，已结束批次的 finished 则靠宿主在 turn
/// 收尾时的增量拉取兜底（见 [`TurnManager::deliver_control`]）。
pub trait TurnObserver: Send + Sync {
    fn turn_begun(&self, msg: &BusMessage);
    fn turn_terminal(&self, msg: &BusMessage, reply: &str);
    fn turn_ended(&self, msg: &BusMessage);
    fn wants_tool_events(&self, msg: &BusMessage) -> bool {
        let _ = msg;
        true
    }
    fn tool_calls_begun(
        &self,
        msg: &BusMessage,
        batch: &tool_events::ToolBatchBegun,
    ) -> Option<BusMessage> {
        let _ = (msg, batch);
        None
    }
    fn tool_calls_finished(
        &self,
        msg: &BusMessage,
        batch: &tool_events::ToolBatchFinished,
    ) -> Option<BusMessage> {
        let _ = (msg, batch);
        None
    }
}

/// 会话确认删除后丢弃消息时的终止回执文案：与批量清空的拒绝回执同前缀，
/// 前端按 isBulkReject 结算终态（记录失败序号、解除忙碌）。
const DELETED_REJECT_TEXT: &str = "⏳ 系统正在执行清理 / 维护操作，这条消息没能投递，请稍后重试。";

/// 删除丢弃回执的在途任务计数与上限（出站积压时不无限生成等待发送的任务）。
static DELETED_REJECT_INFLIGHT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
const DELETED_REJECT_INFLIGHT_MAX: usize = 64;

/// 占用回执名额的守卫：任务被取消 / panic 时 Drop 归还名额。
struct RejectSlotGuard;
impl Drop for RejectSlotGuard {
    fn drop(&mut self) {
        DELETED_REJECT_INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub struct TurnManager {
    /// `(channel, chat_id, cron_job_id) → 活动 turn`。普通消息同一会话至多一个活动 turn；
    /// 不同 Cron job 即使回复目标相同，也使用独立活动 turn。
    active: Arc<Mutex<HashMap<TurnKey, ActiveTurn>>>,

    /// turn 生命周期观察者（每实例最多安装一次；None = 无宿主关心）。
    observer: OnceLock<Arc<dyn TurnObserver>>,

    provider: Arc<dyn Provider>,
    session: SessionStore,
    memory: MemoryStore,
    layout: Layout,
    base_system_prompt: Arc<String>,
    tools: Arc<ToolRegistry>,
    opts: AgentOptions,
    outbound_tx: mpsc::Sender<BusMessage>,
    /// 无状态斜杠命令注册表（`/llmodel` / `/help` 等）；需要 runtime 状态的命令由
    /// `turn::commands` 分发。`None` 表示不启用无状态命令。
    slash: Option<Arc<SlashRegistry>>,

    /// Bot Mode：bot 注册表（persona 解析 + 花名册）。无 bot 时零行为差异。
    bots: Arc<crate::bots::BotRegistry>,
    /// Bot Mode：交接回执路由。turn 收尾时通知等待方；None = 未装配（测试/精简装配）。
    bot_router: Option<Arc<crate::bots::BotRouter>>,

    /// 接线期采集的通道能力与共享媒体沙箱（C3：替代 RCLAW_* 环境变量）。
    channels: rclaw_core::RuntimeChannelInfo,

    /// 顶层 turn 的全局执行并发上限。路由 / 中断能力不受影响；同一普通会话仍由
    /// `active` map 保持单活动 turn + 单写者。
    execution_limit: Arc<Semaphore>,

    /// 会话历史加载与自动压缩编排（防抖状态由模块内部持有）。
    history: HistoryLoader,

    /// post-turn review 的到期判定、执行、持久化、回报与空闲维护。
    reviews: Arc<ReviewLifecycle>,
    /// 静默门：互斥生命周期操作与新 turn / review 启动（C7）。
    gate: Arc<QuiescenceGate>,

    /// 跨 turn 的成功副作用回执账本（`(channel, chat_id) → 最近 N 条`）。回执表每
    /// turn 清空，完成闸门核对「报告已写入」这类对先前 turn 动作的声明时无从对账
    /// （真机误拒实测：纯报告型回复被判「write_or_update 无回执」后整条回复被丢）。
    /// 本 turn 匹配失败时回退此账本。
    effect_ledger: Mutex<HashMap<(String, String), VecDeque<ArchivedEffect>>>,

    /// 多端同步的合入登记与等它结束的消息（见 [`sync::MergeState`]）。没有同步引擎时恒为空。
    merges: Mutex<sync::MergeState>,
    /// 丢弃回执的最近发送时刻（R7 P2-02）：同一会话在窗口内只发一条，避免持续拥塞
    /// 时为每条被拒消息各起一个等待任务。
    drop_notices: Mutex<HashMap<(String, String), Instant>>,
    /// 仍在等待 outbound 容量的丢弃回执任务数（R8 P2-02）：固定上限，满时丢弃并告警。
    drop_notice_inflight: Arc<AtomicUsize>,
    /// 批量清理的过限消息结算（每会话至多一个在途任务；见 [`sync`] 的
    /// `settle_expired` 与 [`sync::PendingReject`]）。值 = 该会话尚未随回执发出的
    /// 用户消息条数与最新提交标识：等待期间后续周期的过限项累加进来，由在途任务
    /// 空闲后的同一条回执一并覆盖（回执带上最新的提交标识）。防止长时间空闲等待
    /// 期间每个周期都堆一个重复结算任务/回执。
    reject_inflight: Mutex<HashMap<(String, String), sync::PendingReject>>,
    /// 超限兜底提示的在途会话（每会话至多一个；Drop 释放）。
    overflow_hints: Mutex<HashSet<(String, String)>>,
    /// 多端同步的控制入口（每实例最多安装一次；None = 宿主没有接入多端同步）。
    sync: OnceLock<Arc<dyn SyncControl>>,
}

/// 会话账本只回溯最近的成功副作用，防长会话无界增长。
const EFFECT_LEDGER_CAP: usize = 16;
/// 同一会话的丢弃回执最小间隔（R7 P2-02）：持续拥塞时合并同类回执，避免为每条
/// 被拒消息各起一个等待任务。
const DROP_NOTICE_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// 丢弃回执去重表上限：超过则先清过期项，仍超就整体清空（宁可多发一条也不泄漏内存）。
const DROP_NOTICE_MAP_CAP: usize = 256;
/// 同时在途的丢弃回执任务上限（R8 P2-02）：outbound 持续受阻时不无限堆积任务。
const DROP_NOTICE_INFLIGHT_CAP: usize = 32;

impl TurnManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn Provider>,
        review_provider: Option<Arc<dyn Provider>>,
        session: SessionStore,
        memory: MemoryStore,
        layout: Layout,
        tools: Arc<ToolRegistry>,
        opts: AgentOptions,
        outbound_tx: mpsc::Sender<BusMessage>,
        slash: Option<Arc<SlashRegistry>>,
        channels: rclaw_core::RuntimeChannelInfo,
        bots: Arc<crate::bots::BotRegistry>,
        bot_router: Option<Arc<crate::bots::BotRouter>>,
    ) -> Self {
        let max_concurrent_turns = opts.max_concurrent_turns.clamp(1, Semaphore::MAX_PERMITS);
        // 系统提示按宿主三态生成：桌面/Termux 与注册表无关（零回归），APK 宿主按
        // 实际注册工具裁剪（不宣称不存在的 shell/CLI 能力）。
        let base_system_prompt = Arc::new(context::build_system_prompt_for_tools(
            &layout,
            &memory,
            opts.recent_days,
            slash
                .as_ref()
                .and_then(|s| s.web_search_control())
                .as_deref(),
            tools.schemas(),
        ));
        let execution_limit = Arc::new(Semaphore::new(max_concurrent_turns));
        let active = Arc::new(Mutex::new(HashMap::new()));
        let history =
            HistoryLoader::new(&session, &layout, &opts, &channels, execution_limit.clone());
        let gate = Arc::new(QuiescenceGate::new());
        let reviews = Arc::new(ReviewLifecycle::new(
            provider.clone(),
            review_provider,
            &memory,
            &layout,
            &opts,
            outbound_tx.clone(),
            &channels,
            gate.clone(),
            bots.clone(),
        ));
        // 附件读取授权（R19-01）：以持久记录为准。查找限定在会话自己的行里，
        // 发送被拒/取消不留许可，重启/淘汰后历史仍可读，删除会话即撤销。
        {
            let store = session.clone();
            rclaw_tools::files::set_attachment_lookup_hook(Arc::new(
                move |channel: &str, chat_id: &str, send_id: &str, index: usize| {
                    store
                        .find_attachment_ref(channel, chat_id, send_id, index)
                        .ok()
                        .flatten()
                        .map(|found| rclaw_tools::files::PersistedAttachment {
                            file_name: found.file_name,
                            sha256: found.sha256,
                            size: found.size,
                        })
                },
            ));
        }
        TurnManager {
            active,
            observer: OnceLock::new(),
            provider,
            session,
            memory,
            layout,
            base_system_prompt,
            tools,
            opts,
            outbound_tx,
            slash,
            channels,
            bots,
            bot_router,
            execution_limit,
            history,
            reviews,
            gate,
            effect_ledger: Mutex::new(HashMap::new()),
            merges: Mutex::new(sync::MergeState::default()),
            drop_notices: Mutex::new(HashMap::new()),
            drop_notice_inflight: Arc::new(AtomicUsize::new(0)),
            reject_inflight: Mutex::new(HashMap::new()),
            overflow_hints: Mutex::new(HashSet::new()),
            sync: OnceLock::new(),
        }
    }

    /// 安装 turn 生命周期观察者（见 [`TurnObserver`]）。每实例只接受一次：重复安装
    /// 被忽略并返回 false，已安装的观察者不被替换。
    pub fn set_turn_observer(&self, observer: Arc<dyn TurnObserver>) -> bool {
        self.observer.set(observer).is_ok()
    }

    /// 调用观察者回调并吞掉其 panic：观察者是宿主插件，它的缺陷不该毒化 active 锁
    /// （begun 处于锁内）、打断 turn，或在守卫 Drop 里（ended）引发双重 panic 中止进程。
    fn observe(&self, what: &'static str, call: impl FnOnce(&dyn TurnObserver)) {
        self.observe_map(what, call);
    }

    /// [`observe`](Self::observe) 的带返回值形态：无观察者 / 回调 panic → `None`。
    fn observe_map<R>(
        &self,
        what: &'static str,
        call: impl FnOnce(&dyn TurnObserver) -> R,
    ) -> Option<R> {
        let observer = self.observer.get()?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| call(observer.as_ref()))) {
            Ok(value) => Some(value),
            Err(_) => {
                tracing::error!("turn 生命周期观察者 {what} 回调 panic，已忽略");
                None
            }
        }
    }

    /// 把观察者交回的控制消息投进 outbound 队列：与最终回复同档 `send().await`（满载等位、
    /// 不丢；接收端已关则放弃）。`cancel` 由 ReAct 环内的调用点传入——用户取消时不再为
    /// 一条面板事件等位（中断批次由取消清理补报 finished，已结束的批次由宿主 turn 收尾
    /// 的增量拉取兜底）；令牌已触发时仍试一次 `try_send`：有空位就立刻投出去（刚结束的
    /// 批次不必等下一次增量拉取才消掉「推断已中断」），满载才放弃。取消清理里的补报本身
    /// 不传（令牌已触发，必须等位投递）。
    async fn deliver_control(&self, control: BusMessage, cancel: Option<&CancellationToken>) {
        match cancel {
            Some(cancel) if cancel.is_cancelled() => {
                if let Err(error) = self.outbound_tx.try_send(control) {
                    tracing::debug!("turn 已取消，控制消息放弃投递（队列满 / 已关）: {error}");
                }
            }
            Some(cancel) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        tracing::debug!("turn 取消，等位中的控制消息放弃投递");
                    }
                    _ = self.outbound_tx.send(control) => {}
                }
            }
            None => {
                let _ = self.outbound_tx.send(control).await;
            }
        }
    }

    fn observe_begun(&self, msg: &BusMessage) {
        self.observe("turn_begun", |observer| observer.turn_begun(msg));
    }

    fn observe_terminal(&self, msg: &BusMessage, reply: &str) {
        self.observe("turn_terminal", |observer| {
            observer.turn_terminal(msg, reply)
        });
    }

    fn observe_ended(&self, msg: &BusMessage) {
        self.observe("turn_ended", |observer| observer.turn_ended(msg));
    }

    /// 观察者是否关心这条消息的工具事件：无观察者 / 宿主不看该会话时为 false，调用方
    /// 据此跳过载荷组装（入参解析、裁剪、结果预览）。谓词 panic 视为不关心。
    fn tool_events_wanted(&self, msg: &BusMessage) -> bool {
        let Some(observer) = self.observer.get() else {
            return false;
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            observer.wants_tool_events(msg)
        }))
        .unwrap_or_else(|_| {
            tracing::error!("turn 生命周期观察者 wants_tool_events 回调 panic，已忽略");
            false
        })
    }

    /// 一批 tool_calls 即将执行：组装列表级载荷（入参裁剪 + Manifest 工具的 skill 归属）
    /// 并上报；返回宿主交回的控制消息，调用方以 [`deliver_control`](Self::deliver_control)
    /// 投递。无观察者 / 宿主不看该会话时不做任何序列化工作。
    fn observe_tool_calls_begun(
        &self,
        msg: &BusMessage,
        iter: u32,
        outcome: &rclaw_core::ChatOutcome,
        state: &TurnState,
    ) -> Option<BusMessage> {
        if !self.tool_events_wanted(msg) {
            return None;
        }
        let calls = outcome
            .tool_calls
            .iter()
            .map(|tc| {
                let parsed = serde_json::from_str::<Value>(&tc.input)
                    .unwrap_or_else(|_| Value::String(tc.input.clone()));
                let (input, input_truncated) = tool_events::brief_input(&parsed);
                tool_events::ToolCallBegun {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    input,
                    input_truncated,
                    skill: state
                        .dynamic
                        .get(&tc.name)
                        .map(|tool| tool.skill_name().to_string()),
                }
            })
            .collect();
        let batch = tool_events::ToolBatchBegun { iter, calls };
        self.observe_map("tool_calls_begun", |observer| {
            observer.tool_calls_begun(msg, &batch)
        })
        .flatten()
    }

    /// 一批 tool_calls 的结果已产生（前台路径：已落库，`assistant_msg_id = Some`）；返回
    /// 宿主交回的控制消息，调用方以 [`deliver_control`](Self::deliver_control) 投递。
    fn observe_tool_calls_finished(
        &self,
        msg: &BusMessage,
        iter: u32,
        assistant_msg_id: Option<i64>,
        tool_result: &Message,
        metas: &[rclaw_store::ToolCallMetaRecord],
    ) -> Option<BusMessage> {
        if !self.tool_events_wanted(msg) {
            return None;
        }
        let batch = tool_events::ToolBatchFinished::from_results(
            iter,
            assistant_msg_id,
            &tool_result.content,
            metas,
        );
        self.observe_map("tool_calls_finished", |observer| {
            observer.tool_calls_finished(msg, &batch)
        })
        .flatten()
    }

    // ---- active map 访问：全部走同步辅助函数 ----
    //
    // 为什么不直接在 async 方法里 `self.active.lock()`：std 与 tokio 的 `MutexGuard` 都是
    // `!Send`（tokio 的 MutexGuard 只实现 Sync、不实现 Send；std 的同理）。一旦某个 async
    // 方法的 future 结构里出现 guard 字段，该 future 就变成 `!Send`，无法被 `tokio::spawn`
    // 跨线程执行（agent loop 的 run / 各 turn 任务都是 spawned）。把锁操作收进【同步】辅助函数，
    // guard 只活在同步调用栈上、绝不进入任何 async future 的状态，于是 future 仍是 `Send`。
    // 这些临界段都是纯同步操作（无 await），用 `std::sync::Mutex` 即可。

    /// 同步：取该会话的跨 turn 回执账本快照（turn 开始时注入新 [`Run`]）。
    fn ledger_seed(&self, channel: &str, chat_id: &str) -> Vec<ArchivedEffect> {
        self.effect_ledger
            .lock()
            .expect("effect ledger 锁未被毒化")
            .get(&(channel.to_string(), chat_id.to_string()))
            .map(|receipts| receipts.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 同步：把本 turn 的成功副作用回执追加进会话账本（容量 [`EFFECT_LEDGER_CAP`]，
    /// 超出淘汰最旧）。成功 / 拒绝 / 取消收尾都调用——副作用已真实发生。
    ///
    /// 入账时截断 input：账本只用于动作类别核对（shell 命令 / memory 操作 / 技能
    /// 动作），文件内容等大字段没有对账价值，不截断则 write 型回执会把整个文件
    /// 内容长期留在内存里。
    fn ledger_extend(&self, channel: &str, chat_id: &str, receipts: Vec<ArchivedEffect>) {
        if receipts.is_empty() {
            return;
        }
        let mut ledger = self.effect_ledger.lock().expect("effect ledger 锁未被毒化");
        let entry = ledger
            .entry((channel.to_string(), chat_id.to_string()))
            .or_default();
        for receipt in receipts {
            entry.push_back(reduce_ledger_receipt_input(receipt));
        }
        while entry.len() > EFFECT_LEDGER_CAP {
            entry.pop_front();
        }
    }

    /// 同步：删除单个会话的账本（[`Self::forget_session`] 调用）。被删会话的历史
    /// 回执不能再给新会话的动作声明作证；同时防止聊天 id 反复增删把账本撑大。
    fn ledger_forget(&self, channel: &str, chat_id: &str) {
        self.effect_ledger
            .lock()
            .expect("effect ledger 锁未被毒化")
            .remove(&(channel.to_string(), chat_id.to_string()));
    }

    /// 同步：清空全部会话的账本（`/clear confirm` 删除事务提交后调用）。
    fn ledger_clear_all(&self) {
        self.effect_ledger
            .lock()
            .expect("effect ledger 锁未被毒化")
            .clear();
    }

    /// 同步：某会话（含其 cron 分键）此刻是否还有活动 turn。宿主删除会话前用它拒绝
    /// 「边跑边删」——否则 turn 收尾时会把消息 / 检查点写回刚清空的 chat。事件通道已关闭
    /// 的僵尸条目（turn 主体已退出、外壳尚未自移除）不算。
    pub fn is_session_busy(&self, channel: &str, chat_id: &str) -> bool {
        self.active
            .lock()
            .expect("active map 锁未被毒化")
            .iter()
            .any(|(key, turn)| {
                key.channel == channel && key.chat_id == chat_id && !turn.event_tx.is_closed()
            })
    }

    /// 同步：该会话是否有「终局回复尚未投递」的活动 turn。命令回复的 intermediate
    /// 标记用它（区别于 [`Self::is_session_busy`]）：终局已投递、外壳尚未清理的 turn
    /// 不算忙——否则紧随终局之后的命令回复被标成 intermediate，桌面端已为命令重新
    /// 置位的忙碌态没有任何后续消息来解除，排队消息全部卡住。
    fn turn_pending_delivery(&self, channel: &str, chat_id: &str) -> bool {
        self.active
            .lock()
            .expect("active map 锁未被毒化")
            .iter()
            .any(|(key, turn)| {
                key.channel == channel
                    && key.chat_id == chat_id
                    && !turn.event_tx.is_closed()
                    && !turn.final_delivered
            })
    }

    /// 同步：标记该 turn 的终局回复已投递（outbound 发出后立即调用）。按事件通道
    /// 身份校验条目——旧 turn 主体结束到外壳清理之间，路由层可能已用同 key 换上
    /// 新 turn，无条件按 key 标记会把新 turn 误标成「已投递」（其命令回复会提前
    /// 解除忙碌态、放行排队消息）。
    fn mark_final_delivered_if_same(&self, key: &TurnKey, event_tx: &mpsc::Sender<Interjection>) {
        let mut active = self.active.lock().expect("active map 锁未被毒化");
        if let Some(turn) = active.get_mut(key) {
            if turn.event_tx.same_channel(event_tx) {
                turn.final_delivered = true;
            }
        }
    }

    /// 同步：取某会话活动 turn 的插队事件发送端（克隆），不持有锁返回。
    fn active_event_tx(&self, key: &TurnKey) -> Option<mpsc::Sender<Interjection>> {
        self.active
            .lock()
            .expect("active map 锁未被毒化")
            .get(key)
            .map(|t| t.event_tx.clone())
    }

    /// 同步：取消同一回复目标下的全部活动 turn。
    ///
    /// 返回 `(匹配任务数, 是否全部早已处于取消状态)`。Cron turn 会额外按 job id 分键，
    /// 因此用户侧 `/cancel` 不能再只查普通的 `cron_job_id=None` 键。
    fn active_cancel_session(&self, channel: &str, chat_id: &str) -> (usize, bool) {
        let mut active = self.active.lock().expect("active map 锁未被毒化");
        active.retain(|key, turn| {
            key.channel != channel || key.chat_id != chat_id || !turn.event_tx.is_closed()
        });

        let mut matched = 0usize;
        let mut all_already_cancelled = true;
        for (key, turn) in active.iter_mut() {
            if key.channel == channel && key.chat_id == chat_id {
                matched += 1;
                // 与提交互斥：持执行锁置取消，提交要么先写完、要么看到取消。
                let _gate = turn.commit.lock().ok();
                if !turn.cancel.is_cancelled() {
                    all_already_cancelled = false;
                    turn.cancel.cancel();
                }
                // 取消确认即标记「不再有终局投递」：取消清理刻意不发收尾回复，而
                // turn 还要跑到下一个取消点才真正退出——这中间到达的命令回复若按
                // intermediate 投，桌面端忙碌态会永久卡住。
                turn.final_delivered = true;
            }
        }
        (matched, matched > 0 && all_already_cancelled)
    }

    /// 交接级取消：只取消指定 handoff 的 turn（迟到帧不得打中同会话下一轮）。
    fn active_cancel_handoff(&self, channel: &str, chat_id: &str, handoff_id: u64) -> bool {
        let mut active = self.active.lock().expect("active map 锁未被毒化");
        active.retain(|key, turn| {
            key.channel != channel || key.chat_id != chat_id || !turn.event_tx.is_closed()
        });
        let mut matched = false;
        for (key, turn) in active.iter_mut() {
            if key.channel == channel
                && key.chat_id == chat_id
                && turn.handoff_id == Some(handoff_id)
            {
                matched = true;
                let _gate = turn.commit.lock().ok();
                turn.cancel.cancel();
                turn.final_delivered = true;
            }
        }
        matched
    }

    /// 本会话当前活动 turn 的提交互斥（取消与最终写入共用）。
    pub(crate) fn commit_gate_for(&self, channel: &str, chat_id: &str) -> Option<Arc<Mutex<()>>> {
        let active = self.active.lock().ok()?;
        active
            .iter()
            .find(|(key, turn)| {
                key.channel == channel && key.chat_id == chat_id && !turn.event_tx.is_closed()
            })
            .map(|(_, turn)| turn.commit.clone())
    }

    /// 同步：仅当 map 中的条目仍是同一条事件通道时移除它。
    ///
    /// 这是一个窄窗口兜底：turn 主体可能已经退出并关闭 `event_rx`，但外壳任务还没来得及
    /// 从 active map 自移除。此时路由层拿到的 `event_tx` 已关闭，必须清掉对应僵尸条目后
    /// 再启动新 turn；但不能误删已经被其它路径新建的活动 turn。正常 turn 收尾也复用它来
    /// 确保只删除自己的 active 条目。
    fn active_remove_if_same_event_tx(
        &self,
        key: &TurnKey,
        tx: &mpsc::Sender<Interjection>,
    ) -> bool {
        let mut active = self.active.lock().expect("active map 锁未被毒化");
        let same = active
            .get(key)
            .is_some_and(|turn| turn.event_tx.same_channel(tx));
        if same {
            active.remove(key);
        }
        same
    }

    /// 路由一条 inbound 消息（agent loop 的唯一调用入口）。
    ///
    /// 顺序：
    /// 1. `/cancel`（仅真实用户消息）→ 取消当前会话 running turn 或回送「无任务」提示；
    /// 2. 其它已知斜杠命令（`/skills` / `/llmodel` / `/help` 等）→ 路由层即时处理，不进 LLM / session；
    ///    例外：`/workflow <请求>` 展开为 prompt、`/goal <目标>` 先落库再展开为「立即开工」
    ///    指令，两者都把同一条消息继续交给下面的 turn 路由；
    /// 3. 已有活动 turn → 把新输入作为插队事件投递给该 turn（在下一个安全点处理）；
    /// 4. 无活动 turn → 为该会话启动一个新 turn 任务。
    ///
    /// 注意：agent loop 里对 `route` 的调用是串行的，但 leftover 重路由可能从 turn 外壳
    /// 任务再次进入（见 `run_turn` 收尾）；「检查 active → 插入 active」的竞态由
    /// `spawn_turn` 的 double-check 兜底，因此仍需与 turn 任务的自移除互斥。
    pub async fn route(self: &Arc<Self>, msg: BusMessage) {
        // 多端同步的配对码打进了对话里：不记日志、不落会话、不交给模型。
        let Some(msg) = self.intercept_pairing_code(msg).await else {
            return;
        };
        if msg.source() == MessageSource::User {
            tracing::info!(
                channel = ?msg.channel,
                chat_id = ?msg.chat_id,
                input = ?msg.content,
                "用户原始输入"
            );
        }

        // `/workflow <请求>`：不拦截为运行时命令，而是展开成 prompt 再走正常 turn。
        // 历史 / UI 保留原文（display_content），模型读展开文本（model_content）。
        let msg = match workflow_command_expansion(&msg) {
            WorkflowExpansion::NotWorkflow => msg,
            WorkflowExpansion::Usage => {
                // 用法提示也是该提交的终态（r43 P1-4）：走命令回复出口带上原
                // 提交的 client_ref（迟到不误结算新提交），会话忙碌时按
                // intermediate 投递（不提前解除忙碌态）。
                self.send_command_reply_ref(
                    &msg.channel,
                    &msg.chat_id,
                    "用法：/workflow <请求>  —— 设计并运行一个动态工作流。".to_string(),
                    msg.client_ref(),
                )
                .await;
                return;
            }
            WorkflowExpansion::Expanded(model) => msg.expand_model_content(model),
        };

        // 会话已确认删除（行域标记）：先于 dispatch 丢弃——按键级副作用
        // （/goal 等）也不得越权。绑定换代后新行的消息不受该标记影响。
        let prekey = TurnKey::from_msg(&msg);
        // 【/cancel 豁免】：停止是控制语义（停止命令处理缺行会话、墓碑键上
        // 的新 turn），不得被删除状态拦截——否则绑定新行的 turn 能启动却
        // 无法停止。dispatch 的 Cancel 分支有同样的例外。
        if msg.content.trim() != "/cancel"
            && self.deleted_blocks(&prekey.channel, &prekey.chat_id, msg.expected_record_id())
        {
            self.reject_deleted_detached(&msg);
            return;
        }
        // 行身份（桌面发送携带 expected_record_id）在【任何会话级副作用之前】
        // 对库复核：记录已删除 / 同键换行（导入、恢复、同步建行）都会让身份失配
        // ——失配即终止回执后丢弃，`/goal` 等按键副作用与插队写入不得越权。
        // 读库放 blocking 线程（串行路由不持运行时锁等待连接）；失败按
        // fail-closed 处理（身份无法验证就不放行，回执让用户可重发）。
        let expected = msg.expected_record_id();
        if let Some(expected) = expected {
            let session = self.session.clone();
            let channel = msg.channel.clone();
            let chat_id = msg.chat_id.clone();
            let row =
                tokio::task::spawn_blocking(move || session.session_row_id(&channel, &chat_id))
                    .await;
            match row {
                Ok(Ok(Some(actual))) if actual != expected => {
                    self.reject_deleted_detached(&msg);
                    return;
                }
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {
                    tracing::warn!(
                        "路由前行主键复核失败/缺行，按失配丢弃 ({}:{})",
                        msg.channel,
                        msg.chat_id
                    );
                    self.reject_deleted_detached(&msg);
                    return;
                }
                Ok(Ok(Some(_))) => {}
            }
        }

        // `/goal <目标>` 设定成功后由 `dispatch` 返回 [`commands::DispatchOutcome::StartTurn`]：
        // 命令的副作用（写 kv + 回执）已完成，但这条消息本身要作为 turn 输入继续路由，
        // 用户不再需要补发一条消息才开工。
        let msg = match commands::dispatch(self, &msg).await {
            commands::DispatchOutcome::NotHandled => msg,
            commands::DispatchOutcome::Handled => return,
            commands::DispatchOutcome::StartTurn(mut msg) => {
                // 展开出的 turn 输入可能丢失附带身份：把核验过的行主键补回去，
                // 让 spawn_turn 的锁内二次核验仍然有效。
                if msg.expected_record_id().is_none() {
                    if let Some(expected) = expected {
                        *msg = msg.with_expected_record_id(expected);
                    }
                }
                *msg
            }
        };

        let key = TurnKey::from_msg(&msg);

        // 会话已确认删除（行域标记按绑定行判定）：终止回执（结算已接受的发送）
        // 后丢弃——排在停放项后面的静默丢弃同样会让忙碌悬挂。
        // 【/cancel 同前检豁免】。
        if msg.content.trim() != "/cancel"
            && self.deleted_blocks(&key.channel, &key.chat_id, msg.expected_record_id())
        {
            self.reject_deleted_detached(&msg);
            return;
        }
        // 这个会话有消息启动不了 turn、还在等重投：后到的排在它们后面，不能抢先。
        if self.queue_behind_parked(&msg) {
            return;
        }
        match self.offer(&key, &msg) {
            Spawned::Yes => {}
            Spawned::Dropped => {} // 会话已确认删除 / 行身份失配：终止回执（结算已接受的发送）后丢弃。
            Spawned::Discarded => self.reject_deleted_detached(&msg), // 合入是毫秒级的，拿着静默门的操作（多端同步装技能、分叉、技能整理）多半也
            // 很短：不当场回「请稍后重试」、也不把定时任务的消息丢掉，交给重投任务稍后
            // 再试，不占路由循环。等过上限还启动不了才回复忙（见 `park`）。
            Spawned::Merging(gate_generation) | Spawned::GateHeld(gate_generation) => {
                self.park(msg, gate_generation)
            }
        }
    }

    /// 把一条消息交给它的会话：有活动 turn 就作为插队事件投递，没有就启动新 turn。同步、
    /// 不阻塞；`route` 与同步合入之后的重投（[`Self::park`]）共用。
    fn offer(self: &Arc<Self>, key: &TurnKey, msg: &BusMessage) -> Spawned {
        // 1) 已有活动 turn → 投递插队事件（同步取发送端，再用 try_send 不阻塞路由）。
        //
        // 这里命中的一定是【同一个 TurnKey】。不同 `(channel, chat_id)`，或同一回复目标下
        // 不同 `cron_job_id`，不会看见这个 active 条目，会直接走下面的 `spawn_turn`。
        // 对于同 key 的用户 / heartbeat / 旧式无 job id Cron，仍不能并行另开 turn：它们可能
        // 共享 session 与用户可见回复顺序，因此先进入事件队列，之后按原始 MessageSource
        // 重路由成新 turn。
        //
        // 若撞上「event_rx 已关闭但 active 条目尚未清理」的窄窗口，清掉同一条旧通道后重试，
        // 避免把消息投给已结束的 turn 或在 spawn_turn 的双重检查里丢失。
        loop {
            if let Some(tx) = self.active_event_tx(key) {
                // 行身份核验（插队【接受】边界）：绑定旧行的消息不得插入同键
                // 换代后的新 turn——先按行域标记内存判定，再对【实际行】核读
                // （连续换代 R1→R2→R3 的旧墓碑会被覆盖，内存判定拦不住；阻塞
                // 读为 P2-2 记录在案的有意取舍）。
                if self.deleted_blocks(&key.channel, &key.chat_id, msg.expected_record_id()) {
                    return Spawned::Discarded;
                }
                if let Some(expected) = msg.expected_record_id() {
                    match self.session.session_row_id(&key.channel, &key.chat_id) {
                        Ok(Some(actual)) if actual != expected => {
                            return Spawned::Discarded;
                        }
                        Ok(None) | Err(_) => {
                            return Spawned::Discarded;
                        }
                        Ok(Some(_)) => {}
                    }
                }
                // 用 clone 投递：通道关闭时 msg 仍完整，可在清理 stale 条目后继续使用。
                match tx.try_send(Interjection::AppendMessage(msg.clone())) {
                    Ok(()) => return Spawned::Yes,
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        // MVP 不阻塞路由：插队队列满时丢弃并告警（极端情况，队列容量 32 已很大）。
                        tracing::warn!(
                            "turn 插队队列已满，丢弃补充输入 ({}:{})",
                            key.channel,
                            key.chat_id
                        );
                        // C2：被丢弃的 Web 发送必须在这里收口票据，否则永远停在 pending
                        //（设计 §4.1：交接处的丢弃由丢弃方承担收尾），并给用户失败回执。
                        self.reject_pending_web_ticket(msg);
                        self.notify_dropped(msg);
                        return Spawned::Dropped;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        // 窄窗口：turn 任务已退出但还没来得及从 active 移除。
                        if self.active_remove_if_same_event_tx(key, &tx) {
                            tracing::debug!(
                                "turn 事件通道已关闭，已移除僵尸 active 条目后重试 ({}:{})",
                                key.channel,
                                key.chat_id
                            );
                            continue;
                        }
                        // 条目已被其它路径替换，重试读取最新 active。
                        continue;
                    }
                }
            } else {
                // 2) 无活动 turn → 启动新 turn 任务。
                return self.spawn_turn(msg.clone());
            };
        }
    }

    /// 队列满丢弃时的失败回执（不阻塞路由；R4 P2-05，R5/R6 P2-02）。
    ///
    /// - 中间态：用户还在等原 turn 的结果，这条提示不能像终局消息那样结算忙碌态；
    /// - 可靠交付：`must_deliver` 让分发器在 route 队列满时走滞留车道（不按进度
    ///   增量 dead-letter），超时兜底也用最终回复的宽限；
    /// - outbound 满时独立任务等待容量（路由不阻塞）；真正失败只剩「接收端已关闭」。
    fn notify_dropped(&self, msg: &BusMessage) {
        self.notify_dropped_inner(msg);
    }

    fn notify_dropped_inner(&self, msg: &BusMessage) {
        if msg.source() != MessageSource::User {
            return;
        }
        // R7 P2-02：同一会话合并同类回执（有界去重表），持续拥塞不放大任务数。
        // 插队队列满只发中间态提示（运行中 turn 收尾自会解除忙碌）；停放队列满
        // 的用户提交不再走这里——它们经 `settle_expired_detached` 等会话空闲后
        // 按提交合并结算（终态，不吞不抢）。
        {
            let now = Instant::now();
            let mut notices = self
                .drop_notices
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if notices
                .get(&(msg.channel.clone(), msg.chat_id.clone()))
                .is_some_and(|last| now.duration_since(*last) < DROP_NOTICE_MIN_INTERVAL)
            {
                return;
            }
            notices.insert((msg.channel.clone(), msg.chat_id.clone()), now);
            if notices.len() > DROP_NOTICE_MAP_CAP {
                notices.retain(|_, at| now.duration_since(*at) < DROP_NOTICE_MIN_INTERVAL);
                if notices.len() > DROP_NOTICE_MAP_CAP {
                    notices.clear();
                }
            }
        }
        let outbound = self.outbound_tx.clone();
        let channel = msg.channel.clone();
        let chat_id = msg.chat_id.clone();
        // R8 P2-02：在途任务固定上限——持续受阻时不再无限堆积等待任务。
        let inflight = self.drop_notice_inflight.clone();
        if inflight.fetch_add(1, Ordering::Relaxed) >= DROP_NOTICE_INFLIGHT_CAP {
            inflight.fetch_sub(1, Ordering::Relaxed);
            tracing::warn!(
                "丢弃回执在途任务已达上限，本次回执放弃 ({}:{})",
                channel,
                chat_id
            );
            return;
        }
        let client_ref = msg.client_ref().map(str::to_string);
        tokio::spawn(async move {
            let mut notice = BusMessage::new(
                channel.clone(),
                chat_id.clone(),
                "⏳ 消息太多，已丢弃本次发送，请稍后重试",
            )
            .with_must_deliver();
            // 终态口径带提交关联（UI 按 isCurrentSubmission 结算该提交的忙碌态）；
            // 中间态也带上（过程提示可归属到提交，不参与忙碌结算）。
            if let Some(client_ref) = client_ref {
                notice = notice.with_client_ref(client_ref);
            }
            notice = notice.with_intermediate();
            if outbound.send(notice).await.is_err() {
                tracing::warn!("丢弃回执未投递：outbound 已关闭 ({}:{})", channel, chat_id);
            }
            inflight.fetch_sub(1, Ordering::Relaxed);
        });
    }

    /// `/compact` 在 active map 里的登记键：`cron_job_id` 维度取一个 cron job 不会用的
    /// 名字，与普通 turn（`None`）和 cron turn 都不同——普通消息仍按自己的键开新 turn；
    /// `/cancel`、同会话的第二个 `/compact` 按 `(channel, chat_id)` 匹配时能看到它。
    fn compact_active_key(channel: &str, chat_id: &str) -> TurnKey {
        TurnKey {
            channel: channel.to_string(),
            chat_id: chat_id.to_string(),
            cron_job_id: Some(COMPACT_ACTIVE_JOB.to_string()),
        }
    }

    /// 一个 turn 实际发出的静态工具面：注册表全量滤除用户禁用项 → 滤除 /search dis 的
    /// backend 直连工具（控制面执行闸之外的工具面同步）→ Bot Mode 再滤除该 bot 定义里
    /// `denied_tools` 收窄的工具。`run_turn_inner`、`/compact` 记 rapid-refill 地板、`/context`
    /// 估算用量都走这一口径：地板与轮内估算必须同单位，否则 bot 会话里 5% 回升的比较会
    /// 偏严或偏松。
    fn request_tool_schemas(&self, persona: Option<&crate::bots::BotPersona>) -> Vec<ToolSchema> {
        let mut static_schema = static_request_schemas(
            &self.tools,
            self.slash
                .as_ref()
                .and_then(|s| s.web_search_control())
                .as_deref(),
        );
        if let Some(denied) = persona.map(|p| p.def.denied_tools.as_slice()) {
            if !denied.is_empty() {
                static_schema.retain(|schema| !denied.contains(&schema.name));
            }
        }
        static_schema
    }

    /// 同步：除 `own` 之外，该会话是否还有与历史视图相关的活动 turn（`/compact` 落库前的
    /// 复查）。僵尸条目（事件通道已关闭）不算，口径同 [`Self::is_session_busy`]；cron 轮次
    /// 不算，见 [`ActiveTurn::touches_history`]。
    fn has_other_active_turn(&self, channel: &str, chat_id: &str, own: &TurnKey) -> bool {
        self.active
            .lock()
            .expect("active map 锁未被毒化")
            .iter()
            .any(|(key, turn)| {
                key != own
                    && key.channel == channel
                    && key.chat_id == chat_id
                    && turn.touches_history
                    && !turn.event_tx.is_closed()
            })
    }

    /// `/compact`：手动立即压缩当前会话（ZCode Layer 1 manual `/compact` 的移植面）。
    ///
    /// 与自动压缩共用同一套摘要 / 确定性 fallback / compaction boundary 管线，但忽略阈值与
    /// 防抖（用户显式意图优先）；有活动 turn 时拒绝（它持有的内存视图不会看到新 boundary）。
    ///
    /// 并发口径：本命令在独立任务上运行（见 `commands::dispatch`），不【关】全局静默门——
    /// 摘要 LLM 调用可达一分钟，关门会让其它会话也无法开 turn。但它和 turn 一样【占】一个
    /// 门槽位并登记进 active map，于是：
    /// - `/clear` / skill 生命周期 / curator 归档拿不到门，不会在摘要生成到一半时删掉本次
    ///   boundary 要落的会话（落库时才报「会话不存在」、防抖状态在清空后复活）；
    /// - `/cancel` 能取消它（摘要调用中止、历史不动）；
    /// - 同会话的第二个 `/compact` 与「开始前」检查在同一把锁内互斥，不会重复落两条 boundary；
    /// - 摘要调用与顶层 turn 共享 `execution_limit`（与 load 期压缩一致）。
    ///
    /// 普通消息仍按自己的键开新 turn：落库前再查一次本会话有无【其它】活动 turn，有则放弃
    /// （历史未改动）。残余窗口（复查与 append 之间）由 store 的锚点校验兜底：即便 boundary
    /// 落在 turn 之后，也只是该 turn 的内存视图比库里长，不会损坏历史。
    /// 单测/内部直连入口：等同「无入口门禁 + 非重投」。生产 `/compact` 走
    /// [`Self::handle_compact_admitted`]，携带提交时的 CompactAdmission 事实。
    #[allow(dead_code)]
    async fn handle_compact(
        &self,
        channel: &str,
        chat_id: &str,
        expected_row: Option<i64>,
    ) -> String {
        // 默认按「无入口门禁、非重投」处理（CLI 直连 / 单测）。桌面受守卫 IPC 的
        // `/compact` 走 `handle_compact_admitted`，携带提交时的 CompactAdmission 事实。
        // 行绑定与见证等价（Some(id) ≈ Exact(id)，None = 无约束）。
        let witness = match expected_row {
            Some(id) => commands::RecordWitness::Exact(id),
            None => commands::RecordWitness::Any,
        };
        self.handle_compact_admitted(channel, chat_id, false, false, witness, None)
            .await
    }

    async fn handle_compact_admitted(
        &self,
        channel: &str,
        chat_id: &str,
        entry_ok: bool,
        from_replay: bool,
        witness: commands::RecordWitness,
        client_ref: Option<String>,
    ) -> String {
        if !self.gate.try_begin_turn() {
            return "⏳ 系统正在执行清理 / 维护操作，/compact 已中止，请稍后重试。".to_string();
        }
        // 行见证在【取底本之前】对库核验（快照与水位是后续全部副作用的底本，
        // 底本必须来自预期行）：Exact 失配 / 缺行 / 读失败一律中止并给用户可见
        // 回执（终态回执已由 worker 的失配分支结算，这里不再叠加）；Absent
        // 见证（占位首发提交）遇到「已存在行」同样中止——提交后、读底本前的
        // 同键导入建行不得被本次压缩当作底本（fail closed）。
        match witness {
            commands::RecordWitness::Exact(expected) => {
                match self.session.session_row_id(channel, chat_id) {
                    Ok(Some(actual)) if actual != expected => {
                        self.gate.end_turn();
                        return "会话记录已变化，压缩未执行。".to_string();
                    }
                    Ok(None) | Err(_) => {
                        self.gate.end_turn();
                        return "会话记录已变化，压缩未执行。".to_string();
                    }
                    Ok(Some(_)) => {}
                }
            }
            commands::RecordWitness::Absent => {
                if self
                    .session
                    .session_row_id(channel, chat_id)
                    .map(|row| row.is_some())
                    .unwrap_or(true)
                {
                    self.gate.end_turn();
                    return "会话记录已变化，压缩未执行。".to_string();
                }
            }
            commands::RecordWitness::Any => {}
        }
        let own_key = Self::compact_active_key(channel, chat_id);
        let cancel = CancellationToken::new();
        let (event_tx, event_rx) = mpsc::channel(1);
        {
            let mut active = self.active.lock().expect("active map 锁未被毒化");
            if self.merge_registered(channel, chat_id).0 {
                self.gate.end_turn();
                return "⏳ 该会话正在合入同步消息，/compact 已中止，请稍后重试。".to_string();
            }
            // 僵尸条目（turn 主体已退出、外壳尚未自移除）不算活动 turn（同 is_session_busy）；
            // 同 chat 的 cron 轮次不碰会话历史，也不算（见 ActiveTurn::touches_history）。
            if active.iter().any(|(key, turn)| {
                key.channel == channel
                    && key.chat_id == chat_id
                    && turn.touches_history
                    && !turn.event_tx.is_closed()
            }) {
                drop(active);
                self.gate.end_turn();
                return "⏳ 该会话有正在运行的任务，/compact 已中止：请先 /cancel 或等其结束后重试。"
                    .to_string();
            }
            active.insert(
                own_key.clone(),
                ActiveTurn {
                    cancel: cancel.clone(),
                    event_tx: event_tx.clone(),
                    touches_history: true,
                    final_delivered: false,
                    handoff_id: None,
                    commit: Arc::new(Mutex::new(())),
                    started: std::time::Instant::now(),
                },
            );
        }
        // 任何退出路径（含取消）都移除 active 条目并释放门槽位（守卫活到函数结束）。
        let registration = CompactRegistration {
            manager: self,
            key: own_key.clone(),
            event_tx,
            _event_rx: event_rx,
            observed: {
                let mut observed =
                    BusMessage::new(channel.to_string(), chat_id.to_string(), "/compact");
                // 结束事件的提交标识（r11 P1）：压缩 panic / 取消时命令回复不发，
                // 前端靠 observed 的 client_ref 匹配 busyOwner 结算忙碌。
                if let Some(client_ref) = client_ref.as_deref() {
                    observed = observed.with_client_ref(client_ref.to_string());
                }
                observed
            },
        };
        // 生命周期观察者：登记成功即上报「已启动」（宿主显示忙碌）；配对的 ended 由守卫
        // 的 Drop 上报，覆盖取消 / 失败 / panic 等全部退出路径。先建守卫再上报：观察者
        // 若 panic，守卫仍会清理 active 条目与门槽位。
        self.observe_begun(&registration.observed);
        let persona = self.bots.persona_for_chat(channel, chat_id);
        let turn_memory = persona
            .as_ref()
            .map(|p| p.memory.clone())
            .unwrap_or_else(|| self.memory.clone());
        let provider = persona
            .as_ref()
            .and_then(|p| p.provider.clone())
            .unwrap_or_else(|| self.provider.clone());
        // 摘要计划的底本与落库守卫的水位来自**同一读快照**：摘要期间任何新行写入
        // （用户新消息 / 别的进程 / 同步合并）都会让落库放弃，而不是拿过期计划覆盖新状态。
        // 底本读取【带行核验】（r43 P1-3）：入口核验与本读取之间可能发生
        // 「删除 + 同键导入」，底本必须仍来自预期行——行主键与底本在同一读
        // 快照里核对，失配 / 缺行 / 读失败一律中止，不拿重建行的内容当底本。
        // Absent 见证（占位首发提交）在**同一快照**里复核「行仍不存在」：
        // 顶部预检与本读取之间的同键建行窗口在这里闭合（有行即拒绝，不压缩
        // 导入来的新记录）。
        let expected_row_for_read = match witness {
            commands::RecordWitness::Exact(id) => Some(id),
            commands::RecordWitness::Any | commands::RecordWitness::Absent => None,
        };
        let (full, plan_watermark) = match self.session.load_active_with_watermark_checked(
            channel,
            chat_id,
            expected_row_for_read,
        ) {
            Ok((history, Some(watermark), true)) => {
                // Absent 见证在底本快照里发现行：提交后同键建行，拒绝压缩。
                // 门槽位【不由这里释放】——CompactRegistration 守卫的 Drop 统一
                // end_turn（此刻登记还活着，手动释放会双次下溢计数）。
                if matches!(witness, commands::RecordWitness::Absent) {
                    return "会话记录已变化，压缩未执行。".to_string();
                }
                (fold_compaction_view(history), watermark)
            }
            Ok((_, _, false)) => {
                return "会话记录已变化，压缩未执行。".to_string();
            }
            Ok((_, None, true)) => {
                return "会话不存在（或已被删除），无法压缩。".to_string();
            }
            Err(e) => return format!("读取会话历史失败：{e}"),
        };
        // 手动压缩是用户明确的「立刻腾出上下文」：尾窗按最小保留条数
        // （`compression_tail_min_floor`，默认 8）保留，而不是自动压缩的
        // `compression_keep_recent`（默认 80）。否则压完仍是最近 80 条原文，环形用量
        // 几乎不动——用户看到的「/compact 后还是 27%」正是这个：手动与自动共用同一
        // 尾窗策略，重复压缩只是在同一稳态附近来回。token 预算仍用同一上限，
        // 巨型尾消息由 `compute_tail_start_after_head` 继续收，但不少于该下限。
        let tail_floor = self.opts.compression_tail_min_floor.max(2);
        let policy = TailPolicy {
            protect_first: self.opts.compression_protect_first,
            keep_recent: tail_floor,
            token_budget: self.opts.compression_tail_token_budget,
            min_floor: tail_floor,
        };
        // 与 load 期同一套便宜预剪枝（剥离旧媒体、摘要化 / 去重旧 tool result、裁剪大
        // tool_use input）再送摘要：否则手动压缩的摘要素材里塞满原始工具输出与图片，
        // 摘要 prompt 的 transcript 预算被它们吃光，近期对话反而进不了摘要。
        let full_len = full.len();
        let prune_protect_head = protected_head_end(
            &full,
            self.opts.compression_protect_first,
            find_latest_context_summary(&full, 0, full_len).is_some(),
        );
        let (full, pruned_count) = prune_old_tool_results(
            &full,
            self.opts.compression_prune_protect_count,
            self.opts.compression_tail_token_budget,
            prune_protect_head,
        );
        if pruned_count > 0 {
            tracing::debug!(
                "/compact 预剪枝：压缩 {pruned_count} 个旧 tool/media 输出 / 大 tool_use input ({channel}:{chat_id})"
            );
        }
        // 门槛直接用真实装配结果判断，而不是 `history_too_short_to_compress` 的粗算：
        // 已有旧摘要时实际受保护头部为 0（旧摘要必须进被摘要区），按 protect_first 粗算
        // 会把本可压缩的短会话挡掉；反过来，切不出被摘要区时也不该花一次摘要 LLM 调用。
        // 注意这里只判断「有没有可摘要区」：条数不减（相等）仍可能省 token，交给落库前的
        // 视图口径收益门判断（见下方 Completed 分支）。计划在预剪枝后的材料上装配
        // （§4.3 PreparedCompaction）：summarize 只消费，不再二次装配。
        let plan = assemble_compressed_history(&full, &policy);
        if plan.to_summarize.is_empty() {
            return format!("会话只有 {} 条消息，没有可压缩的窗口。", full.len());
        }
        let msg = BusMessage::new(channel.to_string(), chat_id.to_string(), String::new())
            .with_entry_ok(entry_ok)
            .with_replayed(from_replay);
        let sink = crate::turn::history::CompressionSink {
            memory: turn_memory,
            provider,
        };
        // 摘要 LLM 调用与顶层 turn 共享执行上限；等许可期间同样受 /cancel 中断。
        let _execution_permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return "压缩已取消。".to_string(),
            p = self.execution_limit.acquire() => p.expect("execution_limit semaphore 不会关闭"),
        };
        match self
            .history
            .summarize(
                &full,
                plan,
                &msg,
                &cancel,
                // 手动压缩允许「条数不减」的计划：条数可能与原历史相等而 token 明显更少
                // （中间只有一条大消息时尤其明显），由下面的收益门决定是否落库。
                // 来源版本与材料同一读快照（plan_watermark），落库事务复读比较。
                SummaryExtras {
                    allow_count_equal_plan: true,
                    source_version: Some(plan_watermark.source_version),
                    source_row: Some(plan_watermark.row_id),
                    ..SummaryExtras::default()
                },
                &sink,
            )
            .await
        {
            SummaryLoad::Completed(completed) => {
                // 摘要已回来、boundary 还没落库的窗口里 /cancel 到达：承诺是「历史不动」，
                // 这里仍可兑现。
                if cancel.is_cancelled() {
                    return "压缩已取消。".to_string();
                }
                // 摘要本身也要进请求：十几条短消息时「摘要 + 保头 + 保尾」可能比被替换的
                // 内容还大——落库只会让环形用量不降反升。两侧都按**环形同口径**取视图：
                // - before：`load_request_view_uncompressed`（环形与 /context 用的同一个函数）；
                // - after：store 的只读预览（与 `load_active` 同一套拼接 + 工具链修复）再走
                //   fold + 请求裁剪。
                // 用内存里（已预剪枝）的视图比较会低估收益（大 tool 输出被剪成一行），也会
                // 漏掉旧 boundary 过滤与工具链修复带来的差异。
                let before_view = history::load_request_view_uncompressed(
                    &self.session,
                    &self.opts,
                    channel,
                    chat_id,
                );
                let after_view = self
                    .session
                    .preview_compaction_view(
                        channel,
                        chat_id,
                        &completed.summary_message,
                        completed.head_until,
                        completed.tail_from,
                        self.opts.max_history,
                        self.opts.max_history_bytes,
                    )
                    .map(|preview| {
                        if self.opts.session_compression_enabled {
                            // 开启压缩：环形 = load_all（active 形态）→ fold → trim_request_view。
                            history::trim_request_view(
                                fold_compaction_view(preview.active),
                                &self.opts,
                            )
                            .messages
                        } else {
                            // 关闭压缩：环形 = store 的 load_history（先裁后修）→ fold；store
                            // 预览直接给出 trimmed 形态，顺序与读回完全一致。
                            fold_compaction_view(preview.trimmed)
                        }
                    });
                match (before_view, after_view) {
                    (Ok(before_view), Ok(after_view)) => {
                        let before_tokens = estimate_history_tokens(&before_view);
                        let after_tokens = estimate_history_tokens(&after_view);
                        if after_tokens >= before_tokens {
                            // 估算期间收到 /cancel：取消优先于「收益不足」的结论。
                            if cancel.is_cancelled() {
                                return "压缩已取消。".to_string();
                            }
                            // before / after 是两次读：若这期间会话有新行写入，两边的底本
                            // 不同，结论可能是「新消息把 after 撑大了」而不是压缩本身无收益。
                            // 这时给重试提示（落库本来也会被水位守卫拦下）。
                            match self.session.session_watermark(channel, chat_id) {
                                // 会话在压缩期间被删除：不是「有新消息」。
                                Ok(None) => {
                                    return "该会话已被删除（或已重建），本次压缩未落库。"
                                        .to_string();
                                }
                                // 同键删除后重建（行主键变化）：旧计划的锚点不能落到新记录上。
                                Ok(Some(now)) if now.row_id != plan_watermark.row_id => {
                                    return "该会话已被删除（或已重建），本次压缩未落库。"
                                        .to_string();
                                }
                                Ok(Some(now)) if now != plan_watermark => {
                                    return "压缩期间该会话有新消息写入（收益估算已过期），本次压缩已放弃（历史未改动）；请重试。"
                                        .to_string();
                                }
                                _ => {}
                            }
                            return format!(
                                "压缩收益不足（压缩后约 {after_tokens} token ≥ 原 {before_tokens} token），会话保持不变。"
                            );
                        }
                    }
                    (before_view, after_view) => {
                        // 视图读失败时无法证明收益为正：不落库（fail closed），历史保持不变。
                        let why = match (&before_view, &after_view) {
                            (Err(e), _) => e.clone(),
                            (_, Err(e)) => e.to_string(),
                            _ => "视图读取异常".to_string(),
                        };
                        tracing::warn!(
                            "/compact 收益校验失败：{why}（before_ok={} after_ok={}）( {channel}:{chat_id} )",
                            before_view.is_ok(),
                            after_view.is_ok()
                        );
                        return format!(
                            "压缩收益校验失败（{why}），本次压缩未落库，会话保持不变。"
                        );
                    }
                }
                // 收益门要做两次读库 + 估算：期间收到 /cancel 仍承诺「历史不动」。
                if cancel.is_cancelled() {
                    return "压缩已取消。".to_string();
                }
                if self.has_other_active_turn(channel, chat_id, &own_key) {
                    return "⏳ 压缩期间该会话开始了新任务，本次 /compact 已放弃（历史未改动）；\
                            请等其结束后重试。"
                        .to_string();
                }
                let key = TurnKey {
                    channel: channel.to_string(),
                    chat_id: chat_id.to_string(),
                    cron_job_id: None,
                };
                let before_bytes = history_serialized_bytes(&full);
                let after_bytes = history_serialized_bytes(&completed.compressed);
                let used_fallback = completed.used_fallback;
                let used_local_policy = completed.used_local_policy;
                let summary = completed.summary.clone();
                // 手动压缩没有内存视图：落库失败什么都没生效，不作废 / 不挂起 usage 锚点。
                // 取消检查放进 store 的写事务（提交边界）：事务里发现取消则一行都不写。
                let cancel_check = || cancel.is_cancelled();
                match self.history.persist_compaction_cancellable(
                    &key,
                    completed,
                    Some(plan_watermark),
                    &cancel_check,
                ) {
                    (_, Some(reason), _) if reason == history::COMPACTION_CANCELLED => {
                        "压缩已取消。".to_string()
                    }
                    (_, Some(reason), _) if reason == history::COMPACTION_SUPERSEDED => {
                        "压缩期间该会话有新消息写入（收益估算已过期），本次压缩已放弃（历史未改动）；\
                         请重试。"
                            .to_string()
                    }
                    (_, Some(reason), _) if reason == history::COMPACTION_SESSION_MISSING => {
                        "该会话已被删除（或已重建），本次压缩未落库。".to_string()
                    }
                    (compressed, None, _) => {
                        // 与自动压缩同源：fallback 记冷却、低效记防抖计数。只在落库成功后记——
                        // 写失败时什么都没生效（手动压缩不像 load / 轮内那样还会用内存视图），
                        // 却给会话记上一次低效 / 冷却，会把随后的自动压缩无故压住。
                        self.history.record_compression_outcome(
                            &key,
                            before_bytes,
                            after_bytes,
                            history_watermark(&full),
                            used_fallback,
                        );
                        // rapid-refill breaker：与自动压缩一样以压缩后的估算为新地板，否则
                        // 下一 turn 的轮内压缩还拿着上一次自动压缩留下的旧地板比较——
                        // 手动压缩后的估算早已低于它，一回升 5% 就又触发一次摘要调用。
                        // 口径与 turn 内一致：bot 会话用 bot 的基础提示与收窄后的工具面。
                        let system = match &persona {
                            Some(p) => p.base_prompt.as_str(),
                            None => self.base_system_prompt.as_str(),
                        };
                        let post_estimate = self.history.anchored_estimate(
                            &key,
                            system,
                            &compressed,
                            &self.request_tool_schemas(persona.as_deref()),
                        );
                        self.history.record_compression_floor(&key, post_estimate);
                        if let Err(e) = sink
                            .memory
                            .write_session_summary(channel, chat_id, &summary)
                        {
                            tracing::warn!("/compact 摘要文件写入失败（不影响 session）: {e}");
                        }
                        format!(
                            "✅ 会话已压缩：{} → {} 条{}。摘要已写入会话记忆；完整历史仍保留在 state.sqlite（/export 可导出）。",
                            full_len,
                            compressed.len(),
                            if used_fallback {
                                "（LLM 摘要不可用，使用确定性 fallback）"
                            } else if used_local_policy {
                                "（按来源策略本地摘要，未调用外部模型）"
                            } else {
                                ""
                            }
                        )
                    }
                    (_, Some(e), _) => format!("压缩结果写入失败（原会话保留）：{e}"),
                }
            }
            SummaryLoad::Cancelled => "压缩已取消。".to_string(),
            SummaryLoad::IneffectivePlan => {
                "没有可压缩的窗口（历史太短或已全部是摘要），会话保持不变。".to_string()
            }
            SummaryLoad::Failed => {
                "压缩摘要生成失败（鉴权/网络类错误），会话保持不变；请稍后重试。".to_string()
            }
        }
    }

    /// `/rewind [回滚点 id]`：列出可回滚点或按回滚点 id 恢复文件
    /// （Layer 5 选点回滚；恢复前 hash 校验，外部改动整组拒绝）。
    ///
    /// 恢复期间持静默门：拿到 = 无 turn / review 在跑，且持门期间新 turn 无法启动，
    /// 文件回滚与 turn 内工具写入之间不存在竞态窗口（与 `/clear` 同一机制，
    /// 替代 check-then-act 的活动 turn 检查）。
    async fn handle_rewind(&self, channel: &str, chat_id: &str, content: &str) -> String {
        let mut parts = content.split_whitespace();
        let _command = parts.next();
        let session = self.session.clone();
        let channel = channel.to_string();
        let chat_id = chat_id.to_string();
        match parts.next() {
            None => {
                let groups = tokio::task::spawn_blocking(move || {
                    rewind::list_groups(&session, &channel, &chat_id)
                })
                .await
                .unwrap_or_default();
                if groups.is_empty() {
                    return "当前会话没有可回滚的文件 checkpoint（仅 write/edit/delete 会被记录）。"
                        .to_string();
                }
                let mut out = format!("可回滚点（最近 {} 组，新在前）：", groups.len());
                for (rewind_id, files) in &groups {
                    out.push_str(&format!(
                        "\n\n- 回滚点 {rewind_id}（{}，{} 个文件）",
                        rewind::format_rewind_time(*rewind_id),
                        files.len()
                    ));
                    for path in files {
                        out.push_str(&format!("\n  - {path}"));
                    }
                }
                out.push_str(
                    "\n\n回滚：/rewind <回滚点 id>（恢复前校验文件 hash，被外部改动过则整组拒绝）",
                );
                out
            }
            Some(id_text) => {
                let Ok(rewind_id) = id_text.parse::<i64>() else {
                    return format!("非法回滚点 id「{id_text}」：应为 /rewind 列表中的数字。");
                };
                let Some(_quiescent) = self.gate.try_acquire() else {
                    let (turns, _reviews) = self.gate.running();
                    if turns > 0 {
                        return "⏳ 有任务正在运行，/rewind 已中止：请先 /cancel 或等其结束后重试。"
                            .to_string();
                    }
                    return "⏳ 后台 review / 维护操作仍在运行，/rewind 已中止：请稍后重试。"
                        .to_string();
                };
                let restored = tokio::task::spawn_blocking(move || {
                    rewind::restore_to_point(&session, &channel, &chat_id, rewind_id)
                })
                .await;
                match restored {
                    Ok(Ok(report)) => report,
                    Ok(Err(error)) => format!("⚠️ {error}"),
                    Err(error) => format!("⚠️ rewind 任务执行异常: {error}"),
                }
            }
        }
    }

    /// 会话目标的 kv 键（`state.sqlite` 的 kv 表；/goal 设定，按会话隔离）。
    fn goal_key(channel: &str, chat_id: &str) -> String {
        // 键规则单一事实源在 store：会话删除 / 全清的级联清理用同一函数定位键。
        rclaw_store::session::session_goal_key(channel, chat_id)
    }

    /// 命令回复投递：会话【还有活动 turn】时按 intermediate 投——命令是插队处理的，
    /// 回复若按最终回复形态到达，桌面端会把它当成收尾（busy 翻 false、停止按钮消失、
    /// 排队消息被提前放行）。空闲会话照常非 intermediate：命令消息自身的忙碌态靠
    /// 这条回复解除。
    ///
    /// 例外：`/goal <文本>` 设定成功走 [`Self::send_goal_receipt`]——回执后必然尝试一次
    /// turn，空闲会话用本方法会把忙碌态提前解除，必须强制 intermediate。
    ///
    /// `client_ref` 为提交关联标识：命令的终态 / 失败回复归属到触发它的那次提交
    /// （桌面按 client_ref 结算，迟到的回复不再误结算当前提交）。
    async fn send_command_reply_ref(
        &self,
        channel: &str,
        chat_id: &str,
        response: String,
        client_ref: Option<&str>,
    ) {
        let mut reply = BusMessage::new(channel.to_string(), chat_id.to_string(), response);
        if let Some(client_ref) = client_ref {
            reply = reply.with_client_ref(client_ref.to_string());
        }
        if self.turn_pending_delivery(channel, chat_id) {
            reply = reply.with_intermediate();
        }
        let _ = self.outbound_tx.send(reply).await;
    }

    /// 解析审计输出里的唯一 JSON 对象（要求严格：只允许一个对象，可带代码围栏；
    /// 不忽略后续冲突对象/散文）。
    fn parse_single_goal_json_object(text: &str) -> Option<Value> {
        let mut body = text.trim();
        if body.starts_with("```") {
            let rest = body.find('\n').map(|nl| &body[nl + 1..])?;
            body = rest.strip_suffix("```")?.trim();
        }
        if !body.starts_with('{') || !body.ends_with('}') {
            return None;
        }
        let value: Value = serde_json::from_str(body).ok()?;
        value.is_object().then_some(value)
    }

    /// 解析阶段审计输出：`decision` / `completed` / `remaining` / `evidence` /
    /// `next_step` / `reason` 六个字段全部存在且类型正确，否则返回 None（目标保持）。
    /// 严格决策不变量：met 要求非空 completed/evidence、empty remaining、null next_step、
    /// 非空 reason；continue 要求非空 completed/evidence/remaining/next_step/reason；
    /// blocked 要求非空 reason。所有文本先剥离媒体控制行。
    fn parse_goal_audit_decision(text: &str) -> Option<GoalAuditDecision> {
        let value = Self::parse_single_goal_json_object(text)?;
        let decision = match value.get("decision")?.as_str()? {
            "continue" => GoalDecisionKind::Continue,
            "blocked" => GoalDecisionKind::Blocked,
            "met" => GoalDecisionKind::Met,
            _ => return None,
        };
        let string_array = |key: &str| -> Option<Vec<String>> {
            let items = value.get(key)?.as_array()?;
            let mut out = Vec::new();
            for item in items {
                let text = item.as_str()?;
                let cleaned = goal_sanitize_text(text);
                if !cleaned.is_empty() {
                    out.push(cleaned);
                }
            }
            Some(out)
        };
        let completed = string_array("completed")?;
        let remaining = string_array("remaining")?;
        let evidence = string_array("evidence")?;
        let next_step = match value.get("next_step") {
            Some(Value::Null) => None,
            Some(v) => {
                let cleaned = goal_sanitize_text(v.as_str()?);
                (!cleaned.is_empty()).then_some(cleaned)
            }
            None => return None,
        };
        let reason = match value.get("reason") {
            Some(Value::Null) => return None,
            Some(v) => goal_sanitize_text(v.as_str()?),
            None => return None,
        };
        if reason.is_empty() {
            return None;
        }
        match decision {
            GoalDecisionKind::Met => {
                if completed.is_empty()
                    || evidence.is_empty()
                    || !remaining.is_empty()
                    || next_step.is_some()
                {
                    return None;
                }
            }
            GoalDecisionKind::Continue => {
                if completed.is_empty()
                    || evidence.is_empty()
                    || remaining.is_empty()
                    || next_step.is_none()
                {
                    return None;
                }
            }
            GoalDecisionKind::Blocked => {}
        }
        Some(GoalAuditDecision {
            decision,
            completed,
            remaining,
            evidence,
            next_step,
            reason,
        })
    }

    /// 当前目标快照（含本地单调代次）：请求构造时捕获，审计返回后与提交时都用它与
    /// 现库比对（旧请求不得拿新目标 + 旧汇报继续/清除）。
    fn goal_snapshot_at(
        journal: &rclaw_store::journal::JournalStore,
        channel: &str,
        chat_id: &str,
    ) -> Option<GoalSnapshot> {
        let (goal, generation_value) = journal
            .kv_get_two(
                &Self::goal_key(channel, chat_id),
                &Self::goal_generation_key(channel, chat_id),
            )
            .ok()?;
        let goal = goal?;
        let objective = goal.get("objective")?.as_str()?.to_string();
        let created_at = goal.get("created_at").and_then(Value::as_i64)?;
        let generation = generation_value
            .and_then(|value| value.as_i64())
            .unwrap_or(0);
        Some(GoalSnapshot {
            objective,
            created_at,
            generation,
        })
    }

    fn goal_generation_key(channel: &str, chat_id: &str) -> String {
        rclaw_store::session::session_goal_generation_key(channel, chat_id)
    }

    fn goal_confirm_key(channel: &str, chat_id: &str) -> String {
        rclaw_store::session::session_goal_confirm_key(channel, chat_id)
    }

    /// 该目标代次的显式「每阶段确认」策略（None = 尚未为该代次初始化；旧数据视
    /// 为 true 因为旧版只在要求确认时写入）。
    fn goal_confirmation_policy(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
    ) -> Option<bool> {
        let value = self
            .session
            .journal()
            .kv_get(&Self::goal_confirm_key(channel, chat_id))
            .ok()
            .flatten()?;
        if value.get("objective").and_then(Value::as_str) != Some(snapshot.objective.as_str())
            || value.get("created_at").and_then(Value::as_i64) != Some(snapshot.created_at)
            || value.get("generation").and_then(Value::as_i64) != Some(snapshot.generation)
        {
            return None;
        }
        Some(
            value
                .get("required")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        )
    }

    fn store_goal_confirmation(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        required: bool,
    ) {
        if self.goal_confirmation_policy(snapshot, channel, chat_id) == Some(required) {
            return;
        }
        let value = serde_json::json!({
            "objective": snapshot.objective,
            "created_at": snapshot.created_at,
            "generation": snapshot.generation,
            "required": required,
        });
        let _ = self
            .session
            .journal()
            .kv_set(&Self::goal_confirm_key(channel, chat_id), &value);
    }

    fn clear_goal_confirmation(&self, channel: &str, chat_id: &str) {
        let _ = self
            .session
            .journal()
            .kv_delete(&Self::goal_confirm_key(channel, chat_id));
    }

    /// 每轮请求前同步「每阶段确认」显式策略：按目标代次初始化，只有适用的用户
    /// 指令（目标相关/明确阶段范围/纯确认指令）才能翻转；无关消息或问答不能抹掉。
    fn sync_goal_confirmation(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        latest_user: &str,
    ) {
        let existing = self.goal_confirmation_policy(snapshot, channel, chat_id);
        let mut required =
            existing.unwrap_or_else(|| goal_requires_stage_confirmation(&snapshot.objective));
        if goal_confirmation_instruction_applicable(snapshot, latest_user) {
            if goal_confirmation_revoked(latest_user) {
                required = false;
            } else if goal_requires_stage_confirmation(latest_user) {
                required = true;
            }
        }
        if existing != Some(required) {
            self.store_goal_confirmation(snapshot, channel, chat_id, required);
        }
    }

    /// 快照是否仍是当前活动目标（原值 + 本地代次 + 会话行身份）。
    fn goal_snapshot_still_valid(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
    ) -> bool {
        if let Some(expected) = record_id {
            let current = self.session.session_row_id(channel, chat_id).ok().flatten();
            if current != Some(expected) {
                return false;
            }
        }
        let journal = self.session.journal();
        let (goal, generation_value) = journal
            .kv_get_two(
                &Self::goal_key(channel, chat_id),
                &Self::goal_generation_key(channel, chat_id),
            )
            .ok()
            .unwrap_or((None, None));
        let Some(goal) = goal else {
            return false;
        };
        let objective_matches =
            goal.get("objective").and_then(Value::as_str) == Some(snapshot.objective.as_str());
        let created_matches =
            goal.get("created_at").and_then(Value::as_i64) == Some(snapshot.created_at);
        let generation = generation_value
            .and_then(|value| value.as_i64())
            .unwrap_or(0);
        objective_matches && created_matches && generation == snapshot.generation
    }

    /// 长汇报按「头 + 尾」保留：尾部常是待办/阻塞信息，固定只取开头会漏掉；
    /// 项级内容在中段被省略时明确标出。
    fn bound_goal_audit_text(text: &str, max_chars: usize) -> String {
        let total = text.chars().count();
        if total <= max_chars {
            return text.to_string();
        }
        let marker = "\n…（中段省略，保留开头与末尾）…\n";
        let available = max_chars.saturating_sub(marker.chars().count());
        let head = available * 6 / 10;
        let tail = available.saturating_sub(head);
        let head_text: String = text.chars().take(head).collect();
        let tail_text: String = text.chars().skip(total.saturating_sub(tail)).collect();
        format!("{head_text}{marker}{tail_text}")
    }

    fn build_goal_audit_request(
        snapshot: &GoalSnapshot,
        user_message: &str,
        candidate: &str,
        progress: &GoalTurnProgress,
        receipts: &str,
    ) -> ChatRequest {
        let mut completed_block = String::new();
        if !progress.completed.is_empty() {
            completed_block.push_str("已完成：\n");
            for item in &progress.completed {
                completed_block.push_str(&format!("- {item}\n"));
            }
        }
        if !progress.evidence.is_empty() {
            completed_block.push_str("证据：\n");
            for item in &progress.evidence {
                completed_block.push_str(&format!("- {item}\n"));
            }
        }
        if let Some(next) = &progress.next_step {
            completed_block.push_str(&format!("上一步安排的下一项：{next}\n"));
        }
        if completed_block.is_empty() {
            completed_block.push_str("（此前无已完成阶段记录）\n");
        }
        let material = format!(
            "【目标】{}\n\n【用户本轮消息】{}\n\n【此前阶段进度】\n{}\n【当前候选回复】\n{}\n\n【工具回执摘要】\n{}",
            snapshot.objective,
            Self::bound_goal_audit_text(user_message, 2000),
            completed_block,
            Self::bound_goal_audit_text(candidate, 16000),
            receipts,
        );
        let mut request = ChatRequest::new(
            Some(
                "你是目标阶段审计员。根据【目标】【用户本轮消息】【此前阶段进度】【当前候选回复】\
                 【工具回执摘要】判断目标当前应继续、阻塞还是达成。\n\
                 规则：\n\
                 1. 目标里的多个交付项按原文顺序逐项核对；每项都要有可核对证据（具体产物 / 测试结果 / \
                 命令输出 / 交付物路径 / 工具回执编号）；计划、承诺、进行中、部分完成都不算证据。\
                 evidence 每条必须带可核对出处（回执编号或具体文件路径/命令结果），不能只写“已检查”等空话。\n\
                 2. decision=continue：已有新的已验证进展（与【此前阶段进度】相比有新的交付或新证据，\
                 不能只是同义复述旧证据），且仍有明确、已授权、现在可执行的下一项；\
                 completed/evidence/remaining/next_step/reason 都必须非空。\n\
                 3. decision=blocked：需要用户确认、缺少输入/权限、计划暂停、等待后台结果、存在待确认/\
                 后台进行中动作、本轮无新进展、预算不足，或用户本轮消息与目标无关/要求暂停；\
                 说明 reason 与 remaining。\n\
                 4. decision=met：目标所有原始要求逐项都有对应证据，无待办、未处理失败、待确认动作或后台任务；\
                 completed 至少逐项列出全部原始要求、evidence 逐项给出出处、remaining 必须为空、next_step 必须为 null。\n\
                 5. 不要编造证据；证据不足就选 blocked。\n\
                 6. 只输出唯一一个 JSON 对象（不要两个对象、不要解释文字）；decision 与字段前后必须一致。\n\
                 输出格式（唯一 JSON 对象）：\
                 {\"decision\":\"continue|blocked|met\",\"completed\":[\"...\"],\"remaining\":[\"...\"],\
                 \"evidence\":[\"...\"],\"next_step\":\"...\",\"reason\":\"...\"}"
                    .to_string(),
            ),
            vec![Message::plain(Role::User, material.as_str())],
        );
        request.max_tokens = 800;
        request
    }

    /// 活动目标的提醒块（无目标 / 读库失败 → None）。注入每次推理尾部，对齐 ZCode
    /// goal reminder：持续工作 + 按证据核对 + 不自行宣告完成 + 提醒用户收尾。
    /// 有阶段进度时附已完成项与下一步，避免重复执行。
    fn goal_reminder_block(
        snapshot: Option<&GoalSnapshot>,
        progress: Option<&GoalTurnProgress>,
        audit_enabled: bool,
    ) -> Option<String> {
        let snapshot = snapshot?;
        let objective = snapshot.objective.as_str();
        let mut block = if audit_enabled {
            format!(
                "\n[Session goal] 本会话有用户设定的活动目标（可包含多个阶段）：\n「{objective}」\n\
                 在目标全部达成前持续朝它工作；每次阶段收尾前对照目标逐项核对已交付的证据（文件 / 测试 / \
                 命令输出），不要把计划或部分进度当作完成；一个阶段完成后系统会核对并自动推进下一阶段，\
                 全部要求都有证据时自动清除目标。若用户明确要求每阶段等待确认，请只完成当前阶段并停下等待；\
                 也可随时用 /goal clear 收尾。"
            )
        } else {
            format!(
                "\n[Session goal] 本会话有用户设定的活动目标：\n「{objective}」\n\
                 在目标达成前持续朝它工作；每次收尾回复前对照目标逐项核对已交付的证据（文件 / 测试 / \
                 命令输出），不要把计划或部分进度当作完成；完成后用 /goal clear 收尾。"
            )
        };
        if let Some(progress) = progress {
            if !progress.completed.is_empty()
                || !progress.evidence.is_empty()
                || progress.next_step.is_some()
            {
                block.push_str("\n[Goal progress] 本目标此前阶段进展（不要重复已完成项）：");
                if !progress.completed.is_empty() {
                    block.push_str("\n已完成：");
                    for item in &progress.completed {
                        block.push_str(&format!("\n- {item}"));
                    }
                }
                if !progress.evidence.is_empty() {
                    block.push_str("\n证据：");
                    for item in &progress.evidence {
                        block.push_str(&format!("\n- {item}"));
                    }
                }
                if let Some(next) = &progress.next_step {
                    block.push_str(&format!("\n下一步：{next}"));
                }
            }
        }
        Some(block)
    }

    /// `/goal [目标文本|clear]`（ZCode /goal 同款语义）：设定当前会话的长期目标。
    ///
    /// - 无参：显示当前目标（或未设定提示）；
    /// - `clear` / `done` / `完成` / `清除`：删除目标；
    /// - 其它文本：设定（覆盖旧目标）。
    ///
    /// 目标存 `kv` 表（按 channel+chat 隔离；随会话删除 / 全清级联清理）；
    /// 设定后【本会话每次推理的尾部上下文】都会注入目标提醒（原文 + 完成前持续
    /// 工作 + 逐项核对证据 + 不自行宣告完成），对齐 ZCode 的 goal reminder 语义。
    /// RClaw 没有运行时完成校验器：完成判定靠模型按证据自评 + 用户 `/goal clear`
    /// 收尾（提醒文案明说「提醒用户收尾」，不擅自宣告达成）。
    ///
    /// 返回 [`GoalCommandOutcome::Set`] 时目标已落库，调用方必须把同一条消息展开为
    /// 模型指令继续交给 turn 路由（`/goal <文本>` 设定后立即开工，不需要用户补发）。
    #[cfg(test)]
    async fn handle_goal(
        &self,
        channel: &str,
        chat_id: &str,
        content: &str,
        expected_row: Option<i64>,
    ) -> GoalCommandOutcome {
        // 行绑定与见证等价（Some(id) ≈ Exact(id)，None = 无约束）：测试入口按
        // 分支口径翻译成见证走同一条_checked 通路。
        let witness = match expected_row {
            Some(id) => commands::RecordWitness::Exact(id),
            None => commands::RecordWitness::Any,
        };
        self.handle_goal_checked(channel, chat_id, content, witness, None)
            .await
    }

    /// [`Self::handle_goal`] 的提交见证版（R6 P1-03）：记录比较与目标 KV 的写/删
    /// 在同一事务；Web 首发 Set 还在同一事务里复核 pending 票、用户行所属会话与
    /// 有效期（票即写入条件，目标值形状保持与完成审计一致）。
    async fn handle_goal_checked(
        &self,
        channel: &str,
        chat_id: &str,
        content: &str,
        witness: commands::RecordWitness,
        web_goal: Option<&WebGoalWitness>,
    ) -> GoalCommandOutcome {
        let journal = self.session.journal();
        let key = Self::goal_key(channel, chat_id);
        let record_witness = |witness: commands::RecordWitness| match witness {
            commands::RecordWitness::Any => (None, false),
            commands::RecordWitness::Exact(id) => (Some(id), false),
            commands::RecordWitness::Absent => (None, true),
        };
        match parse_goal_command(content) {
            GoalCommand::Show => GoalCommandOutcome::Reply(match journal.kv_get(&key) {
                Ok(Some(value)) => {
                    let objective = value
                        .get("objective")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let hint = if self.opts.goal_audit_enabled {
                        "目标按阶段推进：阶段收尾时系统会核对证据并自动推进下一阶段，全部要求都有证据时自动清除；也可随时 /goal clear 收尾；/goal <新目标> 可覆盖。"
                    } else {
                        "自动阶段推进与完成审计已关闭；完成后用 /goal clear 收尾；/goal <新目标> 可覆盖。"
                    };
                    format!("🎯 当前会话目标：{objective}\n\n{hint}")
                }
                _ => "当前会话未设定目标。用法：/goal <目标文本> 设定；/goal 查看现状；/goal clear 收尾。".to_string(),
            }),
            GoalCommand::Clear => {
                // 未设定时也按成功回执（幂等，不制造错误噪音）。
                let (expected, absent) = record_witness(witness);
                let removed = if matches!(witness, commands::RecordWitness::Any) {
                    let _ = journal.kv_delete(&key);
                    true
                } else {
                    journal
                        .kv_delete_if_session(&key, channel, chat_id, expected, absent)
                        .unwrap_or(false)
                };
                if !removed {
                    return GoalCommandOutcome::Reply(
                        "会话记录已变化，命令未执行".to_string(),
                    );
                }
                self.clear_goal_confirmation(channel, chat_id);
                GoalCommandOutcome::Reply("✅ 会话目标已清除。".to_string())
            }
            GoalCommand::Set(objective) => {
                let objective = objective.trim();
                if objective.chars().count() > 2000 {
                    return GoalCommandOutcome::Reply(
                        "目标文本过长（上限 2000 字符）；请提炼为可核对的结果性描述。"
                            .to_string(),
                    );
                }
                // 目标值的形状必须与完成审计的 `kv_delete_if_session_goal` 期望逐字节
                // 一致（`{objective, created_at}`），不能额外塞票号——否则 Web 设定的
                // 目标永远不会被审计自动清除。同票绑定由写入事务本身证明。同目标同毫秒
                // 重设靠独立的本地单调代次键区分（不写进目标值，保持同步字段形状不变）。
                let payload = serde_json::json!({
                    "objective": objective,
                    "created_at": chrono::Utc::now().timestamp_millis(),
                });
                let (expected, absent) = record_witness(witness);
                let gen_key = Self::goal_generation_key(channel, chat_id);
                let outcome = if let Some(goal) = web_goal {
                    // Web 首发：同票事务（pending + 用户行会话 + 有效期 + 账号/凭据/
                    // 选择见证 + 持久命令正文 + 写入 + 代次递增 + 执行结果）。重复交付返回
                    // AlreadyApplied，不刷新目标。
                    self.session
                        .set_goal_for_pending_ticket(
                            &key,
                            &payload,
                            &goal.send_id,
                            channel,
                            chat_id,
                            chrono::Utc::now().timestamp(),
                            15 * 60,
                            &goal.fingerprint,
                            &goal.publish_id,
                            &goal.selection_json,
                            &goal.command,
                            &gen_key,
                        )
                        .unwrap_or(rclaw_store::web_store::GoalTicketWrite::Rejected)
                } else if matches!(witness, commands::RecordWitness::Any) {
                    if journal
                        .kv_set_and_increment(&key, &payload, &gen_key)
                        .is_ok()
                    {
                        rclaw_store::web_store::GoalTicketWrite::Applied
                    } else {
                        rclaw_store::web_store::GoalTicketWrite::Rejected
                    }
                } else if journal
                    .kv_set_if_session_and_increment(
                        &key,
                        &payload,
                        channel,
                        chat_id,
                        expected,
                        absent,
                        &gen_key,
                    )
                    .ok()
                    .flatten()
                    .is_some()
                {
                    rclaw_store::web_store::GoalTicketWrite::Applied
                } else {
                    rclaw_store::web_store::GoalTicketWrite::Rejected
                };
                match outcome {
                    rclaw_store::web_store::GoalTicketWrite::Applied => {
                        // 新目标不继承旧目标的“每阶段确认”要求。
                        self.clear_goal_confirmation(channel, chat_id);
                        // Web 首发：本次消息按目标展开；Web 轮不注入后续目标提醒、也
                        // 不跑自动阶段审计（回执只描述实际支持的轮次，R8 P2-04）。
                        let receipt = if web_goal.is_some() {
                            format!(
                                "🎯 会话目标已设定：{objective}\n\n本次消息已按该目标展开。\
                                 免费网页模型轮次不注入后续目标提醒，也不跑自动阶段推进与完成审计；\
                                 目标达成后请用 /goal clear 收尾（切到付费模型后的轮次会继续收到目标提醒）。"
                            )
                        } else if self.opts.goal_audit_enabled {
                            format!(
                                "🎯 会话目标已设定：{objective}\n\n此后本会话每次回复都会收到该目标提醒，\
                                 在目标达成前请持续朝它工作并按证据核对；阶段收尾时系统会核对证据并自动\
                                 推进下一阶段，全部要求都有证据时自动清除目标（也可随时 /goal clear 手动\
                                 收尾）。如果希望每个阶段都等你确认，请在目标里说明。"
                            )
                        } else {
                            format!(
                                "🎯 会话目标已设定：{objective}\n\n此后本会话每次回复都会收到该目标提醒，\
                                 在目标达成前请持续朝它工作并按证据核对；自动阶段推进与完成审计已关闭，\
                                 完成后请用 /goal clear 手动收尾。"
                            )
                        };
                        GoalCommandOutcome::Set {
                            receipt,
                            objective: objective.to_string(),
                        }
                    }
                    rclaw_store::web_store::GoalTicketWrite::AlreadyApplied => {
                        GoalCommandOutcome::Set {
                            receipt: "🎯 该发送已处理过目标设定（重复投递未改写目标）。"
                                .to_string(),
                            objective: objective.to_string(),
                        }
                    }
                    rclaw_store::web_store::GoalTicketWrite::Rejected => {
                        GoalCommandOutcome::Reply(
                            "发送凭证或会话记录已变化，目标未写入；请重新发送".to_string(),
                        )                    }
                }
            }
        }
    }

    /// `/goal` 设定回执：强制 intermediate。设定成功后调用方必然**尝试**一次 turn
    /// （spawn 或插队）；`spawn_turn` 被静默门拒绝时由 `route` 的维护提示兜底（目标
    /// 已落库，下一轮提醒继续驱动）。回执若按普通最终消息投递，桌面端会在 turn 真正
    /// 开始前解除忙碌态（停止按钮消失、排队消息被提前放行、工具行被 settle），正是
    /// `send_command_reply` 注释里描述的「把命令回执当成收尾」误判。
    async fn send_goal_receipt(&self, channel: &str, chat_id: &str, receipt: String) {
        let _ = self
            .outbound_tx
            .send(
                BusMessage::new(channel.to_string(), chat_id.to_string(), receipt)
                    .with_intermediate(),
            )
            .await;
    }

    /// `/goal <目标>` 设定成功后的模型侧展开文。
    ///
    /// 必须 gate 中立：`Run::new_with_base` 用展开文作为本轮目标源
    /// （`requested_external_actions` / `filename_tokens`），所以这里只做纯中文陈述，
    /// 不引入任何动作关键词（写入 / 保存 / 部署 / 安装 / 提交 / 推送 / 合并 …）与
    /// 「名字.后缀」形态的 token，避免完成闸门凭空多出「本 turn 必须证明的动作」。
    /// 也不能以 `/` 开头：leftover 重路由会把展开文再次交给 `route` → `dispatch`，
    /// 以斜杠开头且恰好是已知命令时会被误当命令执行。
    fn goal_command_expansion(objective: &str) -> String {
        format!(
            "用户刚刚用 `/goal` 命令把下面这段文字设为本会话的长期目标（已记录，直到目标达成或被清除）：\n\n\
             「{objective}」\n\n\
             请立即围绕这个目标开始实际工作：先确认当前状态与已有进展，再直接推进目标要求的\
             实际任务并运行必要的验证；不要只回复确认，也不要停留在计划上。"
        )
    }

    /// 统一的分叉入口（桌面 `chat_fork` 命令与 `/fork <id>` 斜杠命令共用）：复制可见
    /// 历史前缀到新会话 + 自动回滚锚点之后的 checkpointed 文件写入 + 往子会话写
    /// 「分叉告知」行（模型可见、前端不回放；ZCode `persistSyntheticUserNotice` 对位）。
    ///
    /// 持静默门：文件回滚与任意会话的 turn / 后台 review 互斥（文件不分会话）——
    /// 任务运行中分叉会被拒绝（与 ZCode「任务结束后可分叉」同纪律）。bot 会话拒绝
    /// 分叉：分叉 id（`<bot 名>-fork…`）无法命中 BotRegistry 的同名 persona，后续
    /// 消息会静默落到主 persona（换 provider / 记忆、丢 denied_tools 工具限制）——
    /// 显式报错优于悄悄换身份。
    pub async fn fork_chat(
        &self,
        channel: &str,
        chat_id: &str,
        anchor_message_id: i64,
    ) -> Result<ForkChatOutcome, String> {
        if self.bots.persona_for_chat(channel, chat_id).is_some() {
            return Err("🤖 bot 会话不支持分叉：分叉会话无法继承 bot 的 persona（模型 / 记忆 / 工具限制）。请直接新建会话。".to_string());
        }
        let Some(_quiescent) = self.gate.try_acquire() else {
            let (turns, _reviews) = self.gate.running();
            return Err(if turns > 0 {
                "⏳ 有任务正在运行，分叉已中止：请先 /cancel 或等其结束后重试。".to_string()
            } else {
                "⏳ 后台 review / 维护操作仍在运行，分叉已中止：请稍后重试。".to_string()
            });
        };
        // 新 chat_id：`<orig>-fork<hex>`（字符集过 chat_id 白名单的子集，长度收敛）；
        // 撞名（同秒连按两次）就追加计数重试。
        let base: String = chat_id.chars().take(40).collect();
        let fork_base = format!("{base}-fork{:x}", chrono::Utc::now().timestamp());
        let mut fork_target = fork_base.clone();
        for n in 1..=64 {
            let candidate = if n == 1 {
                fork_base.clone()
            } else {
                format!("{fork_base}-{n}")
            };
            let session = self.session.clone();
            let (channel2, chat2) = (channel.to_string(), candidate.clone());
            let taken = tokio::task::spawn_blocking(move || {
                session.session_exists(&channel2, &chat2).unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            if !taken {
                fork_target = candidate;
                break;
            }
            if n == 64 {
                return Err("无法为分叉会话分配新 id，请稍后重试。".to_string());
            }
        }
        let fork = {
            let session = self.session.clone();
            let (channel2, chat2, target) = (
                channel.to_string(),
                chat_id.to_string(),
                fork_target.clone(),
            );
            tokio::task::spawn_blocking(move || {
                session
                    .fork_session(&channel2, &chat2, anchor_message_id, &target)
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| format!("分叉任务执行异常: {e}"))??
        };
        // 文件联动：锚点之后的 checkpointed 写入回滚到锚点时刻。历史已分叉（不回退）；
        // 无文件改动是正常路径，回滚失败如实报告。
        let (restored_files, restore_report, restore_failed) = {
            let session = self.session.clone();
            let (channel2, chat2) = (channel.to_string(), chat_id.to_string());
            match tokio::task::spawn_blocking(move || {
                rewind::restore_to_message_lenient(&session, &channel2, &chat2, anchor_message_id)
            })
            .await
            {
                Ok(Ok((true, count, report))) => (count, Some(report), false),
                // 未回滚：说明原文带出去（真无写入 / 只有 cron 等无法归属消息的
                // checkpoint 不参与按消息回滚——两种情况如实告知，别一律说成
                // 「没有文件改动」）。
                Ok(Ok((false, _, note))) => (0, Some(note), false),
                Ok(Err(error)) => (
                    0,
                    Some(format!("⚠️ 文件回滚未执行（新会话历史不受影响）：{error}")),
                    true,
                ),
                Err(error) => (0, Some(format!("⚠️ 文件回滚任务异常: {error}")), true),
            }
        };
        let restore_note = if restore_failed {
            "⚠️ 工作区文件回滚未成功（不影响本会话历史）。".to_string()
        } else if restored_files > 0 {
            format!("工作区文件已回滚到分叉点时刻（{restored_files} 个文件）。")
        } else {
            // lenient 的说明：真无写入，或只有无法归属消息的 checkpoint（不参与
            // 按消息回滚）——原文带进子会话告知行。
            restore_report
                .clone()
                .unwrap_or_else(|| "锚点之后没有文件改动，工作区无需回滚。".to_string())
        };
        // 子会话告知行：best-effort，写入失败不影响分叉产物。
        {
            let session = self.session.clone();
            let (channel2, target, parent) = (
                channel.to_string(),
                fork_target.clone(),
                chat_id.to_string(),
            );
            let note = restore_note.clone();
            match tokio::task::spawn_blocking(move || {
                session.append_fork_notice(&channel2, &target, &parent, anchor_message_id, &note)
            })
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::warn!("分叉告知行写入失败（分叉产物不受影响）: {error}");
                }
                Err(error) => {
                    tracing::warn!("分叉告知行任务异常（分叉产物不受影响）: {error}");
                }
            }
        }
        Ok(ForkChatOutcome {
            new_chat_id: fork_target,
            copied: fork.copied,
            restored_files,
            restore_report,
            restore_failed,
        })
    }

    /// `/fork [消息 id]`：从任意消息锚点 fork 出【新会话】（ZCode `forkStableConversationAtMessage`
    /// 同源语义，第十二轮）。无参时列出最近的真实用户消息作锚点候选。
    ///
    /// 与 `/rewind` 的分界：rewind 只回滚【文件】（会话历史不动、原地继续）；fork =
    /// 复制【会话历史前缀】到新 chat_id + 自动回滚锚点之后的文件写入（开分支重来）。
    /// 两者同持静默门，见 [`Self::fork_chat`]。
    #[cfg(test)]
    async fn handle_fork(&self, channel: &str, chat_id: &str, content: &str) -> String {
        self.handle_fork_checked(channel, chat_id, content, commands::RecordWitness::Any)
            .await
    }

    /// [`Self::handle_fork`] 的提交见证版（R6 P1-02）：无参锚点列表在**同一个读
    /// 快照**里复核会话记录，等待期间被删除/重建不会读到替代记录。
    async fn handle_fork_checked(
        &self,
        channel: &str,
        chat_id: &str,
        content: &str,
        witness: commands::RecordWitness,
    ) -> String {
        // 命令头消费与 [`RuntimeCommand::parse`] / [`Self::handle_goal`] 同规则
        // （`/` 后可有空白、命令名大小写不敏感）：`/ fork 123` 按「丢第一个 token」
        // 的旧写法会把 `fork` 当成锚点参数，命令永远失败。
        let after_slash = content
            .trim()
            .strip_prefix('/')
            .map(str::trim_start)
            .unwrap_or_else(|| content.trim());
        let mut head = after_slash.splitn(2, char::is_whitespace);
        let name = head.next().unwrap_or("");
        let args = if name.eq_ignore_ascii_case("fork") {
            head.next().unwrap_or("").trim()
        } else {
            after_slash.trim()
        };
        let mut parts = args.split_whitespace();
        let session = self.session.clone();
        let channel = channel.to_string();
        let chat_id = chat_id.to_string();
        match parts.next() {
            None => {
                // R6 P1-02：有提交见证时，记录比较与锚点读取在同一个读快照里完成。
                let (anchors, changed) = tokio::task::spawn_blocking(move || match witness {
                    commands::RecordWitness::Any => (
                        session
                            .recent_user_anchors(&channel, &chat_id, 15)
                            .unwrap_or_else(|error| {
                                tracing::warn!("fork 锚点列表读取失败: {error}");
                                Vec::new()
                            }),
                        false,
                    ),
                    commands::RecordWitness::Exact(expected) => {
                        match session.recent_user_anchors_checked(
                            &channel,
                            &chat_id,
                            15,
                            Some(expected),
                            false,
                        ) {
                            Ok(Some(anchors)) => (anchors, false),
                            Ok(None) => (Vec::new(), true),
                            Err(error) => {
                                tracing::warn!("fork 锚点列表读取失败: {error}");
                                (Vec::new(), false)
                            }
                        }
                    }
                    commands::RecordWitness::Absent => {
                        match session
                            .recent_user_anchors_checked(&channel, &chat_id, 15, None, true)
                        {
                            Ok(Some(anchors)) => (anchors, false),
                            Ok(None) => (Vec::new(), true),
                            Err(error) => {
                                tracing::warn!("fork 锚点列表读取失败: {error}");
                                (Vec::new(), false)
                            }
                        }
                    }
                })
                .await
                .unwrap_or((Vec::new(), false));
                if changed {
                    return "会话记录已变化，命令未执行".to_string();
                }
                if anchors.is_empty() {
                    return "当前会话没有可分叉的真实用户消息。".to_string();
                }
                let mut out = format!(
                    "可分叉锚点（最近 {} 条用户消息，新在前）：\n",
                    anchors.len()
                );
                // message.ts 是 Unix【秒】（Message.ts 落库原样写入；SessionSummary.updated_at
                // 才是毫秒），按毫秒解释会把所有锚点显示成 1970-01-21。
                for (id, ts_secs, preview) in &anchors {
                    let time = chrono::DateTime::<chrono::Utc>::from_timestamp(*ts_secs, 0)
                        .map(|t| {
                            t.with_timezone(&chrono::Local)
                                .format("%Y-%m-%d %H:%M")
                                .to_string()
                        })
                        .unwrap_or_else(|| "?".to_string());
                    // 预览是列表项正文：多行消息里的换行会把列表冲散，先压成单行。
                    let preview = preview.split_whitespace().collect::<Vec<_>>().join(" ");
                    out.push_str(&format!("\n- #{id}（{time}）{preview}"));
                }
                out.push_str(
                    "\n\n分叉：/fork <消息 id> —— 从该消息（含）复制出新会话分支，并把之后的\
                     工作区文件改动一并回滚（原会话不动）。桌面端也可在消息下方直接点「分叉」。",
                );
                out
            }
            Some(id_text) => {
                let Ok(anchor_id) = id_text.trim_start_matches('#').parse::<i64>() else {
                    return format!("非法锚点 id「{id_text}」：应为 /fork 列表里 # 后的数字。");
                };
                // full / files 旗标已随统一分叉移除：显式拒绝而非静默忽略，避免老
                // 输入（`/fork <id> files`）被无声变义。
                if let Some(extra) = parts.next() {
                    return format!(
                        "未知参数「{extra}」：full / files 旗标已移除——分叉现在总是自动把\
                         锚点之后的文件改动回滚到该时刻。"
                    );
                }
                match self.fork_chat(&channel, &chat_id, anchor_id).await {
                    Ok(outcome) => {
                        let mut report = format!(
                            "✅ 已从消息 #{anchor_id} 分叉出新会话 `{}`（复制了 {} 条可见历史）。",
                            outcome.new_chat_id, outcome.copied
                        );
                        match outcome.restore_report {
                            Some(detail) if outcome.restore_failed => {
                                report.push_str(&format!("\n\n{detail}"));
                            }
                            Some(detail) if outcome.restored_files == 0 => {
                                report.push_str(&format!("\n\nℹ️ {detail}"));
                            }
                            Some(detail) => report.push_str(&format!(
                                "\n\n📁 文件已一并回滚到锚点时刻（影响全局工作区，\
                                 原会话与新分支共享同一工作区）：\n\n{detail}"
                            )),
                            None => report.push_str(
                                "\n\n锚点之后没有文件改动，工作区未动；在桌面端会话列表里打开新分支继续。",
                            ),
                        }
                        report
                    }
                    Err(error) => format!("⚠️ {error}"),
                }
            }
        }
    }

    /// `/export [all]`：把当前会话（或全部会话）的完整记录导出为 JSONL 文件。
    ///
    /// 导出的是 `state.sqlite` 里的完整 transcript（含被压缩进摘要的消息与 compaction
    /// boundary 行，按 id 升序，每行一条 `Message` JSON 并带 `id`；boundary 行另带
    /// `meta.compaction` 锚点），而不是 provider 可见的压缩视图；文件写到
    /// `agent/exports/<channel>_<chat_id>_<时间戳>.jsonl`。
    /// 只读操作，不受活动 turn 影响。
    ///
    /// R6 P1-02：有提交见证时，当前会话导出在**同一个读快照**里复核记录；
    /// `/export all` 是全局操作，保持原语义（不加会话见证）。
    async fn handle_export_checked(
        &self,
        channel: &str,
        chat_id: &str,
        content: &str,
        witness: commands::RecordWitness,
    ) -> String {
        let all = export_all_requested(content);
        let session = self.session.clone();
        let layout = self.layout.clone();
        let channel = channel.to_string();
        let chat_id = chat_id.to_string();
        let exported =
            tokio::task::spawn_blocking(move || -> std::result::Result<String, String> {
                let targets: Vec<(String, String)> = if all {
                    session
                        .list_sessions(None)
                        .map_err(|e| format!("读取会话列表失败：{e}"))?
                        .into_iter()
                        .map(|summary| (summary.channel, summary.chat_id))
                        .collect()
                } else {
                    vec![(channel, chat_id)]
                };
                if targets.is_empty() {
                    return Ok("没有可导出的会话。".to_string());
                }
                let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
                let mut lines = Vec::with_capacity(targets.len());
                for (channel, chat_id) in &targets {
                    // 先捕获导出快照对应的会话行身份（在读取转写之前）；读取后
                    // 登记来源时再复核仍一致，避免导出期间会话替换后错挂来源。
                    let export_record_id = session.session_row_id(channel, chat_id).ok().flatten();
                    let jsonl = if all {
                        session
                            .export_transcript_jsonl(channel, chat_id)
                            .map_err(|e| format!("读取会话 {channel}:{chat_id} 失败：{e}"))?
                    } else {
                        match witness {
                            commands::RecordWitness::Any => session
                                .export_transcript_jsonl(channel, chat_id)
                                .map_err(|e| format!("读取会话 {channel}:{chat_id} 失败：{e}"))?,
                            commands::RecordWitness::Exact(expected) => session
                                .export_transcript_jsonl_checked(
                                    channel,
                                    chat_id,
                                    Some(expected),
                                    false,
                                )
                                .map_err(|e| format!("读取会话 {channel}:{chat_id} 失败：{e}"))?
                                .ok_or_else(|| "会话记录已变化，命令未执行".to_string())?,
                            commands::RecordWitness::Absent => session
                                .export_transcript_jsonl_checked(channel, chat_id, None, true)
                                .map_err(|e| format!("读取会话 {channel}:{chat_id} 失败：{e}"))?
                                .ok_or_else(|| "会话记录已变化，命令未执行".to_string())?,
                        }
                    };
                    let count = jsonl.lines().count();
                    let path = layout.export_path(channel, chat_id, &stamp);
                    rclaw_store::fs::ensure_parent_dir(&path).map_err(|e| e.to_string())?;
                    std::fs::write(&path, jsonl)
                        .map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
                    // 纳入内置文档索引（导出件按敏感文本处理：只登记元数据）。
                    let root_canon = layout
                        .base
                        .canonicalize()
                        .unwrap_or_else(|_| layout.base.clone());
                    if let Ok(canon) = path.canonicalize() {
                        if let Some(rel) = runtime_rel_under(&root_canon, &canon) {
                            let ext = document_ext_lower(&rel);
                            if let Ok((version, size, modified_at)) =
                                rclaw_store::document::file_version_and_facts(&canon)
                            {
                                let name = canon
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| rel.clone());
                                let root_key = root_canon.to_string_lossy().into_owned();
                                let still_same_record = export_record_id.is_some_and(|expected| {
                                    session.session_row_id(channel, chat_id).ok().flatten()
                                        == Some(expected)
                                });
                                let origin = rclaw_store::document::NewDocumentOrigin {
                                    origin_type: "export".to_string(),
                                    channel: channel.clone(),
                                    chat_id: chat_id.clone(),
                                    record_id: still_same_record
                                        .then_some(export_record_id)
                                        .flatten(),
                                    message_id: None,
                                    task_id: None,
                                };
                                if let Err(error) = session.documents().upsert_file(
                                    &root_key,
                                    &rel,
                                    &name,
                                    &ext,
                                    size,
                                    &version,
                                    modified_at,
                                    Some(&origin),
                                    true,
                                ) {
                                    tracing::warn!("导出文档登记失败（{rel}）: {error}");
                                }
                            }
                        }
                    }
                    lines.push(format!(
                        "- {channel}:{chat_id} → {}（{count} 条）",
                        path.display()
                    ));
                }
                Ok(format!(
                    "✅ 已导出 {} 个会话的完整记录（含已被压缩的消息）：\n\n{}",
                    targets.len(),
                    lines.join("\n")
                ))
            })
            .await;
        match exported {
            Ok(Ok(report)) => report,
            Ok(Err(error)) => format!("⚠️ 导出失败：{error}"),
            Err(error) => format!("⚠️ 导出任务执行异常: {error}"),
        }
    }

    /// `/context` 的内容生成：当前模型上下文窗口 + 历史估算 + 请求压力估算 + 剩余 + 使用率。
    ///
    /// 历史取 [`history::load_request_view_uncompressed`]（与 turn 不压缩时同一裁剪口径：
    /// 压缩开启的会话按 microcompact 后的体量量 `max_history_bytes`，而不是原始字节），
    /// 估算走 `anchored_estimate`（与压缩触发口径一致）。窗口取 `AgentOptions::context_length`，
    /// `0`（未声明）按 `COMPRESSION_DEFAULT_ASSUMED_CONTEXT_LENGTH`（128K）假设。
    ///
    /// # 两条口径说明（避免 /context 显示与系统实际行为产生误解）
    ///
    /// 1. **「历史估算」不含系统提示 / 工具 schema**：它只用于判断旧会话本身体量。
    ///    自动压缩按「请求压力估算」触发，后者包含历史、system prompt 与工具 schema。
    /// 2. **窗口取启动时的 `context_length`**：与运行期压缩系统实际使用的窗口一致（二者都来自
    ///    `AgentOptions::context_length`，启动期固定）。模型选择器中途切模型的 `context_length`
    ///    只持久化到 rclaw.toml、下次启动才重派生，故 /context 显示的窗口在当前会话内不会随
    ///    `/llmodel` 变动——这与压缩预算「启动期固定」的行为对齐，并不自相矛盾。
    fn handle_context(&self, channel: &str, chat_id: &str) -> String {
        // Bot Mode：bot 会话的 /context 用 bot 自己的提示与记忆口径估算。
        let persona = self.bots.persona_for_chat(channel, chat_id);
        let turn_memory = persona
            .as_ref()
            .map(|p| p.memory.clone())
            .unwrap_or_else(|| self.memory.clone());
        let history = match history::load_request_view_uncompressed(
            &self.session,
            &self.opts,
            channel,
            chat_id,
        ) {
            Ok(msgs) => msgs,
            Err(e) => return format!("读取会话历史失败：{e}"),
        };
        let history_used = estimate_history_tokens(&history);
        let system = match &persona {
            Some(p) => (*p.base_prompt).clone(),
            None => (*self.base_system_prompt).clone(),
        };
        let status = Run::new_with_base(
            "检查当前上下文占用",
            self.opts.max_tool_iter,
            &self.layout.base,
        );
        let mut request_messages = history.clone();
        // /context 只做一次用量估算：一次性目录视图，等同改造前的按次扫描。
        let catalog = SkillCatalog::new(&self.layout);
        request_messages.push(context::inference_tail_message(
            &self.layout,
            &turn_memory,
            self.opts.recent_days,
            &catalog,
            channel,
            chat_id,
            false,
            &self.channels,
            self.opts.daemon,
            &status,
        ));
        let request_used = self.history.anchored_estimate(
            &TurnKey {
                channel: channel.to_string(),
                chat_id: chat_id.to_string(),
                cron_job_id: None,
            },
            &system,
            &request_messages,
            &self.request_tool_schemas(persona.as_deref()),
        );
        render_context_usage(history_used, request_used, &self.opts)
    }

    fn handle_skills_command(&self, content: &str) -> String {
        // R10 P2-01：与 `RuntimeCommand::parse`/`requires_privilege` 同一命令头口径
        //（`/` 后可有空白）：先去 `/` 与空白，再跳过命令名取 action。
        let after_slash = content
            .trim()
            .strip_prefix('/')
            .map(str::trim_start)
            .unwrap_or_else(|| content.trim());
        let mut parts = after_slash.split_whitespace();
        let _command = parts.next();
        let action = parts.next().unwrap_or("list").to_ascii_lowercase();
        let name = parts.next();
        let mutating = matches!(
            action.as_str(),
            "pin" | "unpin" | "adopt" | "restore" | "curate"
        );
        // 静默门替代原 active-map 抱锁：关门 = 无 turn / review 在跑，且持门期间
        // 新 turn 无法启动（与 spawn_turn 互斥）。无 await，仅短同步生命周期操作。
        let _quiescent_guard = if mutating {
            match self.gate.try_acquire() {
                Some(guard) => Some(guard),
                None => {
                    return "Skill 生命周期操作已中止：仍有前台任务或后台 review 在运行，请等待其结束后重试。"
                        .to_string()
                }
            }
        } else {
            None
        };
        let curator = self.reviews.skill_curator();
        let store = curator.store();
        match action.as_str() {
            "list" => render_skills(&self.layout),
            "help" => "用法：/skills [list|status [name]|pin <name>|unpin <name>|adopt <name>|restore <name>|curate]。\n\nadopt 会把 user-owned Skill 明确转为 agent-owned；只有 agent-owned 且未 pinned 的 Skill 会被后台自动维护。".to_string(),
            "status" => match store.records() {
                Ok(records) if records.is_empty() => name.map_or_else(
                    || "当前没有 Skill 生命周期记录。".to_string(),
                    |name| format!("没有名为 '{name}' 的 Skill 生命周期记录。"),
                ),
                Ok(records) => {
                    // 标题行后留空行：列表项要独立成段，避免被 Markdown 并进标题段落。
                    let mut lines = vec!["Skill 生命周期状态：\n".to_string()];
                    for (skill_name, record) in records {
                        if name.is_some_and(|requested| requested != skill_name) {
                            continue;
                        }
                        lines.push(format!(
                            "- {skill_name}: owner={}, state={}, pinned={}, use/view/patch={}/{}/{}, last_used={}, last_viewed={}, last_patched={}, last_lifecycle={}",
                            record.owner.map(|owner| owner.to_string()).unwrap_or_else(|| "unknown".to_string()),
                            record.state,
                            record.pinned,
                            record.use_count,
                            record.view_count,
                            record.patch_count,
                            record.last_used_at.as_deref().unwrap_or("never"),
                            record.last_viewed_at.as_deref().unwrap_or("never"),
                            record.last_patched_at.as_deref().unwrap_or("never"),
                            record.last_lifecycle_at.as_deref().unwrap_or("never"),
                        ));
                    }
                    if lines.len() == 1 && name.is_some() {
                        format!("没有名为 '{}' 的 Skill 生命周期记录。", name.unwrap_or(""))
                    } else {
                        lines.join("\n")
                    }
                }
                Err(error) => format!("读取 Skill 生命周期状态失败：{error}"),
            },
            "pin" | "unpin" => {
                let Some(name) = name else {
                    return format!("用法：/skills {action} <name>");
                };
                if let Err(error) = store.live_skill_dir(name) {
                    return format!("Skill 不存在、不可寻址或不是普通目录：{name}（{error}）");
                }
                let pinned = action == "pin";
                match store.set_pinned(name, pinned) {
                    Ok(()) => format!("Skill '{name}' 已{}。", if pinned { "固定" } else { "取消固定" }),
                    Err(error) => format!("更新 Skill pin 状态失败：{error}"),
                }
            }
            "adopt" => {
                let Some(name) = name else {
                    return "用法：/skills adopt <name>".to_string();
                };
                if let Err(error) = store.live_skill_dir(name) {
                    return format!("Skill 不存在、不可寻址或不是普通目录：{name}（{error}）");
                }
                match store.adopt(name) {
                    Ok(()) => format!("Skill '{name}' 已转为 agent-owned，可由后台自进化维护。"),
                    Err(error) => format!("Skill adopt 失败：{error}"),
                }
            }
            "restore" => {
                let Some(name) = name else {
                    return "用法：/skills restore <name>".to_string();
                };
                match curator.restore(name) {
                    Ok(path) => format!("Skill '{name}' 已恢复：{}", path.display()),
                    Err(error) => format!("Skill restore 失败：{error}"),
                }
            }
            "curate" => match curator.run_now() {
                Ok(report) => {
                    let mut output = report.summary();
                    if !report.errors.is_empty() {
                        output.push_str("\n错误：\n- ");
                        output.push_str(&report.errors.join("\n- "));
                    }
                    output
                }
                Err(error) => format!("Skill Curator 运行失败：{error}"),
            },
            other => format!("未知 /skills 子命令：{other}。输入 /skills help 查看用法。"),
        }
    }

    /// `/clear`：清空全部会话状态（`agent/state.sqlite`）+ 删除 agent/memory 下全部文件（不可逆）。
    ///
    /// 四道闸（按序）：
    /// 1. `/clear confirm`（或 `/clear yes`）二次确认——未确认只回显将删除的内容；
    /// 2. 静默门确认没有活动 turn——否则它会在清空后把已加载的旧历史/记忆 append
    ///    写回，造成「已清空但状态复活」；
    /// 3. 静默门确认没有后台 review 在途——auto_memory/auto_evolve 触发的 review 是 detach
    ///    任务、不进 `active`；若不拦，它会基于清空前的 messages 把记忆写回（P2）；
    /// 4. [`clear_agent_state`] 的 symlink/junction 安全闸 + 实际删除。
    ///
    /// 删除 + `VACUUM` 是阻塞 IO（大库上整库重写），放到 `spawn_blocking`；静默门守卫跨
    /// 该 await 持有，期间新 turn / review 仍无法启动。
    ///
    /// 「永久删除」指的是逻辑层面：删除事务一提交，任何连接都读不到旧数据。物理残留
    /// （WAL 文件里被覆盖前的旧页）由 store 的 `VACUUM` + TRUNCATE checkpoint 尽力清掉，
    /// 它们失败只影响磁盘痕迹，不改变「已清空」的结论（见 `SessionStore::clear_all_sessions`）。
    /// 结算点最终枚举（r51 P1-1/P1-2）：对【仍存活】的 (键, 行) 做【墓碑
    /// 修正】——清除自指 / 行未知墓碑、保留指向已删旧行的墓碑（拦绑定
    /// 旧行）。清空成功与失败两路共用；调用点持静默门、占位守卫未释放。
    ///
    /// 门的打开交给显式新身份入口（导入 / 回收站恢复 / Bot 重开 / 与智能体
    /// 对话的 revive）——这些入口的 revive 失败（清理占位中）会给用户可见
    /// 提示；门保持关闭期间，停放的旧无绑定消息由既有重投任务按删除准入
    /// 拒绝并给终止回执（与 parked 的拒绝口径一致）。
    ///
    /// 固有边界（无绑定通道无入站身份凭据，另行立项）：显式 revive 开门
    /// 时点之前已入站、尚未路由的无绑定旧消息，会在门开后被投递到同键
    /// 换代行——这是无凭据通道无法在运行时单侧闭合的窗口。
    async fn settle_live_rows_at_clear_end(self: &Arc<Self>) {
        let session = self.session.clone();
        let rows = tokio::task::spawn_blocking(move || session.list_sessions(None)).await;
        let Ok(Ok(summaries)) = rows else {
            return; // 枚举失败：保持既有登记（防重建优先）。
        };
        for s in summaries {
            self.settle_live_row_tombstone(&s.channel, &s.chat_id, s.row_id);
        }
    }

    async fn handle_clear(self: &Arc<Self>, content: &str) -> String {
        // 这台设备在同步空间里时，清空必须说明范围（docs/multi-device-sync.md §7.5）：只清
        // 本机并退出同步空间，还是连同其他设备一起清。没接入同步、没加入过空间时行为不变。
        // 「在不在」可能要读一次磁盘上的配对状态：放到阻塞线程上问。问不出来就不清——
        // 不知道范围就清空，记忆的清空可能在同步恢复时传到所有设备。
        let control = match self.sync_control() {
            None => None,
            Some(control) => {
                let probe = control.clone();
                match tokio::task::spawn_blocking(move || probe.in_space()).await {
                    Ok(Ok(true)) => Some(control),
                    Ok(Ok(false)) => None,
                    Ok(Err(error)) => {
                        return format!("⚠️ 读取多端同步的状态失败，/clear 已中止：{error}");
                    }
                    Err(error) => {
                        return format!("⚠️ 读取多端同步的状态失败，/clear 已中止：{error}")
                    }
                }
            }
        };
        if !clear_confirmed(content) {
            let confirm = match &control {
                Some(_) => sync::CLEAR_SCOPE_HINT,
                None => "确认请输入：/clear confirm",
            };
            return format!(
                "⚠️ /clear 会【永久删除】以下内容，不可恢复：\n\
                 \n\
                 - 全部会话历史（agent/state.sqlite：所有会话的消息、文件 checkpoint 与用量锚点，含当前会话）\n\
                 - 全部长期记忆（agent/memory/：MEMORY.md、daily/、session_summaries/）\n\
                 \n{confirm}"
            );
        }
        let scope = sync::clear_scope(content);
        if control.is_some() && scope.is_none() {
            return format!("⚠️ {}", sync::CLEAR_SCOPE_HINT);
        }
        let retry = match scope {
            Some(sync::ClearScope::Local) => "/clear confirm local",
            Some(sync::ClearScope::All) => "/clear confirm all",
            None => "/clear confirm",
        };
        // 静默门关门：拿到 = 无 turn / review 在跑，且持门期间新 turn 无法启动，
        // 与删除动作之间不存在竞态窗口（C7 替代原 check-then-act）。
        let Some(_quiescent) = self.gate.try_acquire() else {
            let (turns, reviews) = self.gate.running();
            if turns > 0 {
                return format!(
                    "⏳ 有任务或会话合入正在运行，/clear 已中止。\n\n结束后请重试：{retry}"
                );
            }
            if reviews > 0 {
                return format!("⏳ 后台记忆 / 自进化 review 仍在运行，/clear 已中止。\n\n结束后请重试：{retry}");
            }
            return format!("⏳ 系统正在执行清理 / 维护操作，请稍后重试：{retry}");
        };
        // 安全闸先过（任何有副作用的步骤之前）：记忆目录不是真实目录时，不删除任何东西、
        // 也不给同步侧登记任何删除。
        if control.is_some() {
            let layout = self.layout.clone();
            let checked = tokio::task::spawn_blocking(move || {
                ensure_dir_is_real(&layout.memory_dir, &layout.base)
            })
            .await;
            if let Err(message) = checked.unwrap_or_else(|e| Err(format!("任务执行异常: {e}")))
            {
                return format!(
                    "⚠️ 记忆目录安全检查未通过，没有清空任何内容、也没有同步任何删除：\
                     {message}\n\n请检查目录之后重试：{retry}"
                );
            }
        }
        // 登记先于【一切删除动作】（含 /clear all 的同步侧预删 prepare_clear）：
        // 预删会把已发布行物理删掉，之后 list_sessions 就取不到它们了。
        let session = self.session.clone();
        let layout = self.layout.clone();
        let all_scope = matches!(scope, Some(sync::ClearScope::All));
        let slash = self.slash.clone();
        // 结算条目：(channel, chat_id, 预删纪元, 登记前快照)。【预删纪元】=
        // 该登记发生在同步预删之前——登记的行就是随后被预删物理删除的行；
        // 本地失败 / 中止结算时，这类条目在已删键上保留；预删后导入的换代
        // 行（纪元=false）仍存活，按快照恢复（r47 P1-2：按「键」跳过会把
        // 存活的换代行当成已删封禁）。
        let mut cleared_marks: Vec<(String, String, bool, sync::MarkSnapshot)> = Vec::new();
        // 清理占位守卫（r45 P1-2）：登记键在清空进行期间 revive 不开门；
        // 活到 handle_clear 结束（Drop 只计数注销 cleanups，不占门）。
        let mut clear_cleanup_guards: Vec<sync::ClearCleanupGuard> = Vec::new();
        // 行域登记（持静默门，【先于一切删除动作】——含 /clear all 的同步侧
        // 预删）：把每个 (会话键, 行主键) 记为已删并关闭未绑定首发门。晚登记
        // 已删并关闭未绑定首发门——门释放后残留的停放/重投消息不会再重建任何
        // 已清会话。删除失败时标记随恢复路径解除（sessionRevive / 列表重现。
        // 列表重现走 refreshChats 的换代 → bump → revive 链路）。
        {
            let rows = tokio::task::spawn_blocking({
                let session = session.clone();
                move || session.list_sessions(None)
            })
            .await;
            match rows {
                Ok(Ok(summaries)) => {
                    for s in summaries {
                        // mark 原子返回【登记后的完整状态】（行值, 门, 新版本）：
                        // 整体保存，不与更早的快照拼接（r42 报告的 P1-4）。
                        // mark 与占位单锁合成（r47 P1-3）：占位在 mark 的同一
                        // 持锁内生效，revive 无锁间窗口。
                        let (marked, guard) = self.mark_session_deleted_with_cleanup(
                            &s.channel,
                            &s.chat_id,
                            Some(s.row_id),
                            true,
                        );
                        clear_cleanup_guards.push(guard);
                        cleared_marks.push((s.channel, s.chat_id, true, marked));
                    }
                }
                Ok(Err(e)) => {
                    // 枚举失败 = 无法拿到全部 (键, 行) 清单：【中止全清】——
                    // 继续删除会让未登记行脱离准入保护（导入并发建行也不参加
                    // 静默门）。先撤销本轮已登记的键（按快照精确恢复）。
                    for (channel, chat_id, _era, prior) in &cleared_marks {
                        // 首次枚举失败发生在任何预删之前：全部按快照恢复。
                        self.restore_deleted_mark(channel, chat_id, *prior);
                    }
                    return format!(
                        "⚠️ 清空前的会话清单读取失败，/clear 已中止：{e}\n\n请重试：{retry}"
                    );
                }
                Err(e) => {
                    for (channel, chat_id, _era, prior) in &cleared_marks {
                        // 首次枚举失败发生在任何预删之前：全部按快照恢复。
                        self.restore_deleted_mark(channel, chat_id, *prior);
                    }
                    return format!("⚠️ 清空任务执行异常，/clear 已中止: {e}\n\n请重试：{retry}");
                }
            }
        }
        // 同步侧先做（退出同步空间，或把会话删除传给其他设备）：它失败就什么都不清。
        // 记忆的删除在这里只留副本、登记清理意图（不可发布），等本地清空成功后才提交。
        // 【失败也要结算登记】：prepare_clear(All) 已经物理删除了部分已发布行——
        // 直接 return 会让本轮预登记（假墓碑 + 关门）封禁仍然存活的行。预删成功
        // 的部分按「已删」保留登记；未删的行按登记前快照恢复。
        let (mut sync_note, memory_clear, sync_deleted_keys) = match (&control, scope) {
            (Some(control), Some(scope)) => {
                match self.prepare_clear(control.clone(), scope).await {
                    Ok(result) => result,
                    Err(clear_error) => {
                        // 结算口径与同步侧实际提交对齐（r43 P1-1）：任务异常
                        // 时无法确证删行进度，保守保留全部登记（防重建优先）；
                        // 其余情形按错误携带的已删键结算——已删键保留登记
                        // （物理删除生效、无回退），未删键按登记前快照恢复。
                        // 已删键中不在首次登记里的（枚举之间建行后被预删，
                        // r49 P1-1）：补登记——引擎错误携带【被删行主键】，写
                        // Some(被删行)（不用行未知：绑定其它行不受拦，r51 实测
                        // 回归）。防重建不依赖枚举覆盖面。
                        for (c, id, row) in &clear_error.deleted_keys {
                            if cleared_marks
                                .iter()
                                .any(|(ch, id2, _, _)| ch == c && id2 == id)
                            {
                                continue;
                            }
                            let (_, guard) =
                                self.mark_session_deleted_with_cleanup(c, id, *row, true);
                            clear_cleanup_guards.push(guard);
                        }
                        for (channel, chat_id, era, prior) in &cleared_marks {
                            if clear_error.progress_unknown {
                                continue; // 保守：全部保留。
                            }
                            let key_deleted = clear_error
                                .deleted_keys
                                .iter()
                                .any(|(c, id, _)| c == channel && id == chat_id);
                            if *era && key_deleted {
                                // 预删纪元：该行物理删除已提交，登记保留。
                                continue;
                            }
                            // 存活换代行的门由显式新身份入口打开（r53 P1-2
                            // /P1-5：结算点自动开门会放行旧无绑定消息）；
                            // 结算点枚举随后修正墓碑。
                            self.restore_deleted_mark(channel, chat_id, *prior);
                        }
                        // 结算点最终枚举（r51 P1-1/P1-2）：仍存活的行统一
                        // 存活行结算（清自指/未知墓碑、开门、停放的无绑定
                        // 旧消息按源拒绝）。
                        self.settle_live_rows_at_clear_end().await;
                        return clear_error.message;
                    }
                }
            }
            _ => (String::new(), None, Vec::new()),
        };
        // 同步预删的键统一补登记（r51 P1-1）：预删删除的是「预删时刻该键的
        // 现行行」——它可能不在两次枚举里（枚举之间建行）、也可能与首轮登记
        // 的行不同（登记后被换代再预删）。引擎回传【被删行主键】，登记写
        // Some(被删行)：绑定旧行拦、绑定其它行（预删后导入的换代行）不受拦
        // （行未知墓碑会连绑定发送一起拦，r51 实测回归）；未绑定门保持关闭；
        // 结算中该键的登记一律保留（era=true：这批行确实被预删物理删除）。
        // 补登记前已入站的绑定消息由 route 实际行核读 / 桌面 presend 快照对
        // 拒绝（行已不在库中）。
        for (channel, chat_id, row) in &sync_deleted_keys {
            let (marked, guard) =
                self.mark_session_deleted_with_cleanup(channel, chat_id, *row, true);
            clear_cleanup_guards.push(guard);
            cleared_marks.push((channel.clone(), chat_id.clone(), true, marked));
        }
        // 二次 list_sessions：枚举与预删之间由并发导入建行的键补登记（导入不
        // 参加静默门，会脱离准入保护）。已预删的键不在列表里，不重复登记。
        {
            let rows2 = tokio::task::spawn_blocking({
                let session = session.clone();
                move || session.list_sessions(None)
            })
            .await;
            match rows2 {
                Ok(Ok(summaries2)) => {
                    for s in summaries2 {
                        // 行身份去重（r45 P1-1）：同键【同行】才算已登记——
                        // 预删提交后同键导入的换代行（行主键不同）必须重新
                        // 登记，否则 R1 的已删结果替代 R2 的登记，R2 被整表
                        // 删除后首发门保持开放，无绑定输入可按键重建。同键
                        // 同行（本轮未见预删的正常存活行）不重复登记，避免
                        // 无谓推进版本。
                        // 行感知原子登记（r47 P1-1）：比对【活登记】的行值——
                        // 同键同行已登记 → None（不推进版本）；换代行重新登记。
                        // mark 与占位单锁合成（r47 P1-3）。原子返回值整体保存
                        // （r43 P1-2），纪元=false（预删之后的登记）。
                        if let Some((marked, guard)) = self
                            .mark_session_deleted_row_aware_with_cleanup(
                                &s.channel, &s.chat_id, s.row_id, true,
                            )
                        {
                            clear_cleanup_guards.push(guard);
                            cleared_marks.push((s.channel, s.chat_id, false, marked));
                        }
                    }
                }
                _ => {
                    // 二次复核失败 = 无法确证枚举与预删之间导入建行的清单：
                    // 【中止全清】——继续会让未登记的新行被整表删除。结算口径
                    // 与本地失败一致：同步预删已提交的键保留登记，其余恢复。
                    // 残余窗口：二次清单返回之后、整表删除提交之前导入的行仍
                    // 可被删而不登记（闭合需要 store 级事务内核枚举，与 compact/
                    // goal 的口径同属文档化取舍）。
                    for (channel, chat_id, era, prior) in &cleared_marks {
                        let key_deleted = sync_deleted_keys
                            .iter()
                            .any(|(c, id, _)| c == channel && id == chat_id);
                        if *era && key_deleted {
                            continue; // 预删纪元 + 已预删：登记保留。
                        }
                        // 存活换代行的门由显式新身份入口打开（r53 P1-2/P1-5）；
                        // 结算点枚举随后修正墓碑。
                        self.restore_deleted_mark(channel, chat_id, *prior);
                    }
                    // 结算点最终枚举（r51 P1-1/P1-2）：中止后仍存活的行统一
                    // 存活行结算。
                    self.settle_live_rows_at_clear_end().await;
                    let propagated = if all_scope {
                        "已提交的会话删除仍会同步给其他设备、没有回退。"
                    } else {
                        ""
                    };
                    return format!(
                        "⚠️ 清空前复核会话清单失败，/clear 已中止。{propagated}\n\n请重试：{retry}"
                    );
                }
            }
        }
        // 全清主事务提交、缓存失效与 epoch 推进必须和模型 setter 串行：否则
        // 主事务与补删之间的一次提交会写回刚清掉的 KV。VACUUM/记忆清理都在
        // 同一阻塞任务内，持锁到它们结束，避免留下竞态窗口。
        let cleared = tokio::task::spawn_blocking(move || {
            let _guard = slash
                .as_ref()
                .and_then(|slash| slash.session_mutation_guard().ok());
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                clear_agent_state(&session, &layout)
            })) {
                Ok(Ok(summary)) => {
                    // 主事务已提交：缓存/epoch 失效之外再补删一次（幂等；主事务
                    // 已含同一前缀），避免提交与失效之间残留。
                    if let Some(slash) = slash.as_ref() {
                        slash.forget_all_session_models_locked();
                    }
                    Ok(summary)
                }
                Ok(Err(failure)) => {
                    if failure.sessions_cleared {
                        // 主事务已提交、只是 memory/ 收尾失败：模型状态同样失效。
                        if let Some(slash) = slash.as_ref() {
                            slash.forget_all_session_models_locked();
                        }
                    }
                    // sessions_cleared=false：库没动，模型覆盖原样保留。
                    Err(failure)
                }
                Err(_) => {
                    // 提交状态未知：只失效进程内缓存并推进 epoch，让下一次冷读按
                    // 数据库实际状态恢复；不补删 KV——主事务可能没有提交，删了会
                    // 丢掉仍然有效的模型设置。
                    if let Some(slash) = slash.as_ref() {
                        slash.invalidate_all_session_models_locked();
                    }
                    Err(ClearFailure {
                        sessions_cleared: true,
                        message: "清理任务异常中止（会话可能已清空）".to_string(),
                    })
                }
            }
        })
        .await;
        if control.is_some() {
            // 记忆清空等改动由同步引擎的下一轮发布出去（已退出空间时这一下没有作用）。
            self.notify_sync(false);
        }
        // 会话级运行期状态（usage 锚点、压缩防抖 / 冷却）随库一起归零：只要删除事务已提交，
        // 即便 memory/ 清理失败也不能让旧防抖判断留给新历史。安全闸 / 统计阶段失败时库没动，
        // 状态保留；任务 panic 时无从得知进度，按「可能已删」归零（多归零一次只丢防抖状态）。
        let sessions_cleared = match &cleared {
            Ok(Ok(_)) | Err(_) => true,
            Ok(Err(failure)) => failure.sessions_cleared,
        };
        if sessions_cleared {
            self.history.reset_runtime_state();
            self.ledger_clear_all();
        } else {
            // 删除事务没有提交（安全闸 / 统计失败等）：同步预删已提交的键
            // 【保留登记】（物理删除确实生效），其余键按登记前快照恢复——
            // 整键恢复会把已删行的防重建登记一起擦掉。
            for (channel, chat_id, era, prior) in &cleared_marks {
                let key_deleted = sync_deleted_keys
                    .iter()
                    .any(|(c, id, _)| c == channel && id == chat_id);
                if *era && key_deleted {
                    continue; // 预删纪元 + 已预删：登记保留。
                }
                // 存活换代行的门由显式新身份入口打开（r53 P1-2/P1-5）；
                // 结算点枚举随后修正墓碑。
                self.restore_deleted_mark(channel, chat_id, *prior);
            }
            // 结算点最终枚举（r51 P1-1/P1-2）：主事务未提交，仍存活的行统一
            // 存活行结算。
            self.settle_live_rows_at_clear_end().await;
        }
        // 本地清空成功之后才把记忆的删除登记为可发送；失败时不登记（重试时再走一遍）。
        // 登记时带上这次清理的操作标识：对不上（期间重新登记或撤销过）就不发布。
        if all_scope && matches!(&cleared, Ok(Ok(_))) {
            if let (Some(sync), Some((ids, op))) = (control.as_ref(), memory_clear) {
                let sync = sync.clone();
                let committed =
                    tokio::task::spawn_blocking(move || sync.commit_memory_clear(&ids, &op)).await;
                match committed {
                    Ok(Ok(0)) => {}
                    Ok(Ok(count)) => {
                        sync_note.push_str(&format!(
                            "\n\n多端同步已把 {count} 条记忆的删除登记给所有设备。"
                        ));
                    }
                    Ok(Err(error)) => {
                        sync_note.push_str(&format!(
                            "\n\n⚠️ 记忆的删除没能同步给其他设备（{error}）；本机已清空，\
                             重试 /clear confirm all 可以把这一步补上。"
                        ));
                    }
                    Err(e) => {
                        sync_note.push_str(&format!(
                            "\n\n⚠️ 记忆的删除没能同步给其他设备（任务异常: {e}）；本机已清空，\
                             重试 /clear confirm all 可以把这一步补上。"
                        ));
                    }
                }
            }
        }
        // 结算点最终枚举（r51 P1-1/P1-2）：对仍存活的 (键, 行) 做存活行结算
        // ——成功路覆盖「主事务提交与守卫释放之间导入」的行（清库成功但记忆
        // 清理未完成期间导入的行也在此被放开）。
        self.settle_live_rows_at_clear_end().await;
        match cleared {
            Ok(Ok(summary)) => format!("✅ 已清空 agent 本地状态：\n\n{summary}{sync_note}"),
            Ok(Err(failure)) => {
                // 回显从实际提交结果生成：all 范围下会话删除已经传给其他设备了，得说清。
                let propagated = if all_scope && control.is_some() {
                    "\n\n（注意：已发布的会话删除在此之前已同步给其他设备，没有回退。）"
                } else {
                    ""
                };
                format!(
                    "⚠️ 清空失败（可能部分文件被占用，可重试 {retry}）：{}{propagated}{sync_note}",
                    failure.message
                )
            }
            Err(e) => format!("⚠️ 清空任务执行异常: {e}"),
        }
    }

    /// `/log`：查看 / 发送 / 删除 agent/logs 下的日志文件。
    ///
    /// 子命令：
    /// - 无参 / `list`：列出日志文件的数量、名称与大小；
    /// - `get <name>`：CLI 回显日志内容（超 20KB 仅显示末尾）；支持媒体的外部 channel 以【文件】形式发送；
    /// - `del <name>`：删除单个日志；
    /// - `del all confirm`：删除全部日志（需二次确认）。
    ///
    /// 仅在 agent/logs 内操作，文件名不得含路径分隔符或 `..`，防目录穿越。
    /// 删除当日正在写入的日志后，下一次日志事件会自动重建文件（见 logging.rs 的
    /// `reopen_if_missing`）。
    fn handle_log(&self, channel: &str, content: &str) -> String {
        let mut parts = content
            .trim()
            .strip_prefix('/')
            .unwrap_or("")
            .split_whitespace();
        parts.next(); // 跳过 "log"
        let sub = parts.next().unwrap_or("");
        match sub.to_ascii_lowercase().as_str() {
            "" | "list" | "ls" => self.log_list(),
            "get" | "cat" | "show" => self.log_get(channel, parts.next().unwrap_or("")),
            "del" | "delete" | "rm" | "remove" => {
                let target = parts.next().unwrap_or("");
                let extra = parts.next().unwrap_or("");
                if target.eq_ignore_ascii_case("all") {
                    if extra.eq_ignore_ascii_case("confirm") || extra.eq_ignore_ascii_case("yes") {
                        self.log_delete_all()
                    } else {
                        "⚠️ 将删除 agent/logs 下【全部】日志文件，不可恢复。\n\n确认请输入：/log del all confirm"
                            .to_string()
                    }
                } else {
                    self.log_delete_one(target)
                }
            }
            _ => log_usage(),
        }
    }

    fn log_list(&self) -> String {
        let dir = &self.layout.logs_dir;
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return format!("日志目录 {} 不存在（尚未产生日志）。", dir.display());
            }
            Err(e) => return format!("读取日志目录失败：{e}"),
        };
        let mut files: Vec<(String, u64)> = Vec::new();
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                let name = entry.file_name().to_string_lossy().into_owned();
                files.push((name, size));
            }
        }
        if files.is_empty() {
            return "当前没有日志文件。".to_string();
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let total: u64 = files.iter().map(|(_, size)| size).sum();
        let mut out = format!(
            "日志文件（共 {} 个，合计 {}）：\n",
            files.len(),
            format_bytes(total)
        );
        for (name, size) in &files {
            out.push_str(&format!("\n- {name}（{}）", format_bytes(*size)));
        }
        out.push_str("\n\n用法：/log get <名称> 查看；/log del <名称> 删除单个；/log del all confirm 删除全部。");
        out
    }

    fn log_get(&self, channel: &str, name: &str) -> String {
        const MAX_BYTES: usize = 20_000;
        let path = match self.log_resolve(name) {
            Ok(p) => p,
            Err(e) => return e,
        };
        let file_name = path
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = match std::fs::metadata(&path) {
            Ok(m) => m.len(),
            Err(e) => return format!("读取日志失败：{e}"),
        };

        // 支持媒体的外部 channel：把日志复制进共享沙箱并按真实来源生成 marker。
        // enabled 只表示媒体能力，不选择其它目录；CLI/文本 channel 走下方文本回显。
        if media_channel_available(channel, &self.channels) {
            let media_dir = self.channels.media_dir.as_deref().map(PathBuf::from);
            if let Some(marker) = media_dir
                .as_ref()
                .and_then(|dir| log_media_marker(channel, dir, &path, &file_name, size))
            {
                return format!("📄 已准备日志附件 {file_name}（{}）。", format_bytes(size))
                    + "\n"
                    + &marker;
            }
            // media 目录不可用或复制失败 → 回退到文本回显。
        }

        // 只读末尾 MAX_BYTES：daily 日志只按日期轮转、不按大小，debug 级别一天可达数百 MB，
        // 整文件读进内存既长时间阻塞路由任务，在 APK 上还会直接触发 LMK。
        let bytes = {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = match std::fs::File::open(&path) {
                Ok(f) => f,
                Err(e) => return format!("读取日志失败：{e}"),
            };
            if size > MAX_BYTES as u64 {
                if let Err(e) = file.seek(SeekFrom::End(-(MAX_BYTES as i64))) {
                    return format!("读取日志失败：{e}");
                }
            }
            let mut buf = Vec::new();
            if let Err(e) = file.take(MAX_BYTES as u64).read_to_end(&mut buf) {
                return format!("读取日志失败：{e}");
            }
            buf
        };
        // 聊天窗按 Markdown 渲染：裸日志的单换行会被折成空格（整段糊在一起），行首的
        // `#` / `-` / `1.` 还会被当成标题或列表。围栏代码块原样保留行与缩进。
        let body = String::from_utf8_lossy(&bytes);
        let (header, body) = if size <= MAX_BYTES as u64 {
            (
                format!("📄 {file_name}（{}）：", format_bytes(size)),
                body.to_string(),
            )
        } else {
            (
                format!(
                    "📄 {file_name}（{}，仅显示末尾 {}）：",
                    format_bytes(size),
                    format_bytes(MAX_BYTES as u64)
                ),
                format!("…(前略)…\n{body}"),
            )
        };
        format!("{header}\n\n{}", fenced_block(&body))
    }

    fn log_delete_one(&self, name: &str) -> String {
        if name.is_empty() {
            return "用法：/log del <日志文件名>（名称见 /log）".to_string();
        }
        let path = match self.log_resolve(name) {
            Ok(p) => p,
            Err(e) => return e,
        };
        if !path.exists() {
            return format!("日志文件不存在：{name}");
        }
        match std::fs::remove_file(&path) {
            Ok(()) => format!("✅ 已删除日志：{name}"),
            Err(e) => format!("删除失败：{e}"),
        }
    }

    fn log_delete_all(&self) -> String {
        let dir = &self.layout.logs_dir;
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return "日志目录不存在，无需删除。".to_string();
            }
            Err(e) => return format!("读取日志目录失败：{e}"),
        };
        let mut deleted = 0usize;
        let mut failed: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            match std::fs::remove_file(&path) {
                Ok(()) => deleted += 1,
                Err(_) => failed.push(name),
            }
        }
        let mut out = format!("✅ 已删除 {deleted} 个日志文件。");
        if !failed.is_empty() {
            out.push_str(&format!(
                "\n⚠️ 以下 {} 个未能删除（可能被占用）：{}",
                failed.len(),
                failed.join("、")
            ));
        }
        out
    }

    /// 把日志文件名解析到 logs_dir 内的路径，拒绝目录穿越（分隔符 / `..` / 绝对路径）。
    fn log_resolve(&self, name: &str) -> std::result::Result<PathBuf, String> {
        resolve_log_name(&self.layout.logs_dir, name)
    }

    /// `/cancel` 的路由层处理。
    ///
    /// - 有 running turn：触发同一 `(channel, chat_id)` 下全部 `CancellationToken`，并立即回送
    ///   「已请求停止」。active 条目必须保留到各 turn 真正退出时再自移除。
    /// - 无 running turn：直接回送「当前没有正在运行的任务」，不创建新 turn、不写 session。
    async fn route_cancel(self: &Arc<Self>, key: TurnKey) {
        let (matched, all_already_cancelled) =
            self.active_cancel_session(&key.channel, &key.chat_id);
        match matched {
            0 => {
                let _ = self
                    .outbound_tx
                    .send(BusMessage::new(
                        key.channel,
                        key.chat_id,
                        "当前没有正在运行的任务。".to_string(),
                    ))
                    .await;
            }
            count => {
                let response = if count == 1 {
                    if all_already_cancelled {
                        "已请求停止当前任务，请稍候。".to_string()
                    } else {
                        "已请求停止当前任务。".to_string()
                    }
                } else if all_already_cancelled {
                    format!("已请求停止当前会话的 {count} 个任务，请稍候。")
                } else {
                    format!("已请求停止当前会话的 {count} 个任务。")
                };
                let _ = self
                    .outbound_tx
                    .send(BusMessage::new(key.channel, key.chat_id, response))
                    .await;
            }
        }
    }

    /// 为「无活动 turn」的会话启动一个新 turn 任务（**同步**：见上方 active map 访问说明）。
    ///
    /// 同步持锁完成 `check + spawn + insert`（spawn 本身不 await），保证 turn 任务的自移除
    /// 不会抢在我们插入前把条目删掉，避免「插入已完成 turn 的僵尸条目」的窄窗口竞争。
    /// 返回 [`Spawned::GateHeld`] 表示静默门被生命周期操作持有、现在无法启动；
    /// [`Spawned::Merging`] 表示多端同步正在往这个会话合入消息。两种情况调用方都稍后重投，
    /// 变体携带挡停时刻的未绑定门代（r60 P1-3：park 入队共用同一代次）。
    fn spawn_turn(self: &Arc<Self>, msg: BusMessage) -> Spawned {
        // 静默门拒绝与门代快照同一有效边界（r61 P1-2）：先同锁读代再尝试
        // 占用静默槽位，拒绝沿用读到的代——读代与拒绝之间的门代推进会让
        // 条目带【旧代】，重投比对失配按源拒绝（保守拒）。
        let gate_generation = self.gate_generation_at(&msg.channel, &msg.chat_id);
        if !self.gate.try_begin_turn() {
            return Spawned::GateHeld(gate_generation);
        }
        let msg_handoff_id = msg.handoff_id();
        // 排队期间已被取消的交接：不启动，直接以 Cancelled 回执收口。
        if let (Some(router), Some(handoff_id)) = (self.bot_router.as_ref(), msg.handoff_id()) {
            if router.take_cancelled_handoff(&msg.channel, &msg.chat_id, handoff_id) {
                router.notify(
                    &msg.channel,
                    &msg.chat_id,
                    Some(handoff_id),
                    crate::bots::HandoffOutcome::Cancelled,
                );
                self.gate.end_turn();
                return Spawned::Yes;
            }
        }
        let key = TurnKey::from_msg(&msg);

        loop {
            let mut active = self.active.lock().expect("active map 锁未被毒化");
            // 双重检查：事件通道关闭重路由等路径可能已在极短时间内建出同 key turn。
            if let Some(existing) = active.get(&key) {
                let tx = existing.event_tx.clone();
                drop(active);
                // 行域核验（快速插队分支同 offer）：绑定旧行 / 未绑定门关闭的
                // 消息不得插入可能已换代的新 turn——内存判定后再对【实际行】
                // 核读（连续换代由实际行裁决；此时已释放 active 锁，不持锁等连接）。
                if self.deleted_blocks(&key.channel, &key.chat_id, msg.expected_record_id()) {
                    self.gate.end_turn();
                    return Spawned::Discarded;
                }
                if let Some(expected) = msg.expected_record_id() {
                    match self.session.session_row_id(&key.channel, &key.chat_id) {
                        Ok(Some(actual)) if actual != expected => {
                            self.gate.end_turn();
                            return Spawned::Discarded;
                        }
                        Ok(None) | Err(_) => {
                            self.gate.end_turn();
                            return Spawned::Discarded;
                        }
                        Ok(Some(_)) => {}
                    }
                }
                match tx.try_send(Interjection::AppendMessage(msg.clone())) {
                    Ok(()) => {
                        // 未真正启动新 turn：释放本次占用的槽位。
                        self.gate.end_turn();
                        return Spawned::Yes;
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        tracing::warn!(
                            "turn 插队队列已满，丢弃补充输入 ({}:{})",
                            key.channel,
                            key.chat_id
                        );
                        // C2：丢弃即收口（会话绑定的 pending-only），并给用户失败回执。
                        self.reject_pending_web_ticket(&msg);
                        self.notify_dropped(&msg);
                        self.gate.end_turn();
                        return Spawned::Dropped;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        if self.active_remove_if_same_event_tx(&key, &tx) {
                            tracing::debug!(
                                "spawn_turn 发现关闭的 active 事件通道，已移除僵尸条目后重试 ({}:{})",
                                key.channel,
                                key.chat_id
                            );
                            continue;
                        }
                        // 条目已被替换，重试投递到最新 active。
                        continue;
                    }
                }
            }

            // 与 run_turn_inner 的 `is_cron` 分支同源：cron 轮次不加载也不持久化会话历史。
            let touches_history = !msg.is_cron_task();
            // 行身份核验【与登记同一临界区】（r36 被采纳形态，本轮恢复）：route
            // 预检与本核验之间，「删除 + 同键导入」可能已完整走完——内存标记
            // 无法表达连续换代（R1→R2→R3 的旧墓碑会被新墓碑覆盖），这里的库读
            // 按【实际行】裁决一切代次：失配 / 缺行 / 读失败一律丢弃（fail-
            // closed）。代价是 active 锁内一次索引读（P2-2 记录在案的有意
            // 取舍：正确性优先于路由延迟）。核验与登记同锁 → 检查-登记间隙
            // 不可被完整穿越的清理穿过。
            if let Some(expected) = msg.expected_record_id() {
                match self.session.session_row_id(&key.channel, &key.chat_id) {
                    Ok(Some(actual)) if actual != expected => {
                        drop(active);
                        self.gate.end_turn();
                        return Spawned::Discarded;
                    }
                    Ok(None) | Err(_) => {
                        drop(active);
                        self.gate.end_turn();
                        return Spawned::Discarded;
                    }
                    Ok(Some(_)) => {}
                }
            }
            // 行域标记 / 未绑定门（内存判定，锁内第二道）：绑定旧行或未绑定门
            // 关闭的同样丢弃。
            if self.deleted_blocks(&key.channel, &key.chat_id, msg.expected_record_id()) {
                drop(active);
                self.gate.end_turn();
                return Spawned::Discarded;
            }
            // 批量清理登记（一键清空/归档全部会话）：该会话可能马上要被归档/删除，
            // 连不碰历史的 cron 轮次也不放行（清理一侧的忙碌判定覆盖任意活动 turn，
            // 这项检查与登记同锁序，堵住「检查之后、写入之前刚好启动」的窗口）。
            // 撞上的消息与撞上合入的同路稍后重投。
            let (cleanup_hit, gate_generation) =
                self.cleanup_registered(&key.channel, &key.chat_id);
            if cleanup_hit {
                drop(active);
                self.gate.end_turn();
                return Spawned::Merging(gate_generation);
            }
            // 多端同步正在往这个会话合入消息（docs/multi-device-sync.md §7.3）：会改历史的
            // turn 现在不能开始，否则远端消息会夹进本机的一问一答中间。这项检查与下面的登记
            // 在同一次持锁里；合入一侧登记前也在这把锁里确认没有活动 turn（`begin_merge`）。
            if touches_history {
                let (merge_hit, gate_generation) =
                    self.merge_registered(&key.channel, &key.chat_id);
                if merge_hit {
                    drop(active);
                    self.gate.end_turn();
                    return Spawned::Merging(gate_generation);
                }
            }

            let cancel = CancellationToken::new();
            let (event_tx, event_rx) = mpsc::channel::<Interjection>(32);
            let mgr = self.clone();
            let cancel_for_task = cancel.clone();
            let event_tx_for_task = event_tx.clone();
            // 生命周期观察者：在任务 spawn 之前（仍持 active 锁）上报「已启动」，保证
            // 它先于本 turn 的任何 outbound / terminal / ended 回调发生。
            self.observe_begun(&msg);
            // turn 任务的真正执行
            // spawn 返回的 JoinHandle 立即 drop：tokio spawned 任务在句柄 drop 时继续运行
            // （detach），取消改由 `cancel` 控制，故无需保存句柄。
            tokio::spawn(async move {
                mgr.run_turn(msg, cancel_for_task, event_rx, event_tx_for_task)
                    .await;
            });
            active.insert(
                key,
                ActiveTurn {
                    cancel,
                    event_tx,
                    touches_history,
                    final_delivered: false,
                    handoff_id: msg_handoff_id,
                    commit: Arc::new(Mutex::new(())),
                    started: std::time::Instant::now(),
                },
            );
            return Spawned::Yes;
        }
    }

    /// 宿主在 agent loop 之外直接删掉库里的某个会话后调用：清掉该会话的运行期状态
    /// （usage 锚点、压缩防抖 / 冷却 / rapid-refill 地板），与 `/clear` 对全部会话做的
    /// 归零同源。只动内存缓存，不读写库；活动 turn 下调用也安全（状态按需重建）。
    pub fn forget_session(&self, channel: &str, chat_id: &str) {
        self.history.forget_session(channel, chat_id);
        self.ledger_forget(channel, chat_id);
    }

    /// 会话确认删除：[`Self::forget_session`] 的缓存清理 + 删除标记。标记让
    /// 准入丢弃该会话后续到达的消息（停放重投逐条带终止回执出局）——批量
    /// 删除释放守卫后的自动重投、以及释放后才到达路由的消息，都不会把旧文本
    /// 写进同键新记录或重建已删会话。普通合入的缓存失效【不得】走这里（见
    /// 宿主 `session_changed` 的 deleted 分支）。
    pub fn forget_session_deleted(
        &self,
        channel: &str,
        chat_id: &str,
        deleted_row: Option<i64>,
        block_unbound: bool,
    ) -> (Option<Option<i64>>, bool, u64) {
        self.history.forget_session(channel, chat_id);
        self.ledger_forget(channel, chat_id);
        self.mark_session_deleted(channel, chat_id, deleted_row, block_unbound)
    }

    /// 删除丢弃的按来源结算（同步；回执经 tokio::spawn 投出，不阻塞路由/重投）：
    /// 桌面用户消息（带 client_ref）复用批量清空拒绝文案——前端按 isBulkReject
    /// 结算终态并解除忙碌，client_ref 原样带回；交接消息按失败通知等待方（与
    /// 过限结算同口径），不挂到超时；定时任务静默丢弃（下一次调度自会因会话
    /// 不存在而终止）。无关联来源不发用户回执——否则会误结算当前发送。
    fn reject_deleted_detached(&self, msg: &BusMessage) {
        // C2：丢弃即收口——墓碑/行失配/门代失配命中的发送若带 Web 票据，先按
        // 会话绑定收掉（pending-only）：删除事务执行时票据可能尚未创建（如 Web
        // 首发已过提交闸门才撞上删除），这里不收就会留下可进重启恢复候选的
        // pending 票（设计 §4.1 交接处收尾）。
        self.reject_pending_web_ticket(msg);
        if let Some(client_ref) = msg.client_ref() {
            // 回执任务上限：出站积压时不无限生成等待发送的任务（回执是
            // 终态提示，丢弃计数 + 日志即可；删除本身已有会话级可见后果）。
            if DELETED_REJECT_INFLIGHT.load(std::sync::atomic::Ordering::SeqCst)
                >= DELETED_REJECT_INFLIGHT_MAX
            {
                tracing::warn!(
                    "删除丢弃回执达到在途上限（{DELETED_REJECT_INFLIGHT_MAX}），本条仅记日志"
                );
            } else {
                // 原子占位：检查与递增一次完成，并发调用不会同时越过上限；
                // 任务被取消 / panic 时守卫的 Drop 归还名额。
                let prev =
                    DELETED_REJECT_INFLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if prev >= DELETED_REJECT_INFLIGHT_MAX {
                    DELETED_REJECT_INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    tracing::warn!(
                        "删除丢弃回执达到在途上限（{DELETED_REJECT_INFLIGHT_MAX}），本条仅记日志"
                    );
                    return;
                }
                let key = TurnKey::from_msg(msg);
                let mut receipt = BusMessage::new(key.channel, key.chat_id, DELETED_REJECT_TEXT);
                receipt = receipt.with_client_ref(client_ref.to_string());
                let tx = self.outbound_tx.clone();
                // 守卫在【spawn 外】构造并随 future 移入——运行时关停时任务在
                // 首次 poll 前被同步丢弃，future 外构造的守卫照样归还名额。
                let guard = RejectSlotGuard;
                tokio::spawn(async move {
                    let _guard = guard;
                    let _ = tx.send(receipt).await;
                });
            }
            return;
        }
        if let Some(router) = &self.bot_router {
            router.notify(
                &msg.channel,
                &msg.chat_id,
                msg.handoff_id(),
                crate::bots::HandoffOutcome::Failed(DELETED_REJECT_TEXT.into()),
            );
        }
        tracing::debug!(
            "会话已确认删除，非用户来源消息丢弃 ({}:{})",
            msg.channel,
            msg.chat_id
        );
    }

    /// 同键新身份入口（导入 / 回收站恢复 /「与智能体对话」重开）打开未绑定首发
    /// 门：见 [`TurnManager::revive_session`]（实现与本方法同类型、跨文件 impl）。
    pub fn revive_session_lifecycle(&self, channel: &str, chat_id: &str) {
        self.revive_session(channel, chat_id);
    }

    /// 会话被删除（含同步远端删除）时一并失效会话级模型缓存。
    pub fn forget_session_model(&self, channel: &str, chat_id: &str) {
        if let Some(slash) = self.slash.as_ref() {
            slash.forget_session_model(channel, chat_id);
        }
    }

    /// 测试 / 观测用：是否所有会话都没有活动 turn（review 不计入——它不阻塞下一轮 turn）。
    pub fn is_idle(&self) -> bool {
        self.gate.running().0 == 0
    }

    /// 测试 / 观测用：等待直到前台 turn 槽位全部释放，替代轮询。
    pub async fn wait_turns_idle(&self) {
        self.gate.wait_turns_idle().await;
    }

    /// 测试 / 观测用：等待直到完全静默（turn 与 review 槽位全部释放）。
    pub async fn wait_quiescent(&self) {
        self.gate.wait_quiescent().await;
    }

    /// turn 任务的「外壳」：负责无论 turn 如何结束（正常 / 取消 / panic）都从 active map
    /// 移除自己，并把残留插队输入重新路由为新 turn（避免丢失用户输入）。
    ///
    /// 把主体放进子任务再 await 其 JoinHandle：即使主体 panic，本任务也能继续做清理，
    /// 不会在 active map 留下永远不会被移除的僵尸条目。
    async fn run_turn(
        self: Arc<Self>,
        msg: BusMessage,
        cancel: CancellationToken,
        event_rx: mpsc::Receiver<Interjection>,
        event_tx: mpsc::Sender<Interjection>,
    ) {
        let key = TurnKey::from_msg(&msg);

        // Bot Mode：bot 会话（bot-<name> / grp-<gid>-<member>）解析 persona 并持有
        // 活动读锁；取锁后重读一次定义，避免等锁期间完成的恢复出厂设置/reload 让
        // 本 turn 继续使用旧 persona（同 bot 的恢复会复用同一把锁）。
        let bot_scoped = msg.channel == crate::bots::BOT_CHANNEL
            && (msg.chat_id.starts_with("bot-") || msg.chat_id.starts_with("grp-"));
        let mut attempts = 0;
        let mut unstable = false;
        let (persona, _memory_activity) = loop {
            let Some(p) = self.bots.persona_for_chat(&msg.channel, &msg.chat_id) else {
                break (None, None);
            };
            let guard = p.memory_activity.clone().read_owned().await;
            match self.bots.persona_for_chat(&msg.channel, &msg.chat_id) {
                Some(latest) if Arc::ptr_eq(&latest.memory_activity, &p.memory_activity) => {
                    break (Some(latest), Some(guard));
                }
                // bot 在等锁期间被删除：放弃解析（下面按 bot 缺失拒绝本轮，不降级主 persona）。
                None => {
                    drop(guard);
                    break (None, None);
                }
                // 等锁期间注册表重新加载：丢弃旧锁，按最新注册表重读（有限次；
                // 耗尽则拒绝本轮，绝不持旧锁/旧 persona 运行，也不降级主 persona）。
                Some(_) => {
                    attempts += 1;
                    if attempts >= 4 {
                        tracing::warn!(
                            channel = %msg.channel,
                            chat_id = %msg.chat_id,
                            "bot persona 在取活动锁期间连续变更，拒绝本轮"
                        );
                        drop(guard);
                        unstable = true;
                        break (None, None);
                    }
                    drop(guard);
                }
            }
        };
        let bot_reject_reason = if bot_scoped {
            if unstable {
                Some("该智能体配置正在变更，请稍后重试。".to_string())
            } else if persona.is_none() {
                tracing::warn!(
                    channel = %msg.channel,
                    chat_id = %msg.chat_id,
                    "bot 会话找不到对应智能体，拒绝按主 persona 运行"
                );
                Some("该智能体不存在或已被删除，消息未处理。".to_string())
            } else {
                None
            }
        } else {
            None
        };
        let bot_ctx = crate::bots::BotTurnCtx {
            bot_name: persona.as_ref().map(|p| p.name.clone()),
            identity_name: persona
                .as_ref()
                .map(|p| p.name.clone())
                .unwrap_or_else(|| "RClaw".to_string()),
            identity_display: persona
                .as_ref()
                .map(|p| p.def.title.clone())
                .unwrap_or_else(|| "RClaw".to_string()),
            chat_key: crate::bots::chat_key(&msg.channel, &msg.chat_id),
            chain: msg.agent_chain().to_vec(),
            roster: self.bots.roster(),
        };
        // 每 bot 独立记忆：memory 工具经 task-local 路由到 bot 自己的 MemoryStore。
        let persona_memory = persona.as_ref().map(|p| p.memory.clone());

        // 子任务跑真正的 turn 主体，返回「未处理的插队输入」。
        let mgr = self.clone();
        let panic_report_target = msg.clone();
        let is_user_turn = msg.source() == MessageSource::User;
        // 取出当前消息的工具沙箱权限（napcat max QQ = Unrestricted），用 task-local 注入子任务：
        // per-task 隔离避免并发 turn 串档；读不到（如后台 review fork）默认回退 Sandboxed。
        let access = msg.tool_access();
        // Layer 2a（ZCode 移植）：顶层 turn 的取消令牌进 task-local，供前台子代理
        // 自动转后台建立「父取消 → 子取消」联动（detach 后由调用方解除）。
        let cancel_for_scope = cancel.clone();
        let chat_scope = Some((
            panic_report_target.channel.clone(),
            panic_report_target.chat_id.clone(),
        ));
        // 附件读取授权的会话作用域（R19-01）：Read 工具的 attachment 分支只在
        // 发送它的会话轮次内可用；读不到作用域一律拒绝（fail-closed）。
        let attach_scope = (
            panic_report_target.channel.clone(),
            panic_report_target.chat_id.clone(),
        );
        // 内层也要事件通道发送端：终局投递标记按它校验 active 条目身份（防误标换代
        // 后的新 turn）；外壳自身在清理时还要用，克隆一份随闭包 move。
        let event_tx_for_inner = event_tx.clone();
        // 项目工作目录派生（docs/projects-directory-design.md v3 §3.1/§3.2/§4.1）：
        // 每轮开始查一次（三表 JOIN + 行身份校验）。Err（DB 失败）与非法值在 store
        // 侧已归一为 Unavailable——这里把 Unavailable 视为「目录不可用」并保留
        // turn_cwd = Some(哨兵不可行)，故 Unavailable 与 None 都落 Storage 态，
        // 差异仅在系统提示文案（后续由 hint/pending 消费端补足）。
        //
        // hint（§3.2）：派生优先——成员行已提交则派生覆盖 hint；仅 `Ok(None)`
        //（确实无可生效配置）且消息携带 hint 时，经 §5 规则校验后生效。Err/
        // Unavailable 不消费 hint（fail-closed，不猜测）；非法 hint 同样不生效
        //（不静默换根，当前架构下落 Storage，系统提示文案在 §4.4 补足差异）。
        let turn_workspace: rclaw_tools::access::TurnWorkspace = {
            let source = self
                .session
                .projects()
                .project_dir_source(&attach_scope.0, &attach_scope.1);
            match source {
                Ok(rclaw_store::project::DirSource::Project(dir)) => {
                    // 已存值与 hint 同规则校验（codex r1 P1-01）：两轮之间目录可能被
                    // 删除/替换/改成指向存储子树的链接——失效即 Unavailable，不带着
                    // 未复核的值进授权层。物理校验在阻塞线程池（R3-P3-05）。
                    match validate_workspace_hint_off_thread(&dir, &self.layout, &cancel).await {
                        Some(physical) => rclaw_tools::access::TurnWorkspace::Project(physical),
                        None => rclaw_tools::access::TurnWorkspace::Unavailable(
                            "项目目录配置非法或已失效",
                        ),
                    }
                }
                Ok(rclaw_store::project::DirSource::MemberWithoutDir) => {
                    // R4-P1-01：正式归属已存在但项目纯分组——在途旧 hint 一律
                    // 不生效（会话已归属 B 时不得落进其它项目 A 的目录），
                    // 工具基座按 agent storage。
                    rclaw_tools::access::TurnWorkspace::Storage
                }
                Ok(rclaw_store::project::DirSource::None) => {
                    // hint（§3.2）：派生优先——成员行已提交则派生覆盖 hint；仅
                    // 「确实无可生效配置」且消息携带 hint 时经 §5 规则校验后生效。
                    // Err/Unavailable 不消费 hint（fail-closed，不猜测）。
                    // R3-P1-05：hint 附带目标项目 id 时先复核项目仍活跃——pending
                    // 归属的目标被软删后（DB 已查无活跃归属，正是本分支前提），
                    // 在途消息不得再按旧 hint 落到原目录；复核失败/项目已删都
                    // 忽略 hint（与「软删回落 Storage」同语义）。
                    // R5-P1-02：再核对归属版本——消息发出后归属被迁移/移出时
                    // （成员行已不存在，本分支前提）版本已推进，旧意图作废。
                    // 有 hint 但版本缺失一律不消费（fail-closed：新发送路径总是
                    // 带版本；无 hint 的重放/门面路径不受影响）。
                    let projects = self.session.projects();
                    let hint_usable =
                        workspace_hint_usable(&projects, &attach_scope.0, &attach_scope.1, &msg);
                    match msg.workspace_hint() {
                        Some(hint) if hint_usable => {
                            // 物理校验在阻塞线程池（R3-P3-05）：hint 来自本机磁盘路径，
                            // 断开的网络盘不得占住 Tokio worker。
                            match validate_workspace_hint_off_thread(hint, &self.layout, &cancel)
                                .await
                            {
                                Some(physical) => {
                                    rclaw_tools::access::TurnWorkspace::Project(physical)
                                }
                                // 非法 hint 不静默换根（P0-02）：拒绝而非回落存储目录。
                                None => rclaw_tools::access::TurnWorkspace::Unavailable(
                                    "项目目录配置非法或已失效",
                                ),
                            }
                        }
                        _ => rclaw_tools::access::TurnWorkspace::Storage,
                    }
                }
                Ok(rclaw_store::project::DirSource::Unavailable(reason)) => {
                    rclaw_tools::access::TurnWorkspace::Unavailable(reason)
                }
                Err(_) => rclaw_tools::access::TurnWorkspace::Unavailable("查询项目目录失败"),
            }
        };
        let inner: JoinHandle<Vec<BusMessage>> = tokio::spawn(async move {
            let mut event_rx = event_rx;
            if let Some(reason) = bot_reject_reason {
                // bot / 群成员会话找不到 persona 或配置持续抖动：不落到主 persona
                //（会绕过角色提示、独立记忆与 denied_tools），明确回执并结束本轮。
                mgr.reject_pending_web_ticket(&msg);
                if cancel.is_cancelled() {
                    return drain_leftovers(&mut event_rx);
                }
                let body = if msg.is_cron_task() {
                    cron_report(&msg, &reason, false)
                } else {
                    reason.clone()
                };
                mgr.observe_terminal(&msg, &body);
                let _ = mgr
                    .outbound_tx
                    .send(final_reply_msg(&msg, body.clone()))
                    .await;
                if let Some(router) = &mgr.bot_router {
                    router.notify(
                        &msg.channel,
                        &msg.chat_id,
                        msg.handoff_id(),
                        crate::bots::HandoffOutcome::Failed(reason),
                    );
                }
                return drain_leftovers(&mut event_rx);
            }
            // ask_user 代次绑定（R11-P2-01）：本轮登记的问题记下会话行身份——
            // 会话同键换代后，新会话（新 record_id）不得看到/应答旧代提问。
            let turn_record_id = msg.expected_record_id();
            let fut = rewind::CURRENT_CHAT.scope(
                chat_scope,
                rclaw_tools::turn_state::scope_top_level(
                    persona_memory,
                    Some(cancel_for_scope),
                    crate::agent_tools::ask_user::scope_ask_chat_record(
                        turn_record_id,
                        rclaw_tools::files::scope_attachment_chat(
                            attach_scope.0,
                            attach_scope.1,
                            // 权限 + 工作目录合一单层包裹（scope_turn）：权限与目录同点
                            // 建立，深 future 树不再为目录态多付一层 task_local。
                            rclaw_tools::access::scope_turn(
                                access,
                                turn_workspace,
                                mgr.run_turn_inner(
                                    msg,
                                    cancel,
                                    event_rx,
                                    event_tx_for_inner,
                                    persona,
                                ),
                            ),
                        ),
                    ),
                ),
            );
            crate::bots::scope_bot_ctx(bot_ctx, fut).await
        });
        let leftovers = match inner.await {
            Ok(v) => v,
            Err(join_err) => {
                tracing::error!("turn 任务异常结束（panic）: {join_err}");
                // 交接等待方不能一直挂到超时：panic 也算一次失败回执（仅 Agent 来源）。
                if let Some(router) = &self.bot_router {
                    router.notify(
                        &panic_report_target.channel,
                        &panic_report_target.chat_id,
                        panic_report_target.handoff_id(),
                        crate::bots::HandoffOutcome::Failed("任务异常终止：内部执行错误。".into()),
                    );
                }
                if panic_report_target.is_cron_task() {
                    let report =
                        cron_report(&panic_report_target, "任务异常终止：内部执行错误。", false);
                    // panic 的 cron 轮按失败形态有终局：观察者同样收到 terminal。
                    self.observe_terminal(&panic_report_target, &report);
                    let _ = self
                        .outbound_tx
                        .send(final_reply_msg(&panic_report_target, report))
                        .await;
                }
                Vec::new()
            }
        };

        // turn 主体已结束：无论正常收尾、/cancel 还是 panic，都不再有终局回复投递
        //（取消清理刻意不发收尾回复）。标记后，本条目在清理完成前不再把命令回复判成
        // intermediate——否则 /cancel 后立即发送的命令会把忙碌态永久卡住。按事件通道
        // 身份校验：等待清理的间隙里路由层可能已用同 key 换上新一代 turn。
        self.mark_final_delivered_if_same(&key, &event_tx);

        // 从 active 移除自己（turn 已结束）。若旧 active 已被路由层清理并替换成新 turn，
        // 这里不能按 key 无条件删除，否则会误删新 turn，破坏 per-session 单写者约束。
        if !self.active_remove_if_same_event_tx(&key, &event_tx) {
            tracing::debug!(
                "turn 结束清理时 active 已不存在或已被替换 ({}:{})",
                key.channel,
                key.chat_id
            );
        }
        // 无论 active 条目如何结束，本 turn 的静默门槽位必须释放。
        self.gate.end_turn();
        // 生命周期观察者：与 spawn_turn 的 begun 一一配对（正常 / 取消 / panic 均到此）；
        // 放在残留插队重路由之前——它们各自会作为新 turn 再上报 begun。
        self.observe_ended(&panic_report_target);
        // 多端同步：turn 运行期间不发布这个会话，它写下的消息现在可以发了（cron 轮次不写
        // 会话历史，不用通知）。
        if !panic_report_target.is_cron_task() {
            self.notify_sync(true);
        }

        // 残留插队输入：按到达顺序重新路由为新 turn，确保用户输入不丢失
        // （例如补充正好在本 turn 收尾时到达、未被安全点处理到）。
        for leftover in leftovers {
            self.route(leftover).await;
        }

        // Curate only after the user turn has refreshed usage telemetry and any already-queued
        // leftovers have been re-routed. If a leftover starts another turn, the idle guard skips
        // this pass so the Curator cannot archive the exact dormant Skill that message will use.
        if is_user_turn {
            self.reviews.curate_if_idle();
        }
    }

    /// 构造轮内压缩上下文（`in_turn` 模块的共享环境）。
    ///
    /// `key` 由调用方持有（msg 的 TurnKey 是确定性派生，turn 生命周期内不变）；
    /// `schemas` 由调用方按当前快照收集（静态面 + 动态激活面）——每个迭代重建一次，
    /// 供 anchored 估算在锚点缺失（压缩后已失效 / 从未记录）时回退纯启发式使用。
    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn in_turn_ctx<'a>(
        &'a self,
        key: &'a TurnKey,
        msg: &'a BusMessage,
        cancel: &'a CancellationToken,
        system: &'a str,
        schemas: &'a [ToolSchema],
        sink: &'a crate::turn::history::CompressionSink,
        view: &'a ViewProvenance,
        prefix_unavailable: &'a std::sync::atomic::AtomicBool,
        loaded_watermark: Option<rclaw_store::session::SessionWatermark>,
        loaded_boundary_id: Option<i64>,
        view_last_id: i64,
        own_writes: &'a in_turn::OwnWriteWitness,
    ) -> in_turn::InTurnContext<'a> {
        in_turn::InTurnContext {
            history: &self.history,
            opts: &self.opts,
            key,
            msg,
            cancel,
            system,
            schemas,
            sink,
            view,
            prefix_unavailable,
            loaded_watermark,
            loaded_boundary_id,
            view_last_id,
            own_writes,
        }
    }

    /// C2：消息带 Web 发送票据但本轮不会进入 Web 轮（被拒 / 只回执）时按票据收口。
    ///
    /// 设计 v20 §4.1/§4.2：拒绝判定必须在**首次持久副作用之前**，票据不能留在
    /// pending 里等 TTL 或重启重投。
    fn reject_pending_web_ticket(&self, msg: &BusMessage) {
        if let Some(send_id) = msg.web_send_id() {
            // 消息还没进入 Web 轮领取，票只可能是 pending；按 channel/chat 绑定收口，
            // 不触碰别的会话或已被他人领取的票（R2 P1-04）。
            let _ =
                self.session
                    .reject_pending_turn_if_pending_in(send_id, &msg.channel, &msg.chat_id);
        }
    }

    /// turn 的真正主体，叠加取消与插队
    ///
    /// `persona`：Bot Mode 会话（bot-… / grp-…）解析出的 bot persona；None = 主 persona。
    /// 返回值：未被安全点处理掉的插队补充文本（交给上层重新路由）。
    async fn run_turn_inner(
        self: Arc<Self>,
        msg: BusMessage,
        cancel: CancellationToken,
        mut event_rx: mpsc::Receiver<Interjection>,
        event_tx: mpsc::Sender<Interjection>,
        persona: Option<Arc<crate::bots::BotPersona>>,
    ) -> Vec<BusMessage> {
        let is_cron = msg.is_cron_task();
        let cli = msg.channel == CHANNEL_CLI;
        tracing::info!(
            "处理消息来自 {}:{} (cron={is_cron}, bot={})",
            msg.channel,
            msg.chat_id,
            persona.as_ref().map(|p| p.name.as_str()).unwrap_or("")
        );

        // 免费网页模型：普通用户会话专用，在 system / history / tools 组装之前分流。
        // 后台轮（cron/heartbeat/workflow）与 bot/群成员内部会话忽略会话 Web 选择。
        if persona.is_none() && !is_cron && msg.source() == rclaw_core::MessageSource::User {
            if let Some(slash) = self.slash.clone() {
                // 路由只读一次：拒绝判定与分流必须基于同一份快照，
                // 两次读取之间切回付费仍可能把 Web 正文送进付费分支（§16.1/§18.1）。
                let route = slash.session_route(&msg.channel, &msg.chat_id);
                // 带 Web 发送票据的消息绝不能因为「当前选择已切回付费」而落到付费分支：
                // 票据存在但路由不是 Web → 拒绝并收口票据。
                if msg.web_send_id().is_some()
                    && !matches!(&route, Ok(crate::slash::SessionRoute::Web { .. }))
                {
                    // 会话绑定的 pending-only 收口：还没领取，不得凭 id 改 claimed
                    // 票（R3 P1-04）。
                    self.reject_pending_web_ticket(&msg);
                    self.reply_web_error(
                        &msg,
                        "发送时的免费模型选择已变化，消息未发送；请确认当前模型后重新发送",
                    )
                    .await;
                    return drain_leftovers(&mut event_rx);
                }
                // §4.2：Paid/Default 提交的消息不能在切到 Web 后被免费厂商接收。
                // Desktop 普通发送由提交闸门冻结标签（web:/paid:）；标签缺失同样
                // 视为「提交身份不可证明」——否则 Default 无标签的消息可借切换升级
                // 到 Web，绕过提交时的入口守卫。
                let frozen_non_web = match msg.route_tag() {
                    Some(tag) => !tag.starts_with("web:"),
                    None => msg.channel == "desktop",
                };
                if frozen_non_web && matches!(&route, Ok(crate::slash::SessionRoute::Web { .. })) {
                    // 这张票若属于本次交接（带 web_send_id），按会话绑定做 pending-only
                    // 收尾，不能只回执把票留在 pending 里反复重投（R15 P0-01）。
                    self.reject_pending_web_ticket(&msg);
                    self.reply_web_error(
                        &msg,
                        "该消息提交时是付费模型，当前已切换到免费模型；消息未发送，请重新发送",
                    )
                    .await;
                    return drain_leftovers(&mut event_rx);
                }
                match route {
                    Ok(crate::slash::SessionRoute::Web {
                        model,
                        effort,
                        search,
                    }) => {
                        // §14.3：工作流命令必须在展开/认领前拒绝（Web 轮不跑工作流）。
                        if matches!(
                            workflow_command_expansion(&msg),
                            WorkflowExpansion::Expanded(_)
                        ) {
                            // 带票消息不会进入 Web 轮：按票据 CAS 收口后再回执。
                            self.reject_pending_web_ticket(&msg);
                            self.reply_web_error(
                                &msg,
                                "工作流命令不能在免费网页模型上运行，请切换到付费模型或去掉 /workflow",
                            )
                            .await;
                            return drain_leftovers(&mut event_rx);
                        }
                        return self
                            .clone()
                            .run_web_turn(msg, model, effort, search, cancel, event_rx)
                            .await;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        // Web 选择非法：明确拒绝，绝不静默回落付费 provider。
                        // 带票消息同样按票据 CAS 收口（不留给 TTL/重启）。
                        self.reject_pending_web_ticket(&msg);
                        self.reply_web_error(&msg, &error).await;
                        return drain_leftovers(&mut event_rx);
                    }
                }
            }
        }

        // Bot Mode：bot turn 就地替换基础提示 / 记忆注入 / provider（会话、技能目录、
        // 文件沙箱共享主布局）。turn_memory 同时供 memory 工具的 task-local 路由使用
        // 已在 run_turn 外壳完成，这里只影响注入侧。
        let turn_memory = persona
            .as_ref()
            .map(|p| p.memory.clone())
            .unwrap_or_else(|| self.memory.clone());
        // 模型选择的优先级：本会话独立覆盖 > bot 固定 provider > 主 provider。
        // 会话覆盖只影响这个 chat，不写 rclaw.toml；bot/主 provider 仍作为默认。
        let base_provider = self
            .slash
            .as_ref()
            .and_then(|slash| slash.session_provider(&msg.channel, &msg.chat_id))
            .or_else(|| persona.as_ref().and_then(|p| p.provider.clone()))
            .unwrap_or_else(|| self.provider.clone());
        // 固定本次 turn 的 provider 快照：模型选择器在 turn 中途切换时，本 turn 的能力判断、
        // 输出预算、工具链与重试继续用同一份配置；下一 turn 才用新模型。
        let turn_provider = base_provider
            .snapshot()
            .unwrap_or_else(|| base_provider.clone());
        // 本 turn 实际使用的冻结 provider 决定提交身份：同名同模型换端点必须区分。
        let turn_route_tag: Option<String> = turn_provider
            .config_snapshot()
            .map(|config| crate::slash::SlashRegistry::paid_route_tag(&config));
        // 付费票据必须与冻结快照一致；端点/模型在提交后变化则拒绝原消息。
        if let Some(tag) = msg.route_tag() {
            if tag.starts_with("paid:") && Some(tag) != turn_route_tag.as_deref() {
                self.reply_web_error(&msg, "提交时的付费模型端点已变化，消息未发送；请重新发送")
                    .await;
                return drain_leftovers(&mut event_rx);
            }
        }
        // 提交时的会话身份（选择版本 + 记录主键）必须仍是当前状态：正常入口与
        // 延期重入都走这里，失配一律不发送（R7）。
        if let Some(expected) = msg.submit_revision() {
            let now = self
                .slash
                .as_ref()
                .map(|slash| slash.session_revision_of(&msg.channel, &msg.chat_id));
            if now != Some(expected) {
                self.reply_web_error(&msg, "提交时的会话模型状态已变化，消息未发送；请重新发送")
                    .await;
                return drain_leftovers(&mut event_rx);
            }
        }
        if let Some(expected) = msg.submit_record() {
            let actual = self
                .session
                .session_row_id(&msg.channel, &msg.chat_id)
                .ok()
                .flatten();
            if actual != Some(expected) {
                self.reply_web_error(&msg, "提交时的会话记录已变化，消息未发送；请重新发送")
                    .await;
                return drain_leftovers(&mut event_rx);
            }
        }

        // 静态 schema 只读；共享循环状态（含动态 Manifest 工具集）由 TurnState 拥有。
        // 工具面口径见 `request_tool_schemas`（桌面版禁能开关从下一 turn 生效）。
        let static_schema = self.request_tool_schemas(persona.as_deref());
        let mut state = TurnState::new(&static_schema);
        // skills 目录扫描每 turn 一次：激活检测与动态上下文共享该缓存。
        let catalog = SkillCatalog::new(&self.layout);

        // 1) system 只使用启动期稳定快照。动态上下文作为末尾非持久化消息注入。
        // Bot Mode：bot 会话使用 bot 专属基础提示（身份 + persona + 协作协议）。
        let system = match &persona {
            Some(p) => (*p.base_prompt).clone(),
            None => (*self.base_system_prompt).clone(),
        };
        // 项目工作目录（docs/projects-directory-design.md v3 §4.4）：路径说明从
        // 同一轮级快照（TURN_WORKSPACE task_local）生成——Project 态在基础提示
        // 之后追加 cwd + 存储根双绝对路径与授权规则（覆盖基础提示里「相对路径
        // 以存储根解析」的 Storage 口径）；Unavailable 态追加不可用说明（工具会
        // 拒绝，模型要能向用户解释）；Storage 态保持原文。
        let system = match rclaw_tools::access::current_turn_workspace() {
            rclaw_tools::access::TurnWorkspace::Project(cwd) => {
                append_workspace_prompt_section(system, &cwd, &self.layout)
            }
            rclaw_tools::access::TurnWorkspace::Unavailable(reason) => {
                append_workspace_unavailable_section(system, reason)
            }
            rclaw_tools::access::TurnWorkspace::Storage => system,
        };
        let mut run = Run::new_with_base(&msg.content, self.opts.max_tool_iter, &self.layout.base);
        run.seed_effect_receipts(self.ledger_seed(&msg.channel, &msg.chat_id));
        let preflight_message = context::inference_tail_message(
            &self.layout,
            &turn_memory,
            self.opts.recent_days,
            &catalog,
            &msg.channel,
            &msg.chat_id,
            is_cron,
            &self.channels,
            self.opts.daemon,
            &run,
        );

        // 2) 加载历史（cron 任务不带历史）。压缩对各会话一律启用：bot 会话的
        // 摘要写进 bot 自己的记忆、用 bot 固定的 provider 生成（ADR-0006，
        // 对齐 Hermes「Bot Chat / 群成员会话即普通会话，同一压缩机制」）。
        let compression = crate::turn::history::CompressionSink {
            memory: turn_memory.clone(),
            provider: turn_provider.clone(),
        };
        // 轮内压缩（ZCode 移植 · Layer 1）复用同一 sink 构造：load 消费上一份，
        // 这份供 ReAct 循环内的 auto / reactive compact 使用。
        let in_turn_sink = crate::turn::history::CompressionSink {
            memory: turn_memory.clone(),
            provider: turn_provider.clone(),
        };
        // 内存视图的来源（完整 / 裁剪后缀）：轮内压缩据此决定头区能否再保护。cron 轮次
        // 没有历史，按完整视图处理（轮内压缩对 cron 本就不启用）。
        let mut view_provenance = ViewProvenance::COMPLETE;
        // 裁剪后缀视图上「被裁掉的前缀取不回来」的 turn 级记忆：置位后本轮不再尝试轮内压缩
        // （见 in_turn::InTurnContext::prefix_unavailable）。
        let prefix_unavailable = std::sync::atomic::AtomicBool::new(false);
        // 装载结果携带的同一读快照水位（R18 P1-04）：轮内压缩据它核对材料
        // 之后有没有本进程外的写入。
        let mut loaded_watermark: Option<rclaw_store::session::SessionWatermark> = None;
        // 装载期本次压缩刚落的 boundary（R20 P1-05）：boundary 行不在消息视图里，
        // 轮内压缩的视图见证必须把它算上。
        let mut loaded_boundary_id: Option<i64> = None;
        // 历史快照同一读快照观察到的会话记录身份：非票面首条 user 行必须绑定
        // 到这份历史所属记录（或确认缺席），不能被加载后的删除重建换绑。
        let mut history_session_identity = HistorySessionIdentity::Unknown;
        // 本轮经事务确认的写入见证（R19 P1-05）：预期水位只按它推进。
        let own_writes = in_turn::OwnWriteWitness::new();
        let mut messages: Vec<Message> = if is_cron {
            Vec::new()
        } else {
            match self
                .history
                .load(
                    &msg,
                    &cancel,
                    &system,
                    &static_schema,
                    Some(&preflight_message),
                    Some(compression),
                )
                .await
            {
                Ok(HistoryLoad::Messages(loaded)) => {
                    view_provenance = loaded.provenance;
                    loaded_watermark = loaded.watermark;
                    loaded_boundary_id = loaded.boundary_id;
                    history_session_identity = loaded.session_identity;
                    loaded.messages
                }
                Ok(HistoryLoad::Cancelled) => {
                    tracing::info!(
                        "turn 在会话压缩阶段被取消 ({}:{})",
                        msg.channel,
                        msg.chat_id
                    );
                    // 交接等待方按「取消」收尾，而不是挂到超时。
                    if let Some(router) = &self.bot_router {
                        router.notify(
                            &msg.channel,
                            &msg.chat_id,
                            msg.handoff_id(),
                            crate::bots::HandoffOutcome::Cancelled,
                        );
                    }
                    return drain_leftovers(&mut event_rx);
                }
                Err(e) => {
                    // 历史加载失败：回复错误，不进入 ReAct。交接等待方按失败收尾
                    // （Agent 消息的 turn 也会走到这里），而不是挂到超时。
                    let body = format!("加载会话历史失败: {e}");
                    // 这是本轮的终局回复：与成功 / 失败终局同样上报观察者。
                    self.observe_terminal(&msg, &body);
                    let _ = self.outbound_tx.send(final_reply_msg(&msg, body)).await;
                    if let Some(router) = &self.bot_router {
                        router.notify(
                            &msg.channel,
                            &msg.chat_id,
                            msg.handoff_id(),
                            crate::bots::HandoffOutcome::Failed(format!("加载会话历史失败: {e}")),
                        );
                    }
                    return drain_leftovers(&mut event_rx);
                }
            }
        };

        // 3) 当前 user 消息：先持久化（cron 不持久化），再追加进本轮内存 messages。
        //    user 落盘失败必须中止本轮：否则后续 assistant / tool 记录仍可能被保存，
        //    历史会变成「只有回答没有问题」。
        // 持久化原文（历史 / UI 显示用户真正输入的 `/workflow ...`）；本轮请求用
        // model_content（展开后的 prompt）。后续轮次加载历史时由 HistoryLoader 再次展开。
        let mut persisted_msg = Message::plain(Role::User, msg.display_content().to_string());
        persisted_msg
            .content
            .extend(msg.attachment_refs().iter().cloned());
        let mut user_msg = Message::plain(Role::User, msg.model_content().to_string());
        user_msg
            .content
            .extend(msg.attachment_refs().iter().cloned());
        // 工作流通知先认领（CAS）再落库：outbox 对 60s 未确认的 scheduled 会重发，同一条通知
        // 可能两次进到这里；认领失败的是重发副本，整条丢弃，模型不会收到两遍「run 已完成」。
        if let Some(notification_id) = msg.workflow_notification_id() {
            if let Some(service) = crate::agent_tools::global_workflow_service() {
                if !service.mark_notification_consumed(notification_id) {
                    tracing::info!(notification_id, "工作流通知已被消费过，丢弃重发副本");
                    return drain_leftovers(&mut event_rx);
                }
            }
        }
        let mut committed_record: Option<i64> = None;
        // 非票面兜底分支是否由「确认缺席」构建（空历史快照/查找确认无会话）：失败
        // 重试必须继续要求缺席，不能变成接受任意当前记录的无条件载荷。
        let mut verified_absent = false;
        // 失败重试的前驱消息必须在首次写入尝试前捕获；不能等失败后再查询，
        // 否则期间新追加的消息会被当作基线，重试时把旧消息插到新内容之后。
        let user_tail_before_append = self
            .session
            .session_tail_message_id(&msg.channel, &msg.chat_id)
            .unwrap_or(0);
        // 未保存重试登记的清空代次：失败后写入 pending_commit 时在同一事务复核，
        // 会话清空/删除发生在「写入失败 → 登记重试」之间时直接丢弃，不在清理后复活。
        let pending_clear_epoch = self
            .session
            .web_commit_epoch(&msg.channel, &msg.chat_id)
            .unwrap_or(-1);
        let pending_clear_generation = self.session.pending_clear_generation().unwrap_or(-1);
        // 票面修订号（闸门内已证与当前一致）：活动见证用它，而不是事后另读（R19-02）。
        let mut verified_revision: Option<u64> = None;
        if !is_cron {
            // R19-02：票面带选择版本时，revision 复核、首条 user 行写入与活动见证
            // 必须在同一把会话变更闸门内完成。否则历史加载期间的同路由切档或
            // 「切走再切回」会把旧路由与新 revision 拼成插队见证。
            // 闸门内只有同步 DB 调用（无 await），且闸门作用域限制在下面这个块里
            // （std 锁不能跨 await 持有）。
            let user_meta = (msg.source() == MessageSource::User
                && msg.workflow_notification_id().is_none())
            .then(rclaw_store::web_store::MessageMeta::user_chat);
            // 带提交身份的发送：把「会话记录未变」的检查与用户行写入放进同一事务，
            // 检查与 append 之间不再有窗口（R7）。没有身份的轮（cron/通知）保持原样。
            let submitted_record = msg.submit_record();
            let require_absent = msg.submit_record_absent();
            let mut append_outcome: Option<(Result<i64, rclaw_store::StoreError>, Option<i64>)> =
                None;
            let mut gate_failure: Option<(bool, String)> = None;
            {
                let submission_gate = match (msg.submit_revision(), self.slash.as_ref()) {
                    (Some(_), Some(slash)) => match slash.session_mutation_guard() {
                        Ok(guard) => Some(guard),
                        Err(error) => {
                            gate_failure = Some((
                                false,
                                format!("会话状态暂时不可用，消息未发送；请稍后重试（{error}）"),
                            ));
                            None
                        }
                    },
                    _ => None,
                };
                if gate_failure.is_none() {
                    if let Some(expected) = msg.submit_revision() {
                        let now = self
                            .slash
                            .as_ref()
                            .map(|slash| slash.session_revision_of(&msg.channel, &msg.chat_id));
                        if now != Some(expected) {
                            gate_failure = Some((
                                true,
                                "提交时的会话模型状态已变化，消息未发送；请重新发送".to_string(),
                            ));
                        } else {
                            verified_revision = Some(expected);
                        }
                    }
                }
                if gate_failure.is_none() {
                    // 有身份（显式记录、或「首条必须无记录」）时，检查与写入同事务（R7）。
                    // 事务返回本次实际写入的 (会话行主键, 消息行主键)（R18-08）：活动见证
                    // 用返回的会话行，不再事后另读（另读可能看到并发重建后的新行）。
                    let committed: Option<Result<(i64, i64), rclaw_store::StoreError>> =
                        if submitted_record.is_some() || require_absent {
                            Some(
                                self.session
                                    .append_if_session_record(
                                        &msg.channel,
                                        &msg.chat_id,
                                        &persisted_msg,
                                        user_meta.as_ref(),
                                        submitted_record,
                                        require_absent,
                                    )
                                    .and_then(|appended| {
                                        appended.ok_or_else(|| {
                                            rclaw_store::StoreError::Other(
                                                "提交时的会话记录已变化，消息未保存".to_string(),
                                            )
                                        })
                                    }),
                            )
                        } else {
                            None
                        };
                    append_outcome = Some(match committed {
                        Some(result) => match result {
                            Ok((sid, id)) => (Ok(id), Some(sid)),
                            Err(error) => (Err(error), None),
                        },
                        None => {
                            // 兜底路径：按历史装载同一读快照观察到的记录身份写成（或
                            // 确认缺席时条件创建），不能使用加载后另查的当前记录。
                            match history_session_identity {
                                HistorySessionIdentity::Known(record_id) => {
                                    let appended = self
                                        .session
                                        .append_conditioned_with_meta_model(
                                            &msg.channel,
                                            &msg.chat_id,
                                            record_id,
                                            &persisted_msg,
                                            user_meta.as_ref().map(|_| "user_chat"),
                                            None,
                                        )
                                        .map_err(|e| {
                                            tracing::warn!("用户消息条件写入失败: {e}");
                                            e
                                        });
                                    (appended, Some(record_id))
                                }
                                HistorySessionIdentity::Absent => {
                                    verified_absent = true;
                                    let meta_kind = user_meta.as_ref().map(|_| "user_chat");
                                    match self.session.append_if_session_record(
                                        &msg.channel,
                                        &msg.chat_id,
                                        &persisted_msg,
                                        user_meta.as_ref(),
                                        None,
                                        true,
                                    ) {
                                        Ok(Some((sid, id))) => (Ok(id), Some(sid)),
                                        Ok(None) => (
                                            Err(rclaw_store::StoreError::Other(
                                                "会话记录已变化（历史快照后出现新会话），用户消息未写入"
                                                    .to_string(),
                                            )),
                                            None,
                                        ),
                                        Err(error) => {
                                            let _ = meta_kind;
                                            (Err(error), None)
                                        }
                                    }
                                }
                                HistorySessionIdentity::Unknown => {
                                    match self.session.session_row_id(&msg.channel, &msg.chat_id) {
                                        Err(error) => {
                                            tracing::warn!(
                                                "读取会话记录失败，用户消息不写入: {error}"
                                            );
                                            (Err(error), None)
                                        }
                                        Ok(Some(record_id)) => {
                                            let appended = self
                                                .session
                                                .append_conditioned_with_meta_model(
                                                    &msg.channel,
                                                    &msg.chat_id,
                                                    record_id,
                                                    &persisted_msg,
                                                    user_meta.as_ref().map(|_| "user_chat"),
                                                    None,
                                                )
                                                .map_err(|e| {
                                                    tracing::warn!("用户消息条件写入失败: {e}");
                                                    e
                                                });
                                            (appended, Some(record_id))
                                        }
                                        Ok(None) => {
                                            verified_absent = true;
                                            match self.session.append_if_session_record(
                                                &msg.channel,
                                                &msg.chat_id,
                                                &persisted_msg,
                                                user_meta.as_ref(),
                                                None,
                                                true,
                                            ) {
                                                Ok(Some((sid, id))) => (Ok(id), Some(sid)),
                                                Ok(None) => (
                                                    Err(rclaw_store::StoreError::Other(
                                                        "会话记录已变化（首写期间出现新会话），用户消息未写入"
                                                            .to_string(),
                                                    )),
                                                    None,
                                                ),
                                                Err(error) => (Err(error), None),
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
                // 闸门在此块结束时释放（后续错误回执/通知有 await）。
                drop(submission_gate);
            }
            if let Some((web_reply, body)) = gate_failure {
                if web_reply {
                    self.reply_web_error(&msg, &body).await;
                } else {
                    self.observe_terminal(&msg, &body);
                    let _ = self
                        .outbound_tx
                        .send(final_reply_msg(&msg, body.clone()))
                        .await;
                    if let Some(router) = &self.bot_router {
                        router.notify(
                            &msg.channel,
                            &msg.chat_id,
                            msg.handoff_id(),
                            crate::bots::HandoffOutcome::Failed(body),
                        );
                    }
                }
                return drain_leftovers(&mut event_rx);
            }
            let Some((appended, inner_committed_record)) = append_outcome else {
                tracing::error!("首条用户行写入结果缺失（内部错误），本轮不发送");
                return drain_leftovers(&mut event_rx);
            };
            committed_record = inner_committed_record;
            // ask_user 代次绑定（R11-P2-01）：占位会话首条消息在派发时没有行身份，
            // 准入事务返回的会话行主键此刻才确定——回填轮内作用域，之后本轮注册的
            // 提问都绑定该行（中途同键换代也不会漂移到新行）。
            crate::agent_tools::ask_user::bind_turn_record_id(committed_record);

            match appended {
                Ok(id) => {
                    user_msg.id = id;
                    own_writes.record(id);
                }
                Err(e) => {
                    tracing::error!("user 消息持久化失败，中止本轮以避免历史残缺: {e}");
                    // 开头已认领的工作流通知退回 pending：这一轮没能把它交到模型手里。
                    if let Some(notification_id) = msg.workflow_notification_id() {
                        if let Some(service) = crate::agent_tools::global_workflow_service() {
                            service.release_notification(notification_id, &e.to_string());
                        }
                    }
                    // 记录已变化/被替换的失败是确定性陈旧提交：不登记「未保存」重试
                    // （重试永远不可能合法写回，只会留下误导性的恢复入口）。
                    let record_changed = e.to_string().contains("会话记录已变化")
                        || e.to_string().contains("缺少会话记录")
                        || e.to_string().contains("提交时的会话记录已变化");
                    // 「未保存」提示：保存原消息供幂等重试写入（日志只记身份/数量/原因，
                    // 不记录正文）。缺少已验证记录身份或确认缺席条件的载荷拒绝登记。
                    let retry_record = submitted_record.or(committed_record);
                    let retry_require_absent = require_absent || verified_absent;
                    let retry_key =
                        if record_changed || (retry_record.is_none() && !retry_require_absent) {
                            None
                        } else {
                            save_pending_unsaved(
                                &self.session,
                                &msg.channel,
                                &msg.chat_id,
                                retry_record,
                                retry_require_absent,
                                "user",
                                &persisted_msg,
                                "user_append_failed",
                                msg.client_ref(),
                                user_meta.as_ref().map(|_| "user_chat"),
                                None,
                                user_tail_before_append,
                                pending_clear_epoch,
                                pending_clear_generation,
                                &[],
                            )
                        };
                    tracing::warn!(
                        session_record = ?committed_record,
                        first_id = user_msg.id,
                        last_id = user_msg.id,
                        count = 1usize,
                        reason = "user_append_failed",
                        has_retry_key = retry_key.is_some(),
                        "消息落库失败（正文不记录）: {e}"
                    );
                    // 详细错误（与「加载会话历史失败」同风格）：含 StoreError 的 IO/超限/路径原因。
                    let body = format!("保存消息失败: {e}");
                    // 本轮的终局回复：上报观察者。
                    self.observe_terminal(&msg, &body);
                    let reply = final_reply_msg(&msg, body).with_persist_failure(retry_key, "user");
                    let _ = self.outbound_tx.send(reply).await;
                    if let Some(router) = &self.bot_router {
                        router.notify(
                            &msg.channel,
                            &msg.chat_id,
                            msg.handoff_id(),
                            crate::bots::HandoffOutcome::Failed(format!("保存消息失败: {e}")),
                        );
                    }
                    return drain_leftovers(&mut event_rx);
                }
            }
        }
        messages.push(user_msg);
        // 插队复核的冻结身份：本轮活动 provider 标签 + 会话选择版本 + 会话记录。
        // 必须在首条用户行**写入之后**建立（R16 R7 P0）；记录用**首条写入事务
        // 返回的主键**（R18-08）——另读可能看到并发重建后的新行。非 conditional
        // 路径（无提交身份）仍按当前行取。
        // 会话目标自动推进（docs/goal-stage-continuation.md）：本轮所属会话行身份与
        // 逐轮捕获的目标快照。阶段审计只在候选通过完成闸门、可能结束时跑一次。
        let turn_record_id = committed_record.or_else(|| {
            self.session
                .session_row_id(&msg.channel, &msg.chat_id)
                .ok()
                .flatten()
        });
        let interject_witness = self.slash.as_ref().map(|slash| InterjectWitness {
            slash,
            channel: &msg.channel,
            chat_id: &msg.chat_id,
            // 票面轮用闸门内已证的修订号；无票面轮按当前值（插队复核仍会在闸门内再读）。
            revision: verified_revision
                .unwrap_or_else(|| slash.session_revision_of(&msg.channel, &msg.chat_id)),
            record: turn_record_id,
        });

        // 跨设备续聊说明（docs/multi-device-sync.md §7.8）：会话里有产生于其他设备的消息时，
        // 每次推理的尾部消息里带一段说明，不落库。每个 turn 查一次就够——turn 运行期间
        // 多端同步不会往这个会话里合入消息。
        //
        // 这个进程从没见过同步表（没开过多端同步）时什么都不做，连库锁都不碰。见过的话
        // 要查几次库，放到阻塞线程上，不占着跑 turn 的线程。
        let cross_device_note = if is_cron || !rclaw_store::sync_db::sync_tables_seen() {
            None
        } else {
            let store = self.session.clone();
            let (channel, chat_id) = (msg.channel.clone(), msg.chat_id.clone());
            let origins =
                tokio::task::spawn_blocking(move || store.remote_origins(&channel, &chat_id)).await;
            match origins {
                Ok(Ok(origins)) => context::cross_device_note(&origins),
                Ok(Err(e)) => {
                    tracing::warn!("读取会话的来源设备失败，本轮不带跨设备说明: {e}");
                    None
                }
                Err(e) => {
                    tracing::warn!("读取会话来源设备的任务没跑完，本轮不带跨设备说明: {e}");
                    None
                }
            }
        };

        // ---- 轮内上下文管理（ZCode 移植 · Layer 1）----
        // turn_start = 本轮 user 消息的下标（刚 push 的那条）：[..turn_start] 是加载期历史
        // （与 store 视图一致），[turn_start..] 是本轮区——本轮 user 消息 + 本轮追加（含
        // skill_context / 媒体附件这类不落盘、id 为 0 的临时上下文）。轮内压缩只动头区，
        // 尾区整段原样保留：本轮任务原文不进摘要素材，也不会被摘要 merge 进去
        // （`apply_summary_to_compressed_history` 只会 merge 头区尾窗的首条 user）。
        let mut turn_start = messages.len() - 1;
        // 轮内压缩共享的会话键（msg 的确定性派生，turn 生命周期内不变）。
        let turn_key = TurnKey::from_msg(&msg);

        // ---- ReAct 循环状态 ----
        // 共享状态袋（动态工具集、包级 skill 表、公告去重、媒体三件套、scope 标志、
        // skill_manage 粘性标志）全部归 TurnState；此处只留循环私有控制变量与轮次结果。
        let mut had_tool_iter = false;
        let mut react_iters = 0u32;
        let mut goal_snapshot_for_request: Option<GoalSnapshot> = None;
        let mut route_revision_for_request: Option<u64> = None;
        let mut goal_progress = GoalTurnProgress::default();
        let mut goal_met_snapshot: Option<GoalSnapshot> = None;
        let mut goal_met_summary: Option<String> = None;
        let mut final_text: Option<String> = None;
        let mut final_reasoning: Option<String> = None;
        // 会话在审计/落库期间被删除重建：丢弃旧候选交付（不得写进新会话）。
        let mut stale_session_discard = false;
        // 本轮有效用户意图（初始消息 + 各安全点插队）：暂停判断、目标相关性与审计都用它。
        let mut effective_user_content = msg.content.clone();
        // 最后一次推理迭代收到新用户输入：输入延后到下一轮，旧候选/审计不得交付。
        let mut deferred_takeover = false;
        // 最近一条用户指令（初始消息或最新插队）：暂停/确认等按最新指令判断。
        let mut latest_user_instruction = msg.content.clone();
        // 已批准继续后的冻结见证（目标快照 + 路由 revision + 会话记录），跨压缩/重试复核。
        let mut continuation_witness: Option<(GoalSnapshot, Option<u64>, Option<i64>)> = None;
        let mut completed_successfully = false;
        // 是否因 /cancel 而中止（决定走「取消清理」还是「正常收尾」）。
        let mut cancelled = false;
        // LLM 调用最终失败时携带的详细错误文案（重试耗尽 / 流式中途异常终止）。
        // None 表示没有 LLM 错误（成功，或成功但返回空文本）。
        let mut llm_error: Option<String> = None;
        // 方案 B：完成闸门拒绝耗尽后「警告 + 候选回复」一并投递的轮。投递走成功
        // 分支（内容要出去），记账按失败（completed_successfully 在收尾处降级）。
        let mut warned_delivery = false;
        // 闸门接受的交付正文末尾附带了运行时披露块（仍有未确认完成的工具调用）。
        // 只影响 cron 状态符：披露块明写「核实前不要描述为已完成」，不能再打 ✅；记账与
        // 目标审计仍按 Supported（内容已受支持地交付，未确认项已向用户公开）。
        let mut disclosed_delivery = false;
        // B1：工具执行期间被 /cancel 打断时，记录尚未持久化的 assistant(tool_calls)
        // （连同其迭代号，清理阶段上报面板结束事件要用），清理阶段连同 aborted 占位
        // 结果一起落盘（ADR-0004），让模型下轮知道上次干到哪、哪些调用没有结果。
        let mut interrupted_chain: Option<(u32, Message)> = None;
        // Layer 5：当前工具迭代的 rewind 分组 id（本迭代 write/edit/delete 的 checkpoint
        // 以它归属；取消清理阶段也用它落盘未 flush 的 checkpoint）。
        let mut checkpoint_group_id: i64 = 0;
        // 非用户插队消息不能注入当前 LLM；保留原始 BusMessage，turn 结束后重路由。
        let mut deferred_messages: Vec<BusMessage> = Vec::new();

        // 全局信号量：限制可同时执行的顶层 turn。等待槽位期间也可被 /cancel 中断。
        // _permit 借用 self.execution_limit 并持有到函数末尾（释放执行槽位）；
        // 其余对 self 各字段的访问都是共享借用，互不冲突。
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled = true;
                tracing::info!("turn 在等待执行槽位时被取消 ({}:{})", msg.channel, msg.chat_id);
                None
            }
            p = self.execution_limit.acquire() => Some(p.expect("execution_limit semaphore 不会关闭")),
        };

        let turn_started_ms = chrono::Utc::now().timestamp_millis();
        // 延迟到本轮第一次真正执行工具前才拍输出目录快照：普通无工具对话零成本。
        let mut output_snapshot_before: Option<HashMap<String, (i64, i64)>> = None;
        if !cancelled {
            // turn 开始：重置工具的 per-turn 状态（如 memory 工具的同 turn 失败熔断计数，
            // 避免计数跨 turn 累积）。
            self.tools.reset_turn_state();
            'react: for iter in 0..self.opts.max_tool_iter {
                react_iters = react_iters.saturating_add(1);
                run.begin_iteration(iter + 1);
                // 安全点 A：迭代顶部——处理「上一轮工具执行期间」到达的补充。
                // 此时 session tail 处于已闭合位置（[当前 user] 或 […完整 tool chain]），
                // 把补充作为独立 user 消息追加是协议安全的。
                if !is_cron {
                    let drained = drain_append_interjections(
                        &self.session,
                        &mut messages,
                        &mut event_rx,
                        &mut deferred_messages,
                        turn_route_tag.as_deref(),
                        interject_witness.as_ref(),
                        true,
                        continuation_witness.is_some(),
                    )
                    .await;
                    if drained.deferred_user_takeover {
                        // 真实用户补充/目标替换出现落库失败或延期：已成功落库的前序
                        // 保留在会话历史里，但本轮必须先停下（不能带着前序继续执行
                        // 而绕过随后延后的撤销/替换指令），由路由层按序处理延后消息。
                        state.validated_media_markers.clear();
                        deferred_takeover = true;
                        final_text = None;
                        break 'react;
                    }
                    let interjections = drained.appended;
                    if !interjections.is_empty() {
                        // 补充并入 turn 目标：完成闸门对「目标点名的动作必须本 turn
                        // 回执证明」的约束要覆盖 turn 中新到达的请求。
                        run.extend_goal(&interjections);
                        absorb_effective_intent(&mut effective_user_content, &interjections);
                        latest_user_instruction = interjections.join("\n");
                        if let Some(snapshot) = goal_snapshot_for_request.as_ref() {
                            self.sync_goal_confirmation(
                                snapshot,
                                &msg.channel,
                                &msg.chat_id,
                                &latest_user_instruction,
                            );
                        }
                        if user_message_pauses_goal(&latest_user_instruction) {
                            if let Some(snapshot) = Self::goal_snapshot_at(
                                &self.session.journal(),
                                &msg.channel,
                                &msg.chat_id,
                            ) {
                                goal_progress.bind(&snapshot, turn_record_id);
                                goal_progress.pause_reason =
                                    Some("用户要求暂停自动推进".to_string());
                                state.validated_media_markers.clear();
                                let note = compose_goal_pause_note(
                                    &goal_progress,
                                    None,
                                    "已按你的要求暂停自动推进；目标保留，回复继续即可接着推进。",
                                );
                                final_text = Some(goal_append_stage_bodies(
                                    &note,
                                    &goal_progress.stage_bodies,
                                ));
                                break 'react;
                            }
                        }
                        if !state.validated_media_markers.is_empty() {
                            // marker 只是待随最终回复交给 channel 的发送意图，发布脚本成功并不
                            // 等于已经发送。用户在此期间可能取消、改名或改变交付范围，因此旧
                            // marker 必须失效。保留 seen 集合，避免 AgentStatus/AgentWait 重放
                            // 已完成快照时把旧 marker 复活；真实重发由发布器生成新 delivery id。
                            state.validated_media_markers.clear();
                            tracing::info!("收到发布后的用户补充，已废弃尚未出站的旧媒体 marker");
                        }
                    }
                    if cancel.is_cancelled() {
                        cancelled = true;
                        break 'react;
                    }
                }

                // 轮内 auto compact（ZCode 移植 · Layer 1b）：每次迭代检查一次预算。
                // 请求超阈值时就地摘要头区（[..turn_start]）并追加 compaction boundary；
                // 本轮尾区（本轮 user 消息起）永远原样保留，原始任务消息不进摘要；头区里
                // 上一轮的 user / assistant 由尾窗锚点留在尾窗。估算 / 防抖 / 失败冷却与
                // load 期同一套状态。
                if !is_cron && in_turn::in_turn_compression_allowed(&self.opts) {
                    let schemas_now: Vec<ToolSchema> = static_schema
                        .iter()
                        .chain(state.dynamic.active_schemas().iter())
                        .cloned()
                        .collect();
                    let view_last_id = messages
                        .iter()
                        .rev()
                        .find(|m| m.id > 0)
                        .map(|m| m.id)
                        .unwrap_or(0);
                    let ctx = self.in_turn_ctx(
                        &turn_key,
                        &msg,
                        &cancel,
                        &system,
                        &schemas_now,
                        &in_turn_sink,
                        &view_provenance,
                        &prefix_unavailable,
                        loaded_watermark,
                        loaded_boundary_id,
                        view_last_id,
                        &own_writes,
                    );
                    in_turn::maybe_auto_compress(&ctx, &mut messages, &mut turn_start).await;
                }

                if let Some((bound_snapshot, bound_route, bound_record)) =
                    continuation_witness.as_ref()
                {
                    let now_snapshot =
                        Self::goal_snapshot_at(&self.session.journal(), &msg.channel, &msg.chat_id);
                    let now_route = self
                        .slash
                        .as_ref()
                        .map(|slash| slash.session_revision_of(&msg.channel, &msg.chat_id));
                    let now_record = self
                        .session
                        .session_row_id(&msg.channel, &msg.chat_id)
                        .ok()
                        .flatten();
                    if now_snapshot.as_ref() != Some(bound_snapshot)
                        || now_route != *bound_route
                        || now_record != *bound_record
                    {
                        tracing::info!("继续推进期间目标/路由/会话变化，停止旧目标自动推进");
                        final_text = Some(goal_append_stage_bodies(
                            "（目标或会话设置已变化，已停止自动推进。）",
                            &goal_progress.stage_bodies,
                        ));
                        break 'react;
                    }
                }

                // 「working」状态：非 CLI / 非 system / 非 weixin / 非 cron，且仅首轮下发一次。
                if !is_cron
                    && self.opts.send_working_status
                    && should_emit_working_status(&msg.channel, &self.channels)
                    && iter == 0
                {
                    let _ = self.outbound_tx.try_send(
                        BusMessage::new(
                            msg.channel.clone(),
                            msg.chat_id.clone(),
                            "🟢 Agent工作中...".to_string(),
                        )
                        .with_intermediate(),
                    );
                }

                let stream_enabled = self.opts.stream_enabled;

                // LLM 调用（cancel-aware + 失败重试 / 指数退避）：
                // 连接失败 / 超时 / 错误响应（含 429、5xx）时最多重试 `llm_max_retries` 次，
                // 退避从 `llm_retry_base_delay` 起、每轮 ×2、上限 `llm_retry_max_delay`；
                // 调用期与退避期都受 /cancel 中断，且整体受 `llm_retry_budget` 硬截止——
                // 端点挂起时每次尝试要满等 request_timeout（默认 300s）才超时，没有总
                // 预算时最坏可拖 58 分钟（真机子代理卡 25 分钟的同款根因）。
                //
                // 流式安全：SSE 文本片段只由 provider 组装，不在完成验证前展示；失败尝试不会
                // 留下用户可见的文本 partial，因此 retryable 错误可以从全新请求安全重试。
                // 但推理增量（on_reasoning）是逐片实时出站的直播视图，被截止/失败的尝试
                // 可能在思考块留下残影——后续成功尝试的轮末整段权威快照会覆盖；预算耗尽
                // 走失败终局时只出站错误文案，残影保留（已接受的取舍），不依赖「无残留」假设。
                let max_retries = self.opts.llm_max_retries;
                let retry_base_delay = self.opts.llm_retry_base_delay;
                let retry_max_delay = self.opts.llm_retry_max_delay;
                // 重试硬截止（按每迭代重置）与实际请求计数：reactive compact 的原地重试
                // 不消耗 attempt 预算、也不重置截止时间，报「已尝试 k 次」须用它单独计数。
                let retry_started = tokio::time::Instant::now();
                let retry_deadline = retry_started + self.opts.llm_retry_budget;
                // 计「已发出」的请求：在请求 future 首次被轮询、真正调用 provider 前递增
                // （future 内要改外层计数，用原子计数器）。被预算截断的在途请求也算一次
                // 尝试；deadline 已就绪、future 从未被轮询时不计（不虚计）。
                let request_counter = Arc::new(std::sync::atomic::AtomicU32::new(0));
                let mut outcome_opt: Option<rclaw_core::ChatOutcome> = None;
                // 每迭代一次的 reactive compact 预算：超限压缩后若本迭代再次超限，
                // 不再重复压缩（由普通错误路径收尾），避免「压缩-超限」循环。
                let mut reactive_done = false;
                // 手动计数而非 `for attempt in 0..=max_retries`：reactive compact 后的原地
                // 重试不消耗重试预算（它不是「同样的请求再试一次」），否则 max_retries=0
                // 时压缩成功却因循环耗尽而既无结果也无错误文案地结束本轮。
                let mut attempt: u32 = 0;
                'retry: loop {
                    if cancel.is_cancelled() {
                        cancelled = true;
                        break 'retry;
                    }
                    // 继续推进的冻结见证必须在每次重试/压缩后、重新取目标快照前复核：
                    // 防止压缩窗口内目标被清除/替换或路由切换后仍用新快照继续旧续轮。
                    if let Some((bound_snapshot, bound_route, bound_record)) =
                        continuation_witness.as_ref()
                    {
                        let now_snapshot = Self::goal_snapshot_at(
                            &self.session.journal(),
                            &msg.channel,
                            &msg.chat_id,
                        );
                        let now_route = self
                            .slash
                            .as_ref()
                            .map(|slash| slash.session_revision_of(&msg.channel, &msg.chat_id));
                        let now_record = self
                            .session
                            .session_row_id(&msg.channel, &msg.chat_id)
                            .ok()
                            .flatten();
                        if now_snapshot.as_ref() != Some(bound_snapshot)
                            || now_route != *bound_route
                            || now_record != *bound_record
                        {
                            tracing::info!("继续推进期间目标/路由/会话变化，停止旧目标自动推进");
                            final_text = Some(goal_append_stage_bodies(
                                "（目标或会话设置已变化，已停止自动推进。）",
                                &goal_progress.stage_bodies,
                            ));
                            break 'react;
                        }
                    }

                    // SSE 片段在完成验证前不得展示给用户，否则一个随后被 result/process gate
                    // 拒绝的“外部动作已完成”声明已经泄露。provider 仍走 streaming 协议并组装
                    // 完整 outcome；通过门禁后统一展示最终文本。
                    let on_text: rclaw_llm::OnText = Arc::new(move |_text: &str| {});
                    // 推理增量流式出站（桌面「💭 思考过程」实时展示）：每片以「💭\n」前缀
                    // 单独推送，前端追加进当前思考块；轮末 emit_napcat_intermediate_if_safe
                    // 的整段 reasoning（过安全检查后）以同格式覆盖，作为权威快照。流式增量
                    // 是实时直播视图——单分片无法做整段安全检查，这是有意的取舍。
                    // 许可按能力位 reasoning_stream 判定：仅桌面声明 true；QQ/微信等通道
                    // 保持原有「按轮整段、过安全检查后转发」的方式，不逐分片出站。
                    let stream_reasoning = !is_cron
                        && self
                            .channels
                            .caps(&msg.channel)
                            .is_some_and(|caps| caps.reasoning_stream);
                    let on_reasoning: rclaw_llm::OnReasoning = {
                        let outbound_tx = self.outbound_tx.clone();
                        let msg = msg.clone();
                        Arc::new(move |delta: &str| {
                            if !stream_reasoning || delta.is_empty() {
                                return;
                            }
                            let _ = outbound_tx.try_send(
                                BusMessage::new(
                                    msg.channel.clone(),
                                    msg.chat_id.clone(),
                                    format!("💭\n{delta}"),
                                )
                                .with_intermediate(),
                            );
                        })
                    };
                    // 每个 retry attempt 都刷新动态上下文与 AgentStatus；上一次错误会出现在
                    // 下一次推理的末尾状态中，时间 / memory / environment 也不会复用旧快照。
                    // 轮内 microcompact（ZCode 移植 · Layer 1a）：请求视图本地剪枝——
                    // 旧媒体剥离、旧 tool result 摘要化、大 tool_use input 裁剪，保护窗口
                    // 内的最近消息原样保留。只改请求视图，不动内存/磁盘（下一轮 load 仍
                    // 能取回完整内容），长 turn 不再把巨大的工具输出一路带进每次请求。
                    // 会话压缩整体关闭时（load 期只做硬裁剪）视图也不剪枝，与选项文档一致。
                    let mut request_messages = if in_turn::in_turn_compression_allowed(&self.opts) {
                        in_turn::microcompact_view(&messages, &self.opts)
                    } else {
                        messages.clone()
                    };
                    let mut tail_message = context::inference_tail_message(
                        &self.layout,
                        &turn_memory,
                        self.opts.recent_days,
                        &catalog,
                        &msg.channel,
                        &msg.chat_id,
                        is_cron,
                        &self.channels,
                        self.opts.daemon,
                        &run,
                    );
                    // M1：团队邮箱有未读的后台子 Agent 完成通知时，把「存在性」提示注入
                    // 本次推理尾部（非持久化、不唤醒）——父在下一个自然迭代即可看到结果
                    // 已就绪并自行决定何时用 TaskList 查看，不再「干等 or 漏看」二选一。
                    // 会话目标提醒（ZCode /goal reminder 同源）+ 本轮请求的目标快照
                    // （原值 + 本地代次）：审计返回后与提交时都用这份快照比对现库。
                    goal_snapshot_for_request =
                        Self::goal_snapshot_at(&self.session.journal(), &msg.channel, &msg.chat_id);
                    if let Some(snapshot) = goal_snapshot_for_request.as_ref() {
                        goal_progress.bind(snapshot, turn_record_id);
                        if !is_cron && msg.source() == MessageSource::User {
                            self.sync_goal_confirmation(
                                snapshot,
                                &msg.channel,
                                &msg.chat_id,
                                &latest_user_instruction,
                            );
                        }
                    }
                    route_revision_for_request = self
                        .slash
                        .as_ref()
                        .map(|slash| slash.session_revision_of(&msg.channel, &msg.chat_id));
                    let goal_relevant_request =
                        goal_snapshot_for_request.as_ref().is_some_and(|snapshot| {
                            goal_message_relevant(snapshot, &latest_user_instruction)
                        });
                    if goal_relevant_request {
                        if let Some(block) = Self::goal_reminder_block(
                            goal_snapshot_for_request.as_ref(),
                            Some(&goal_progress),
                            self.opts.goal_audit_enabled,
                        ) {
                            tail_message.content.push(ContentBlock::text(block));
                        }
                    }
                    if let Some(note) = &cross_device_note {
                        tail_message.content.push(ContentBlock::text(note.clone()));
                    }
                    let team_inbox_unread =
                        crate::agent_tools::read_team_inbox_unread(&self.session.journal());
                    if team_inbox_unread > 0 {
                        tail_message.content.push(ContentBlock::text(format!(
                            "\n[System hint] 团队邮箱有 {team_inbox_unread} 条未读的后台子 Agent \
                             完成通知；请在合适的工具调用间隙用 TaskList 查看（不要中断当前工作）。\
                             若本 turn 收尾时仍有未读，系统会发送合批唤醒消息驱动收集轮次；\
                             提前用 TaskList 消费可免除该额外轮次。"
                        )));
                    }
                    request_messages.push(tail_message);
                    let req = ChatRequest {
                        system: Some(system.clone()),
                        messages: request_messages,
                        tools: static_schema
                            .iter()
                            .chain(state.dynamic.active_schemas().iter())
                            .cloned()
                            .collect(),
                        max_tokens: turn_provider.max_tokens(),
                        stream: stream_enabled,
                    };
                    // 克隆 provider Arc 进异步块，避免把整个 self move 进去（后续还要用 self）。
                    // Bot Mode：bot 固定了 provider 时这里就是 bot 的 provider。
                    let provider = turn_provider.clone();

                    let res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            cancelled = true;
                            break 'retry;
                        }
                        _ = tokio::time::sleep_until(retry_deadline) => {
                            let issued = request_counter.load(std::sync::atomic::Ordering::Relaxed);
                            tracing::warn!(
                                issued_requests = issued,
                                budget = ?self.opts.llm_retry_budget,
                                "LLM 调用重试总预算耗尽：在途请求已截断，放弃本轮"
                            );
                            llm_error = Some(format!(
                                "LLM 调用重试总预算（{:?}）耗尽：已尝试 {issued} 次调用、超过预算仍无成功响应",
                                self.opts.llm_retry_budget
                            ));
                            break 'retry;
                        }
                        r = {
                            let issued = request_counter.clone();
                            async move {
                                issued.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if stream_enabled {
                                    provider
                                        .chat_stream_reasoning(req, on_text, on_reasoning)
                                        .await
                                } else {
                                    provider.chat(req).await
                                }
                            }
                        } => r,
                    };

                    match res {
                        Ok(oc) => {
                            // A1 usage 锚定：每次成功调用都刷新真实用量锚点（后到覆盖）。
                            // 下一轮历史加载用「锚点真实值 + 增量启发式」代替纯启发式，
                            // 避免估算漂移导致自动压缩触发时机失准。
                            if let Some(usage) = &oc.usage {
                                self.history.record_usage_anchor(
                                    &TurnKey::from_msg(&msg),
                                    &messages,
                                    usage.total(),
                                );
                            }
                            outcome_opt = Some(oc);
                            break 'retry;
                        }
                        Err(e) => {
                            run.record_llm_error(&e);
                            // 轮内 reactive compact（ZCode 移植 · Layer 1c）：provider 明确
                            // 报上下文超限时（通常 NonRetryable、原样重试无意义），强制
                            // 压缩头区后原地重试一次。压缩失败则按原错误走普通路径。
                            if !reactive_done && in_turn::error_indicates_context_exceeded(&e) {
                                reactive_done = true;
                                let schemas_now: Vec<ToolSchema> = static_schema
                                    .iter()
                                    .chain(state.dynamic.active_schemas().iter())
                                    .cloned()
                                    .collect();
                                let view_last_id = messages
                                    .iter()
                                    .rev()
                                    .find(|m| m.id > 0)
                                    .map(|m| m.id)
                                    .unwrap_or(0);
                                let ctx = self.in_turn_ctx(
                                    &turn_key,
                                    &msg,
                                    &cancel,
                                    &system,
                                    &schemas_now,
                                    &in_turn_sink,
                                    &view_provenance,
                                    &prefix_unavailable,
                                    loaded_watermark,
                                    loaded_boundary_id,
                                    view_last_id,
                                    &own_writes,
                                );
                                // 压缩（内部摘要请求可能挂到单次超时）同受硬截止约束：
                                // 否则「临近预算末尾报上下文超限 → 摘要挂起」仍能拖过预算。
                                let compressed = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => {
                                        cancelled = true;
                                        break 'retry;
                                    }
                                    _ = tokio::time::sleep_until(retry_deadline) => {
                                        llm_error = Some(format!(
                                            "LLM 调用重试总预算（{:?}）耗尽：上下文超限后的压缩未能在预算内完成",
                                            self.opts.llm_retry_budget
                                        ));
                                        break 'retry;
                                    }
                                    done = in_turn::reactive_compress(
                                        &ctx,
                                        &mut messages,
                                        &mut turn_start,
                                    ) => done,
                                };
                                if compressed {
                                    // 预算中性：不计入 attempt。
                                    continue 'retry;
                                }
                            }
                            let attempt_no = attempt + 1;
                            if e.is_retryable() && attempt < max_retries {
                                let backoff = std::cmp::min(
                                    retry_base_delay.saturating_mul(
                                        1u32.checked_shl(attempt).unwrap_or(u32::MAX),
                                    ),
                                    retry_max_delay,
                                );
                                // 本次退避会跨过截止时间：不再重试，按预算耗尽收尾（含最后错误）。
                                if tokio::time::Instant::now() + backoff >= retry_deadline {
                                    let issued =
                                        request_counter.load(std::sync::atomic::Ordering::Relaxed);
                                    tracing::warn!(
                                        issued_requests = issued,
                                        budget = ?self.opts.llm_retry_budget,
                                        "LLM 调用失败 ({attempt_no}/{}): {e}；退避将越过重试总预算，放弃本轮",
                                        max_retries + 1
                                    );
                                    llm_error = Some(format!(
                                        "LLM 调用重试总预算（{:?}）耗尽：已尝试 {issued} 次调用（最后错误: {e}），不再重试",
                                        self.opts.llm_retry_budget
                                    ));
                                    break 'retry;
                                }
                                tracing::warn!(
                                    "LLM 调用失败 ({attempt_no}/{}): {e}；{backoff:?} 后重试",
                                    max_retries + 1
                                );
                                // 退避期间同样受 /cancel 中断。
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => {
                                        cancelled = true;
                                        break 'retry;
                                    }
                                    _ = tokio::time::sleep(backoff) => {}
                                }
                                attempt += 1;
                            } else {
                                let class = match e.class() {
                                    LlmErrorClass::Retryable => "retryable",
                                    LlmErrorClass::NonRetryable => "non_retryable",
                                    LlmErrorClass::Protocol => "protocol",
                                };
                                llm_error = Some(if e.is_retryable() {
                                    format!(
                                        "LLM 调用失败（已重试 {max_retries} 次仍无法成功，分类 {class}）：{e}"
                                    )
                                } else {
                                    format!("LLM 调用失败（分类 {class}，原样重试无效）：{e}")
                                });
                                tracing::warn!(
                                    "LLM 调用失败 ({attempt_no}/{}): {e}；分类={class}，放弃本轮",
                                    max_retries + 1
                                );
                                break 'retry;
                            }
                        }
                    }
                }

                let mut outcome = match outcome_opt {
                    Some(o) => o,
                    // 取消（cancelled=true）或 LLM 异常（cancelled=false）→ 统一跳到清理。
                    None => break 'react,
                };

                // 续轮见证必须在拿到响应后、执行任何工具调用/处理候选前再次复核：
                // 请求期间目标被清除/替换、路由切换或会话重建时，模型返回的 tool_calls
                // 不能继续执行（可能造成不可逆副作用），旧候选也不得交付。
                if let Some((bound_snapshot, bound_route, bound_record)) =
                    continuation_witness.as_ref()
                {
                    let now_snapshot =
                        Self::goal_snapshot_at(&self.session.journal(), &msg.channel, &msg.chat_id);
                    let now_route = self
                        .slash
                        .as_ref()
                        .map(|slash| slash.session_revision_of(&msg.channel, &msg.chat_id));
                    let now_record = self
                        .session
                        .session_row_id(&msg.channel, &msg.chat_id)
                        .ok()
                        .flatten();
                    if now_snapshot.as_ref() != Some(bound_snapshot)
                        || now_route != *bound_route
                        || now_record != *bound_record
                    {
                        tracing::info!(
                            "继续推进期间目标/路由/会话变化（响应返回后复核），丢弃本轮工具与候选"
                        );
                        emit_napcat_intermediate_if_safe(
                            &self.outbound_tx,
                            &msg,
                            &outcome,
                            is_cron,
                            false,
                            &self.channels,
                        );
                        final_text = Some(goal_append_stage_bodies(
                            "（目标或会话设置已变化，已停止自动推进。）",
                            &goal_progress.stage_bodies,
                        ));
                        if had_tool_iter {
                            if let Some(r) = &outcome.reasoning {
                                final_reasoning = Some(r.clone());
                            }
                        }
                        break 'react;
                    }
                }

                outcome.text = sanitize_memory_context_text(&outcome.text);
                if let Some(reasoning) = outcome.reasoning.as_mut() {
                    *reasoning = sanitize_memory_context_text(reasoning);
                }

                if !outcome.wants_tools() {
                    // 安全点 C：最终候选在 LLM 生成期间也可能收到用户补充。此时候选尚未
                    // 持久化或出站，可以安全丢弃并用最新输入重算；尤其不能让“不要发了”
                    // 到达后，仍把上一轮已暂存但尚未发送的媒体 marker 交给 channel。
                    if !is_cron {
                        let can_continue = iter + 1 < self.opts.max_tool_iter;
                        let drained = drain_append_interjections(
                            &self.session,
                            &mut messages,
                            &mut event_rx,
                            &mut deferred_messages,
                            turn_route_tag.as_deref(),
                            interject_witness.as_ref(),
                            can_continue,
                            continuation_witness.is_some(),
                        )
                        .await;
                        if drained.deferred_user_takeover {
                            state.validated_media_markers.clear();
                            deferred_takeover = true;
                            final_text = None;
                            break 'react;
                        }
                        let interjections = drained.appended;
                        if !interjections.is_empty() {
                            run.extend_goal(&interjections);
                            absorb_effective_intent(&mut effective_user_content, &interjections);
                            latest_user_instruction = interjections.join("\n");
                            if let Some(snapshot) = goal_snapshot_for_request.as_ref() {
                                self.sync_goal_confirmation(
                                    snapshot,
                                    &msg.channel,
                                    &msg.chat_id,
                                    &latest_user_instruction,
                                );
                            }
                            if user_message_pauses_goal(&latest_user_instruction) {
                                if let Some(snapshot) = Self::goal_snapshot_at(
                                    &self.session.journal(),
                                    &msg.channel,
                                    &msg.chat_id,
                                ) {
                                    goal_progress.bind(&snapshot, turn_record_id);
                                    goal_progress.pause_reason =
                                        Some("用户要求暂停自动推进".to_string());
                                    state.validated_media_markers.clear();
                                    let note = compose_goal_pause_note(
                                        &goal_progress,
                                        None,
                                        "已按你的要求暂停自动推进；目标保留，回复继续即可接着推进。",
                                    );
                                    final_text = Some(goal_append_stage_bodies(
                                        &note,
                                        &goal_progress.stage_bodies,
                                    ));
                                    break 'react;
                                }
                            }
                            state.validated_media_markers.clear();
                            if cancel.is_cancelled() {
                                cancelled = true;
                                break 'react;
                            }
                            continue 'react;
                        }
                    }
                    // 媒体认领闸门 + 完成闸门的统一策略由内核裁决；pending marker
                    // 原地复核（丢弃失效项），返回剥离 marker 后的最终回复。
                    let (finalized_reply, gate) = run.evaluate_final_gate(
                        &outcome.text,
                        outcome.reasoning.as_deref(),
                        &mut state.validated_media_markers,
                        &msg.channel,
                        &self.channels,
                        state.media_publish_attempted,
                    );
                    if gate.accepted() {
                        // 三层验证通过后才允许正常结束。
                        // 闸门在确有未解决错误时才附加披露块（evaluate_final_gate 第 5 步），
                        // 账本非空 ⇔ 本次交付正文带披露。
                        disclosed_delivery = !run.unresolved_error_disclosure().is_empty();
                        // 目标阶段审计（docs/goal-stage-continuation.md）：只在候选通过
                        // 闸门、可能结束时跑一次（替换原来的异步后台审计），由运行时
                        // 复核结构化决策：continue 继续本 turn / blocked 保留目标交付 /
                        // met 正常交付并在落库成功后条件清除。
                        let goal_relevant_now =
                            goal_snapshot_for_request.as_ref().is_some_and(|snapshot| {
                                goal_message_relevant(snapshot, &latest_user_instruction)
                            });
                        let goal_audit_eligible = self.opts.goal_audit_enabled
                            && msg.source() == MessageSource::User
                            && !is_cron
                            && goal_snapshot_for_request.is_some()
                            && goal_relevant_now;
                        if goal_audit_eligible {
                            let snapshot = goal_snapshot_for_request
                                .clone()
                                .expect("goal_audit_eligible 已确认 Some");
                            goal_progress.bind(&snapshot, turn_record_id);
                            let deliver_with_pause_note = |note: String,
                                                           stage_bodies: &[String],
                                                           outcome: &rclaw_core::ChatOutcome,
                                                           final_text: &mut Option<String>,
                                                           final_reasoning: &mut Option<String>|
                             -> () {
                                emit_napcat_intermediate_if_safe(
                                    &self.outbound_tx,
                                    &msg,
                                    outcome,
                                    is_cron,
                                    false,
                                    &self.channels,
                                );
                                let base = goal_append_stage_bodies(&finalized_reply, stage_bodies);
                                *final_text = Some(format!("{base}\n\n{note}"));
                                if had_tool_iter {
                                    if let Some(r) = &outcome.reasoning {
                                        *final_reasoning = Some(r.clone());
                                    }
                                }
                            };
                            if disclosed_delivery {
                                // 本轮交付带未确认工具调用披露：禁止自动清除/继续，
                                // 保留目标并说明原因。
                                goal_progress.pause_reason =
                                    Some("仍有未确认完成的工具调用".to_string());
                                let note = compose_goal_pause_note(
                                    &goal_progress,
                                    None,
                                    "本轮交付仍附带未确认完成的工具调用，未自动推进或清除目标。",
                                );
                                deliver_with_pause_note(
                                    note,
                                    &goal_progress.stage_bodies,
                                    &outcome,
                                    &mut final_text,
                                    &mut final_reasoning,
                                );
                                break 'react;
                            }
                            if user_message_pauses_goal(&latest_user_instruction) {
                                goal_progress.pause_reason =
                                    Some("用户要求暂停自动推进".to_string());
                                let note = compose_goal_pause_note(
                                    &goal_progress,
                                    None,
                                    "已按你的要求暂停自动推进；目标保留，回复继续即可接着推进。",
                                );
                                deliver_with_pause_note(
                                    note,
                                    &goal_progress.stage_bodies,
                                    &outcome,
                                    &mut final_text,
                                    &mut final_reasoning,
                                );
                                break 'react;
                            }
                            if self.goal_snapshot_still_valid(
                                &snapshot,
                                &msg.channel,
                                &msg.chat_id,
                                turn_record_id,
                            ) {
                                let audit_started = Instant::now();
                                let audit_candidate = strip_media_control_lines(&finalized_reply);
                                let receipts = run.recent_receipt_summary();
                                let request = Self::build_goal_audit_request(
                                    &snapshot,
                                    &effective_user_content,
                                    &audit_candidate,
                                    &goal_progress,
                                    &receipts,
                                );
                                let provider = turn_provider.clone();
                                let audit_timeout = self.opts.goal_audit_timeout;
                                let audit_outcome = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => GoalAuditOutcome::Cancelled,
                                    _ = tokio::time::sleep(audit_timeout) => GoalAuditOutcome::TimedOut,
                                    result = provider.chat(request) => match result {
                                        Ok(outcome) => match Self::parse_goal_audit_decision(&outcome.text) {
                                            Some(decision) => GoalAuditOutcome::Decision(decision),
                                            None => GoalAuditOutcome::Unparseable,
                                        },
                                        Err(error) => GoalAuditOutcome::Failed(error.to_string()),
                                    },
                                };
                                let audit_ms =
                                    audit_started.elapsed().as_millis().min(u64::MAX as u128)
                                        as u64;
                                goal_progress.audit_count =
                                    goal_progress.audit_count.saturating_add(1);
                                goal_progress.audit_total_ms =
                                    goal_progress.audit_total_ms.saturating_add(audit_ms);
                                if matches!(audit_outcome, GoalAuditOutcome::Cancelled) {
                                    cancelled = true;
                                    break 'react;
                                }
                                // 所有审计结果（成功/超时/失败/不可解析）都先走同一
                                // 安全点 C：消费插队、复核取消/会话记录/目标版本/路由。
                                if !is_cron {
                                    let can_continue = iter + 1 < self.opts.max_tool_iter;
                                    let drained = drain_append_interjections(
                                        &self.session,
                                        &mut messages,
                                        &mut event_rx,
                                        &mut deferred_messages,
                                        turn_route_tag.as_deref(),
                                        interject_witness.as_ref(),
                                        can_continue,
                                        continuation_witness.is_some(),
                                    )
                                    .await;
                                    if drained.deferred_user_takeover {
                                        state.validated_media_markers.clear();
                                        deferred_takeover = true;
                                        final_text = None;
                                        break 'react;
                                    }
                                    let interjections = drained.appended;
                                    if !interjections.is_empty() {
                                        run.extend_goal(&interjections);
                                        absorb_effective_intent(
                                            &mut effective_user_content,
                                            &interjections,
                                        );
                                        latest_user_instruction = interjections.join("\n");
                                        if let Some(snapshot) = goal_snapshot_for_request.as_ref() {
                                            self.sync_goal_confirmation(
                                                snapshot,
                                                &msg.channel,
                                                &msg.chat_id,
                                                &latest_user_instruction,
                                            );
                                        }
                                        if user_message_pauses_goal(&latest_user_instruction) {
                                            if let Some(snapshot) = Self::goal_snapshot_at(
                                                &self.session.journal(),
                                                &msg.channel,
                                                &msg.chat_id,
                                            ) {
                                                goal_progress.bind(&snapshot, turn_record_id);
                                                goal_progress.pause_reason =
                                                    Some("用户要求暂停自动推进".to_string());
                                                state.validated_media_markers.clear();
                                                let note = compose_goal_pause_note(
                                                    &goal_progress,
                                                    None,
                                                    "已按你的要求暂停自动推进；目标保留，回复继续即可接着推进。",
                                                );
                                                final_text = Some(goal_append_stage_bodies(
                                                    &note,
                                                    &goal_progress.stage_bodies,
                                                ));
                                                break 'react;
                                            }
                                        }
                                        state.validated_media_markers.clear();
                                        if cancel.is_cancelled() {
                                            cancelled = true;
                                            break 'react;
                                        }
                                        continue 'react;
                                    }
                                }
                                if cancel.is_cancelled() {
                                    cancelled = true;
                                    break 'react;
                                }
                                let session_record_ok = match turn_record_id {
                                    Some(expected) => match self
                                        .session
                                        .session_row_id(&msg.channel, &msg.chat_id)
                                    {
                                        Ok(Some(actual)) => actual == expected,
                                        Ok(None) => false,
                                        Err(error) => {
                                            // 临时数据库错误不等于记录替换：不丢已通过的回复，
                                            // 后续条件写入若真失配会自行拒绝。
                                            tracing::warn!(
                                                "目标审计后复核会话记录失败（按未替换处理）: {error}"
                                            );
                                            true
                                        }
                                    },
                                    None => false,
                                };
                                if !session_record_ok {
                                    stale_session_discard = true;
                                    final_text = None;
                                    tracing::info!(
                                        audit_count = goal_progress.audit_count,
                                        "目标审计后会话语义会话记录已变化，丢弃旧候选交付"
                                    );
                                    break 'react;
                                }
                                let route_changed = self.slash.as_ref().is_some_and(|slash| {
                                    let current =
                                        slash.session_revision_of(&msg.channel, &msg.chat_id);
                                    route_revision_for_request != Some(current)
                                });
                                if route_changed
                                    || !self.goal_snapshot_still_valid(
                                        &snapshot,
                                        &msg.channel,
                                        &msg.chat_id,
                                        turn_record_id,
                                    )
                                {
                                    tracing::info!(
                                        audit_count = goal_progress.audit_count,
                                        duration_ms = audit_ms,
                                        "目标或路由在审计期间变化，丢弃阶段决策"
                                    );
                                    emit_napcat_intermediate_if_safe(
                                        &self.outbound_tx,
                                        &msg,
                                        &outcome,
                                        is_cron,
                                        false,
                                        &self.channels,
                                    );
                                    final_text = Some(goal_append_stage_bodies(
                                        &finalized_reply,
                                        &goal_progress.stage_bodies,
                                    ));
                                    if had_tool_iter {
                                        if let Some(r) = &outcome.reasoning {
                                            final_reasoning = Some(r.clone());
                                        }
                                    }
                                    break 'react;
                                }
                                match audit_outcome {
                                    GoalAuditOutcome::Cancelled => {
                                        cancelled = true;
                                        break 'react;
                                    }
                                    GoalAuditOutcome::TimedOut => {
                                        tracing::info!(
                                            audit_count = goal_progress.audit_count,
                                            duration_ms = audit_ms,
                                            "目标阶段审计超时（目标保持）"
                                        );
                                        goal_progress.pause_reason =
                                            Some("阶段审计超时".to_string());
                                        let note = compose_goal_pause_note(
                                            &goal_progress,
                                            None,
                                            "阶段审计超时，无法确认目标完成状态；目标保留。",
                                        );
                                        deliver_with_pause_note(
                                            note,
                                            &goal_progress.stage_bodies,
                                            &outcome,
                                            &mut final_text,
                                            &mut final_reasoning,
                                        );
                                        break 'react;
                                    }
                                    GoalAuditOutcome::Failed(_error) => {
                                        tracing::warn!(
                                            audit_count = goal_progress.audit_count,
                                            duration_ms = audit_ms,
                                            "目标阶段审计调用失败（目标保持）"
                                        );
                                        goal_progress.pause_reason =
                                            Some("阶段审计调用失败".to_string());
                                        let note = compose_goal_pause_note(
                                            &goal_progress,
                                            None,
                                            "阶段审计调用失败，无法确认目标完成状态；目标保留。",
                                        );
                                        deliver_with_pause_note(
                                            note,
                                            &goal_progress.stage_bodies,
                                            &outcome,
                                            &mut final_text,
                                            &mut final_reasoning,
                                        );
                                        break 'react;
                                    }
                                    GoalAuditOutcome::Unparseable => {
                                        tracing::info!(
                                            audit_count = goal_progress.audit_count,
                                            duration_ms = audit_ms,
                                            "目标阶段审计输出缺项或矛盾（目标保持）"
                                        );
                                        goal_progress.pause_reason =
                                            Some("阶段审计输出不完整或矛盾".to_string());
                                        let note = compose_goal_pause_note(
                                            &goal_progress,
                                            None,
                                            "阶段审计输出不完整或前后矛盾，无法确认目标完成状态；目标保留。",
                                        );
                                        deliver_with_pause_note(
                                            note,
                                            &goal_progress.stage_bodies,
                                            &outcome,
                                            &mut final_text,
                                            &mut final_reasoning,
                                        );
                                        break 'react;
                                    }
                                    GoalAuditOutcome::Decision(decision) => {
                                        let requirements =
                                            goal_requirement_count(&snapshot.objective);
                                        let pending_receipts = run.pending_goal_work();
                                        let success_receipts = run.successful_receipt_summary();
                                        // 旧阶段证据不再进入 grounding 上下文：只信当前
                                        // 交付正文/阶段正文与成功回执，避免改写旧证据自证。
                                        let grounded_context = format!(
                                            "{}\n{}",
                                            audit_candidate,
                                            goal_progress.stage_bodies.join("\n"),
                                        );
                                        let grounded = decision.evidence.iter().all(|item| {
                                            let artifacts = goal_artifact_tokens(item);
                                            let artifacts_ok = artifacts.iter().all(|token| {
                                                goal_artifact_exists(token, &self.layout)
                                                    || run.successful_write_receipt_mentions(token)
                                            });
                                            artifacts_ok
                                                && goal_evidence_grounded(
                                                    item,
                                                    &grounded_context,
                                                    &success_receipts,
                                                )
                                        });
                                        match decision.decision {
                                            GoalDecisionKind::Met => {
                                                let completed_unique = decision
                                                    .completed
                                                    .iter()
                                                    .map(|item| goal_normalize_evidence(item))
                                                    .filter(|item| !item.is_empty())
                                                    .collect::<std::collections::HashSet<_>>();
                                                let evidence_unique = decision
                                                    .evidence
                                                    .iter()
                                                    .map(|item| goal_normalize_evidence(item))
                                                    .filter(|item| !item.is_empty())
                                                    .collect::<std::collections::HashSet<_>>();
                                                let validation_failure = if let Some(reason) =
                                                    pending_receipts.as_deref()
                                                {
                                                    Some(reason)
                                                } else if completed_unique.len() < requirements
                                                    || evidence_unique.len() < requirements
                                                    || !goal_completed_covers_objective(
                                                        &snapshot.objective,
                                                        &decision.completed,
                                                    )
                                                {
                                                    Some("证据未逐项覆盖目标的全部原始要求")
                                                } else if !goal_required_artifacts_verified(
                                                    &snapshot.objective,
                                                    &self.layout,
                                                    &run,
                                                ) {
                                                    Some("目标要求的产物未全部通过文件系统核验")
                                                } else if !grounded {
                                                    Some("审计证据缺少本轮交付或工具回执中的可核对出处")
                                                } else if !goal_requirements_evidence_bound(
                                                    &snapshot.objective,
                                                    &decision.completed,
                                                    &decision.evidence,
                                                    &audit_candidate,
                                                    &goal_progress.stage_bodies,
                                                    &success_receipts,
                                                ) {
                                                    Some("证据未逐项绑定到目标的全部原始要求")
                                                } else if goal_text_has_unfinished_marker(
                                                    &audit_candidate,
                                                ) || goal_text_has_unfinished_marker(
                                                    &decision.reason,
                                                ) {
                                                    Some("交付正文仍含未完成/待确认事项，不能判定全部达成")
                                                } else {
                                                    None
                                                };
                                                if let Some(reason) = validation_failure {
                                                    tracing::info!(
                                                        audit_count = goal_progress.audit_count,
                                                        duration_ms = audit_ms,
                                                        decision = "met",
                                                        reason,
                                                        "目标阶段审计：达成证据未通过运行时复核，保持目标"
                                                    );
                                                    goal_progress.pause_reason =
                                                        Some(reason.to_string());
                                                    let note = compose_goal_pause_note(
                                                        &goal_progress,
                                                        Some(&decision),
                                                        reason,
                                                    );
                                                    deliver_with_pause_note(
                                                        note,
                                                        &goal_progress.stage_bodies,
                                                        &outcome,
                                                        &mut final_text,
                                                        &mut final_reasoning,
                                                    );
                                                    break 'react;
                                                }
                                                tracing::info!(
                                                    audit_count = goal_progress.audit_count,
                                                    duration_ms = audit_ms,
                                                    total_ms = goal_progress.audit_total_ms,
                                                    decision = "met",
                                                    "目标阶段审计：全部达成"
                                                );
                                                goal_progress.record(&decision);
                                                goal_met_snapshot = Some(snapshot.clone());
                                                goal_met_summary =
                                                    Some(goal_sanitize_text(&decision.reason));
                                                emit_napcat_intermediate_if_safe(
                                                    &self.outbound_tx,
                                                    &msg,
                                                    &outcome,
                                                    is_cron,
                                                    false,
                                                    &self.channels,
                                                );
                                                final_text = Some(goal_append_stage_bodies(
                                                    &finalized_reply,
                                                    &goal_progress.stage_bodies,
                                                ));
                                                if had_tool_iter {
                                                    if let Some(r) = &outcome.reasoning {
                                                        final_reasoning = Some(r.clone());
                                                    }
                                                }
                                                break 'react;
                                            }
                                            GoalDecisionKind::Blocked => {
                                                goal_progress.pause_reason =
                                                    Some("审计判定阻塞或等待继续条件".to_string());
                                                tracing::info!(
                                                    audit_count = goal_progress.audit_count,
                                                    duration_ms = audit_ms,
                                                    decision = "blocked",
                                                    "目标阶段审计：暂停自动推进"
                                                );
                                                goal_progress.record(&decision);
                                                let note = compose_goal_pause_note(
                                                    &goal_progress,
                                                    Some(&decision),
                                                    "",
                                                );
                                                deliver_with_pause_note(
                                                    note,
                                                    &goal_progress.stage_bodies,
                                                    &outcome,
                                                    &mut final_text,
                                                    &mut final_reasoning,
                                                );
                                                break 'react;
                                            }
                                            GoalDecisionKind::Continue => {
                                                let stage_confirmation = self
                                                    .goal_confirmation_policy(
                                                        &snapshot,
                                                        &msg.channel,
                                                        &msg.chat_id,
                                                    )
                                                    .unwrap_or_else(|| {
                                                        goal_requires_stage_confirmation(
                                                            &snapshot.objective,
                                                        )
                                                    });
                                                let budget_ok = iter + 1 < self.opts.max_tool_iter;
                                                let effect_receipt_ids =
                                                    run.successful_effect_receipt_ids();
                                                let has_new = goal_progress.has_new_progress(
                                                    &decision,
                                                    &self.layout,
                                                    &effect_receipt_ids,
                                                );
                                                let repeated = goal_progress.is_repeated(&decision);
                                                let validation_failure = if stage_confirmation {
                                                    Some("目标要求每阶段等待确认，当前阶段完成后停下等待用户确认")
                                                } else if let Some(reason) =
                                                    pending_receipts.as_deref()
                                                {
                                                    Some(reason)
                                                } else if !budget_ok {
                                                    Some("达到本 turn 迭代预算，不能继续自动推进")
                                                } else if repeated {
                                                    Some("下一步与证据和之前重复，停止自动推进")
                                                } else if !has_new {
                                                    Some("审计未给出新的已验证进展，暂停自动推进")
                                                } else if !grounded {
                                                    Some("审计证据缺少本轮交付或工具回执中的可核对出处")
                                                } else if decision.remaining.is_empty() {
                                                    Some("审计输出缺少剩余事项（continue 必须给出 remaining），暂停自动推进")
                                                } else if goal_text_has_unfinished_marker(
                                                    &audit_candidate,
                                                ) || goal_text_has_unfinished_marker(
                                                    &decision.reason,
                                                ) {
                                                    Some("交付正文或审计原因仍包含等待确认/未完成状态，不能自动推进下一阶段")
                                                } else if !decision
                                                    .next_step
                                                    .as_deref()
                                                    .is_some_and(|next| {
                                                        goal_next_step_authorized(
                                                            &snapshot.objective,
                                                            &effective_user_content,
                                                            next,
                                                        )
                                                    })
                                                {
                                                    Some("审计提出的下一步未对应目标/剩余事项，暂停自动推进")
                                                } else if !goal_next_step_matches_remaining(
                                                    &decision.remaining,
                                                    decision.next_step.as_deref().unwrap_or(""),
                                                ) {
                                                    Some("审计提出的下一步与未完成事项不对应，暂停自动推进")
                                                } else {
                                                    None
                                                };
                                                if let Some(reason) = validation_failure {
                                                    goal_progress.pause_reason =
                                                        Some(reason.to_string());
                                                    tracing::info!(
                                                        audit_count = goal_progress.audit_count,
                                                        duration_ms = audit_ms,
                                                        decision = "continue",
                                                        "目标阶段审计：条件不满足，暂停"
                                                    );
                                                    let note = compose_goal_pause_note(
                                                        &goal_progress,
                                                        Some(&decision),
                                                        reason,
                                                    );
                                                    deliver_with_pause_note(
                                                        note,
                                                        &goal_progress.stage_bodies,
                                                        &outcome,
                                                        &mut final_text,
                                                        &mut final_reasoning,
                                                    );
                                                    break 'react;
                                                }
                                                // 阶段候选落库为 assistant 行（不是用户输入、
                                                // 不是终态）；按会话行身份条件写入，失败按暂停处理。
                                                if !audit_candidate.trim().is_empty() {
                                                    let model_meta = turn_model_meta(
                                                        &turn_provider,
                                                        turn_executed_web_search(
                                                            &messages, turn_start,
                                                        ),
                                                    );
                                                    let mut stage_msg = Message::plain(
                                                        Role::Assistant,
                                                        &audit_candidate,
                                                    );
                                                    let stage_result = match turn_record_id {
                                                        Some(record_id) => self
                                                            .session
                                                            .append_conditioned_with_meta_model(
                                                                &msg.channel,
                                                                &msg.chat_id,
                                                                record_id,
                                                                &stage_msg,
                                                                None,
                                                                model_meta.as_ref(),
                                                            )
                                                            .map_err(|e| e.to_string()),
                                                        None => {
                                                            Err("缺少会话记录身份，阶段进展不写入"
                                                                .to_string())
                                                        }
                                                    };
                                                    match stage_result {
                                                        Ok(id) => {
                                                            stage_msg.id = id;
                                                            own_writes.record(id);
                                                            goal_progress.stage_row_ids.push(id);
                                                            messages.push(stage_msg);
                                                            goal_progress.stage_bodies.push(
                                                                goal_sanitize_text(
                                                                    &audit_candidate,
                                                                ),
                                                            );
                                                        }
                                                        Err(error) => {
                                                            if error.contains("会话记录已变化")
                                                                || error
                                                                    .contains("缺少会话记录身份")
                                                            {
                                                                stale_session_discard = true;
                                                                final_text = None;
                                                                tracing::info!(
                                                                    "目标阶段进展落库时会话记录已变化，丢弃本轮"
                                                                );
                                                                break 'react;
                                                            }
                                                            let reason =
                                                                "阶段进展落库失败，暂停自动推进";
                                                            goal_progress.pause_reason =
                                                                Some(reason.to_string());
                                                            let note = compose_goal_pause_note(
                                                                &goal_progress,
                                                                Some(&decision),
                                                                reason,
                                                            );
                                                            deliver_with_pause_note(
                                                                note,
                                                                &goal_progress.stage_bodies,
                                                                &outcome,
                                                                &mut final_text,
                                                                &mut final_reasoning,
                                                            );
                                                            break 'react;
                                                        }
                                                    }
                                                }
                                                // 中间进度通道（不解除忙碌、不发终态；不把
                                                // 阶段文本伪装成用户输入）。
                                                let notice = goal_progress_notice(&decision);
                                                // 进度通知不是命令终态回执：不带 client_ref，
                                                // 否则桌面端会把它当提交收口提前解除忙碌态/放行排队。
                                                let progress_msg = BusMessage::new(
                                                    msg.channel.clone(),
                                                    msg.chat_id.clone(),
                                                    notice,
                                                )
                                                .with_intermediate();
                                                let _ = self.outbound_tx.send(progress_msg).await;
                                                goal_progress.mark_fingerprint(&decision);
                                                goal_progress.record(&decision);
                                                goal_progress.record_observed_state(
                                                    &decision,
                                                    &self.layout,
                                                    &effect_receipt_ids,
                                                );
                                                tracing::info!(
                                                    audit_count = goal_progress.audit_count,
                                                    duration_ms = audit_ms,
                                                    total_ms = goal_progress.audit_total_ms,
                                                    decision = "continue",
                                                    "目标阶段审计：继续下一阶段"
                                                );
                                                // 中间消息发送可能等待容量；发送后再次复核
                                                // 取消/目标/会话/路由，避免清除目标后仍开下一轮推理。
                                                if cancel.is_cancelled() {
                                                    cancelled = true;
                                                    break 'react;
                                                }
                                                let route_after =
                                                    self.slash.as_ref().is_some_and(|slash| {
                                                        let current = slash.session_revision_of(
                                                            &msg.channel,
                                                            &msg.chat_id,
                                                        );
                                                        route_revision_for_request != Some(current)
                                                    });
                                                let record_after = match turn_record_id {
                                                    Some(expected) => match self
                                                        .session
                                                        .session_row_id(&msg.channel, &msg.chat_id)
                                                    {
                                                        Ok(Some(actual)) => actual == expected,
                                                        Ok(None) => false,
                                                        Err(error) => {
                                                            tracing::warn!(
                                                                "阶段推进发送后复核会话记录失败（按未替换处理）: {error}"
                                                            );
                                                            true
                                                        }
                                                    },
                                                    None => false,
                                                };
                                                if route_after
                                                    || !record_after
                                                    || !self.goal_snapshot_still_valid(
                                                        &snapshot,
                                                        &msg.channel,
                                                        &msg.chat_id,
                                                        turn_record_id,
                                                    )
                                                {
                                                    tracing::info!(
                                                        "阶段推进发送后目标/路由/会话变化，停止自动推进"
                                                    );
                                                    emit_napcat_intermediate_if_safe(
                                                        &self.outbound_tx,
                                                        &msg,
                                                        &outcome,
                                                        is_cron,
                                                        false,
                                                        &self.channels,
                                                    );
                                                    final_text = Some(goal_append_stage_bodies(
                                                        &finalized_reply,
                                                        &goal_progress.stage_bodies,
                                                    ));
                                                    if had_tool_iter {
                                                        if let Some(r) = &outcome.reasoning {
                                                            final_reasoning = Some(r.clone());
                                                        }
                                                    }
                                                    break 'react;
                                                }
                                                continuation_witness = Some((
                                                    snapshot.clone(),
                                                    route_revision_for_request,
                                                    turn_record_id,
                                                ));
                                                continue 'react;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // 常规收尾（无目标 / 审计关闭 / 非用户轮 / 目标已变化 / Web / cron）。
                        emit_napcat_intermediate_if_safe(
                            &self.outbound_tx,
                            &msg,
                            &outcome,
                            is_cron,
                            false,
                            &self.channels,
                        );
                        final_text = Some(goal_append_stage_bodies(
                            &finalized_reply,
                            &goal_progress.stage_bodies,
                        ));
                        if had_tool_iter {
                            if let Some(r) = &outcome.reasoning {
                                final_reasoning = Some(r.clone());
                            }
                        }
                        break 'react;
                    }
                    if run.completion_rejections() <= MAX_COMPLETION_GATE_REJECTIONS
                        && iter + 1 < self.opts.max_tool_iter
                    {
                        tracing::warn!(
                            "完成验证拒绝第 {} 次候选回复：{}",
                            run.completion_rejections(),
                            gate.reason_text()
                        );
                        continue 'react;
                    }
                    // 方案 B：拒绝预算耗尽不再丢弃候选回复——「回复原文 + 顶部验证
                    // 警告」一起投递。闸门的底线是不静默撒谎（警告列明未证实的声明
                    // 与未解决的错误），不是让用户零交付（真机实测：纯汇报轮被误拒
                    // 后用户只收到错误文案，完整回答全丢）。final_text 与 llm_error
                    // 并存：内容走成功分支出站，记账走失败（技能信号照常记）。
                    let (delivered, reason) = gate_exhausted_outcome(
                        &finalized_reply,
                        &gate.reason_text(),
                        gate.quality_ok,
                    );
                    if delivered.is_some() {
                        warned_delivery = true;
                    }
                    final_text = delivered
                        .map(|text| goal_append_stage_bodies(&text, &goal_progress.stage_bodies));
                    llm_error = reason;
                    break 'react;
                }

                // 工具调用迭代。
                // 工具调用轮：优先发送非空 outcome.text（普通过程消息格式），text 为空或被安全
                // 检查抑制时才回退到 reasoning（「💭 思考中...」格式）。同一轮只发送一次。
                emit_napcat_intermediate_if_safe(
                    &self.outbound_tx,
                    &msg,
                    &outcome,
                    is_cron,
                    true,
                    &self.channels,
                );
                had_tool_iter = true;
                // 从 1 起的迭代号（面板直播载荷与「正在调用工具(N)」文案同口径）。
                let iter_no = u32::try_from(iter + 1).unwrap_or(u32::MAX);
                let tool_names = outcome
                    .tool_calls
                    .iter()
                    .map(|t| t.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                tracing::info!(
                    "工具调用迭代 {}：{} 个调用 [{}]",
                    iter + 1,
                    outcome.tool_calls.len(),
                    tool_names
                );

                // 非微信外部通道实时进度：每轮工具迭代推送一次，带工具名。
                // shell 工具：channel 仅显示 command 首行前 60 字符（区分 stock-analyst 各步在跑哪个脚本），
                // 完整 command（脱敏后）走 info 日志落盘，不再全推到 channel。
                // CLI 已在日志/流式输出里看到工具调用，不发 CLI 避免重复。
                if !is_cron
                    && self.opts.send_working_status
                    && should_emit_working_status(&msg.channel, &self.channels)
                    && preflight_skill_manage_batch(&outcome.tool_calls).is_empty()
                    && matches!(
                        run.clone().record_tool_calls(&outcome.tool_calls),
                        LoopDecision::Continue
                    )
                {
                    // 每个工具调用单独推送一条进度（桌面端按行渲染成动作流水）。
                    // shell 预览已是单行截断文本，非 shell 摘要同为单行，均无多行。
                    for call in &outcome.tool_calls {
                        let name = call.name.as_str();
                        let brief = if name == "shell" {
                            let full = serde_json::from_str::<serde_json::Value>(&call.input)
                                .ok()
                                .and_then(|v| {
                                    v.get("command")
                                        .and_then(|c| c.as_str())
                                        .map(redact_sensitive_shell_command)
                                });
                            match full {
                                Some(p) if !p.is_empty() => {
                                    // 完整 command（脱敏后）走 info 日志落盘，不再全推到 channel。
                                    tracing::info!(
                                        "shell 命令全文 (channel={}, chat_id={}, iter={}):\n{}",
                                        msg.channel,
                                        msg.chat_id,
                                        iter + 1,
                                        p
                                    );
                                    // channel 只显示首行的前 60 字符；首行超 60 字符或还有
                                    // 后续行时，用 "..." 表示未显示内容——同时避免媒体标记行
                                    // 被通道解析（只取首行即切断 [:napcat-media 等控制行）。
                                    let first_line = p.lines().next().unwrap_or("");
                                    let mut preview = String::new();
                                    let mut over = false;
                                    for (i, ch) in first_line.chars().enumerate() {
                                        if i < 60 {
                                            preview.push(ch);
                                        } else {
                                            over = true;
                                            break;
                                        }
                                    }
                                    if over || p.contains('\n') {
                                        preview.push_str("...");
                                    }
                                    format!("{name} → {preview}")
                                }
                                _ => name.to_string(),
                            }
                        } else {
                            tool_call_brief(name, &call.input)
                        };
                        let content = format!("正在调用工具({}):{}", iter + 1, brief);
                        // 过程进度必须 intermediate（r10 D）：非 intermediate 的进度
                        // 文本会被前端当终态追加/结算，与结构化工具行重复。
                        let _ = self.outbound_tx.try_send(
                            BusMessage::new(msg.channel.clone(), msg.chat_id.clone(), content)
                                .with_intermediate(),
                        );
                    }
                }

                // 安全点 B：tool_calls 已返回但尚未执行。若此时有补充到达（流期间累积）：
                //   - 不执行旧 tool_calls；
                //   - 不持久化 assistant(tool_calls)（尚未写入，天然不写）；
                //   - 把补充加入 messages 后 `continue` 重新请求 LLM。
                // 这正是文档「tool_calls 返回后、工具执行前发送补充消息 → 不执行旧 tool_calls、
                // 重新请求 LLM」的要求。
                if !is_cron {
                    let can_continue = iter + 1 < self.opts.max_tool_iter;
                    let drained = drain_append_interjections(
                        &self.session,
                        &mut messages,
                        &mut event_rx,
                        &mut deferred_messages,
                        turn_route_tag.as_deref(),
                        interject_witness.as_ref(),
                        can_continue,
                        continuation_witness.is_some(),
                    )
                    .await;
                    if drained.deferred_user_takeover {
                        // 真实用户补充/目标替换出现落库失败或延期：已成功落库的前序
                        // 保留在会话历史里，但本轮必须先停下（不能带着前序继续执行
                        // 而绕过随后延后的撤销/替换指令），由路由层按序处理延后消息。
                        state.validated_media_markers.clear();
                        deferred_takeover = true;
                        final_text = None;
                        break 'react;
                    }
                    let interjections = drained.appended;
                    if !interjections.is_empty() {
                        run.extend_goal(&interjections);
                        absorb_effective_intent(&mut effective_user_content, &interjections);
                        latest_user_instruction = interjections.join("\n");
                        if let Some(snapshot) = goal_snapshot_for_request.as_ref() {
                            self.sync_goal_confirmation(
                                snapshot,
                                &msg.channel,
                                &msg.chat_id,
                                &latest_user_instruction,
                            );
                        }
                        if user_message_pauses_goal(&latest_user_instruction) {
                            if let Some(snapshot) = Self::goal_snapshot_at(
                                &self.session.journal(),
                                &msg.channel,
                                &msg.chat_id,
                            ) {
                                goal_progress.bind(&snapshot, turn_record_id);
                                goal_progress.pause_reason =
                                    Some("用户要求暂停自动推进".to_string());
                                state.validated_media_markers.clear();
                                let note = compose_goal_pause_note(
                                    &goal_progress,
                                    None,
                                    "已按你的要求暂停自动推进；目标保留，回复继续即可接着推进。",
                                );
                                final_text = Some(goal_append_stage_bodies(
                                    &note,
                                    &goal_progress.stage_bodies,
                                ));
                                break 'react;
                            }
                        }
                        // 这里已经消费了补充消息，下一轮顶部不会再次看到它；因此必须在
                        // 本安全点同步废弃此前工具留下的待发送标记。否则用户此时说
                        // “不要发了”，旧 marker 仍会在新回复收尾时被自动附加并真正外发。
                        state.validated_media_markers.clear();
                        continue 'react;
                    }
                }

                // 构造 assistant(tool_calls)。若任一 tool_use 入参非法，放弃本轮、不持久化。
                let mut assistant_msg = match build_assistant_message(&outcome) {
                    Ok(m) => {
                        // Layer 5 选点回滚：为本迭代分配 rewind 分组 id（纳秒时间戳，与消息
                        // 自增 id 无关；`Message.ts` 仍是秒级 Unix 时间戳），write/edit/delete
                        // 的 checkpoint 以它归属。
                        checkpoint_group_id = rewind::next_rewind_id();
                        m
                    }
                    Err(e) => {
                        tracing::warn!("工具链入参非法，拒绝持久化本轮: {e}");
                        break 'react;
                    }
                };
                // 只有协议合法且即将实际处理的调用才计入重复指纹；被安全点 B 的新反馈
                // 淘汰的旧调用不属于循环，不应消耗熔断预算。
                let loop_decision = run.record_tool_calls(&outcome.tool_calls);
                if let LoopDecision::Trip {
                    fingerprints,
                    hard_stop,
                } = loop_decision
                {
                    if hard_stop {
                        llm_error = Some(format!(
                            "工具循环熔断：同一调用在改道提示后仍重复出现（{}）。\
                         请换个思路：拆小任务、改用不同工具或参数，或补充必要信息后重试。",
                            fingerprints.join(", ")
                        ));
                        break 'react;
                    }
                    // 熔断合成结果也是一次「工具调用」：面板看到调用与改道提示（无耗时，
                    // 侧表只记成败）。
                    if let Some(control) =
                        self.observe_tool_calls_begun(&msg, iter_no, &outcome, &state)
                    {
                        self.deliver_control(control, Some(&cancel)).await;
                    }
                    let mut tool_result = build_loop_circuit_result(&outcome, &fingerprints);
                    run.record_tool_results(&outcome, &tool_result);
                    let call_metas =
                        rclaw_store::ToolCallMetaRecord::from_result_blocks(&tool_result.content);
                    if !is_cron {
                        let chain_result = match turn_record_id {
                            Some(record_id) => self.session.append_tool_chain_full_conditioned(
                                &msg.channel,
                                &msg.chat_id,
                                record_id,
                                &assistant_msg,
                                &tool_result,
                                0,
                                &[],
                                &call_metas,
                            ),
                            None => Err(rclaw_store::StoreError::Other(
                                "缺少会话记录身份，工具链不写入".to_string(),
                            )),
                        };
                        match chain_result {
                            Ok((assistant_id, result_id)) => {
                                assistant_msg.id = assistant_id;
                                tool_result.id = result_id;
                                own_writes.record(assistant_id);
                                own_writes.record(result_id);
                            }
                            Err(e) => {
                                tracing::error!("循环熔断工具链持久化失败 ({e})，放弃本轮");
                                // 带着真实原因收尾，而不是让循环末尾把它报成「达到迭代上限」。
                                llm_error = Some(format!("工具链持久化失败，本轮中止：{e}"));
                                break 'react;
                            }
                        }
                    }
                    if let Some(control) = self.observe_tool_calls_finished(
                        &msg,
                        iter_no,
                        (!is_cron).then_some(assistant_msg.id),
                        &tool_result,
                        &call_metas,
                    ) {
                        self.deliver_control(control, Some(&cancel)).await;
                    }
                    messages.push(assistant_msg);
                    messages.push(tool_result);
                    continue 'react;
                }
                // 面板直播：批次即将执行（取消 / 持久化失败的批次没有 finished，宿主以
                // turn_ended 收口）。
                if let Some(control) =
                    self.observe_tool_calls_begun(&msg, iter_no, &outcome, &state)
                {
                    self.deliver_control(control, Some(&cancel)).await;
                }
                if output_snapshot_before.is_none() {
                    let turn_base = match rclaw_tools::access::current_turn_workspace() {
                        rclaw_tools::access::TurnWorkspace::Project(cwd) => cwd,
                        rclaw_tools::access::TurnWorkspace::Storage => self.layout.base.clone(),
                        rclaw_tools::access::TurnWorkspace::Unavailable(_) => {
                            self.layout.base.clone()
                        }
                    };
                    let dirs = collect_known_output_dirs(&turn_base, &self.layout.base);
                    output_snapshot_before = Some(snapshot_output_files(&dirs));
                }
                // 工具执行（cancel-aware）：取消时 drop `execute_tools` future，
                // 内部 `Shell` 子进程靠 `kill_on_drop(true)` 被 kill；此时 assistant(tool_calls)
                // 尚未落盘，B1 在清理阶段把它与 aborted 占位结果一起补写进历史（ADR-0004）。
                let mut tool_exec = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        interrupted_chain = Some((iter_no, assistant_msg));
                        cancelled = true;
                        break 'react;
                    }
                    e = self.execute_tools_with_witness(
                        &outcome,
                        &msg,
                        &mut state,
                        &catalog,
                        continuation_witness.as_ref(),
                    ) => e,
                };
                run.set_active_manifest_tools(state.dynamic.active_names());
                if state.media_scope_changed {
                    // TaskList 已在工具内部消费团队补充，下一轮安全点不会再次看到它；
                    // 与用户插队和子 Agent 自动邮箱读取保持一致，旧媒体意图必须失效
                    // （seen 保留在 TurnState：同一完成快照无法把已撤销 marker 重新带回）。
                    state.handle_media_scope_change();
                }
                // 批次新鲜 marker 统一经 seen 去重后认领；顺序与拆分前一致：
                // 先废弃旧意图，再接纳本批 marker。
                for marker in &tool_exec.validated_media_markers {
                    state.accept_validated_marker(marker);
                }
                run.record_tool_results(&outcome, &tool_exec.tool_result);
                run.record_tool_metadata(&tool_exec.tool_metadata);

                // Layer 5：本迭代捕获的文件 checkpoint 以 rewind 分组 id 落库——前台路径与
                // 工具链同一事务（要么都在、要么都不在）；cron 轮次不持久化消息，checkpoint
                // 单独落库。文件已经改了，回滚点不能因历史持久化失败而丢失：事务失败时补落库。
                let checkpoints =
                    rewind::into_records(std::mem::take(&mut state.pending_file_checkpoints));
                if is_cron {
                    rewind::flush_records_conditioned(
                        &self.session,
                        &msg.channel,
                        &msg.chat_id,
                        turn_record_id,
                        checkpoint_group_id,
                        &checkpoints,
                    );
                    register_turn_document_deliverables(
                        &self.session,
                        &self.layout,
                        &msg.channel,
                        &msg.chat_id,
                        turn_record_id,
                        assistant_msg.id,
                        &outcome.tool_calls,
                        &tool_exec.tool_result,
                        &tool_exec.tool_metadata,
                    )
                    .await;
                } else {
                    // 原子持久化 assistant(tool_calls) + tool_result + checkpoint + 工具调用
                    // 侧表（单事务）。
                    let chain_result = match turn_record_id {
                        Some(record_id) => self.session.append_tool_chain_full_conditioned(
                            &msg.channel,
                            &msg.chat_id,
                            record_id,
                            &assistant_msg,
                            &tool_exec.tool_result,
                            checkpoint_group_id,
                            &checkpoints,
                            &tool_exec.call_metas,
                        ),
                        None => Err(rclaw_store::StoreError::Other(
                            "缺少会话记录身份，工具链不写入".to_string(),
                        )),
                    };
                    match chain_result {
                        Ok((assistant_id, result_id)) => {
                            assistant_msg.id = assistant_id;
                            tool_exec.tool_result.id = result_id;
                            own_writes.record(assistant_id);
                            own_writes.record(result_id);
                            register_turn_document_deliverables(
                                &self.session,
                                &self.layout,
                                &msg.channel,
                                &msg.chat_id,
                                turn_record_id,
                                assistant_id,
                                &outcome.tool_calls,
                                &tool_exec.tool_result,
                                &tool_exec.tool_metadata,
                            )
                            .await;
                        }
                        Err(e) => {
                            tracing::error!("工具链原子持久化失败 ({e})，放弃本轮");
                            rewind::flush_records_conditioned(
                                &self.session,
                                &msg.channel,
                                &msg.chat_id,
                                turn_record_id,
                                checkpoint_group_id,
                                &checkpoints,
                            );
                            if e.to_string().contains("会话记录已变化")
                                || e.to_string().contains("缺少会话记录身份")
                            {
                                stale_session_discard = true;
                                final_text = None;
                                break 'react;
                            }
                            // 带着真实原因收尾（工具已执行、结果没能落库），而不是让循环
                            // 末尾把它报成「达到 ReAct 迭代上限」。
                            llm_error = Some(format!("工具链持久化失败，本轮中止：{e}"));
                            break 'react;
                        }
                    }
                }
                // 面板直播：批次结束，带落库行 id（cron 不落库 → None）。
                if let Some(control) = self.observe_tool_calls_finished(
                    &msg,
                    iter_no,
                    (!is_cron).then_some(assistant_msg.id),
                    &tool_exec.tool_result,
                    &tool_exec.call_metas,
                ) {
                    self.deliver_control(control, Some(&cancel)).await;
                }

                messages.push(assistant_msg);
                messages.push(tool_exec.tool_result);
                // skill_context / 媒体附件是本轮临时上下文（不落盘，id 保持 0）：留在本轮
                // 尾区，轮内压缩只动头区，模型可继续参考。
                if let Some(skill_context_msg) = tool_exec.skill_context_message {
                    messages.push(skill_context_msg);
                }
                if let Some(media_msg) = tool_exec.media_message {
                    if turn_provider.supports_multimodal() {
                        messages.push(media_msg);
                    } else {
                        tracing::info!("当前模型不支持多模态输入，跳过 read 工具返回的媒体附件");
                        messages.push(multimodal_unsupported_message());
                    }
                }
            }
        }

        // turn 收尾：本 turn 的成功副作用回执归档进会话账本。成功 / 拒绝 / 取消都
        // 归档——副作用已真实发生，下一 turn 的完成闸门核对历史动作声明要用。
        self.ledger_extend(&msg.channel, &msg.chat_id, run.effect_receipt_ledger());

        if !cancelled && !deferred_takeover && final_text.is_none() && llm_error.is_none() {
            llm_error = Some(format!(
                "达到 ReAct 迭代上限 {}，任务未通过完成验证。",
                self.opts.max_tool_iter
            ));
        }

        // 交付物补录（脚本/技能/工作流绕过 write/edit 的产物）：只看最终交付
        // 链接与已知输出目录里本轮内生成/修改的文件，且必须在授权根内。
        if !cancelled {
            if let (Some(text), Some(before)) =
                (final_text.as_deref(), output_snapshot_before.as_ref())
            {
                // 任务本地工作区只在当前 turn 线程有效：spawn 前捕获再传入后台。
                let turn_base_bg = match rclaw_tools::access::current_turn_workspace() {
                    rclaw_tools::access::TurnWorkspace::Project(cwd) => cwd,
                    rclaw_tools::access::TurnWorkspace::Storage => self.layout.base.clone(),
                    rclaw_tools::access::TurnWorkspace::Unavailable(_) => self.layout.base.clone(),
                };
                let (storage_root_bg, project_root_bg) = runtime_workspace_roots(&self.layout);
                let roots_bg = runtime_roots_list(storage_root_bg, project_root_bg);
                let session_bg = self.session.clone();
                let layout_bg = self.layout.clone();
                let channel_bg = msg.channel.clone();
                let chat_bg = msg.chat_id.clone();
                let text_bg = text.to_string();
                let before_bg = before.clone();
                // 补录在后台阻塞池完成，不阻塞本轮终态交付（写入/索引幂等）。
                tauri_rt_spawn_blocking(move || {
                    register_turn_document_outputs(
                        &session_bg,
                        &layout_bg,
                        turn_base_bg,
                        roots_bg,
                        &channel_bg,
                        &chat_bg,
                        turn_record_id,
                        &text_bg,
                        turn_started_ms,
                        &before_bg,
                    );
                });
            }
        }
        // 补录/扫描期间可能发生取消、会话删除重建或路由切换：交付前再复核一次。
        if !cancelled && !stale_session_discard {
            if cancel.is_cancelled() {
                cancelled = true;
            } else {
                let record_replaced = match turn_record_id {
                    Some(expected) => match self.session.session_row_id(&msg.channel, &msg.chat_id)
                    {
                        Ok(Some(actual)) => actual != expected,
                        Ok(None) => true,
                        Err(error) => {
                            // 临时数据库错误不等于会话被重建：照常走持久化/重试路径。
                            tracing::warn!("交付前复核会话记录失败（按未替换处理）: {error}");
                            false
                        }
                    },
                    None => false,
                };
                let route_changed = self.slash.as_ref().is_some_and(|slash| {
                    let current = slash.session_revision_of(&msg.channel, &msg.chat_id);
                    route_revision_for_request.is_some_and(|rev| rev != current)
                });
                if route_changed {
                    // 路由已切换：仍可交付既有回复，但不得再自动清除目标/确认达成。
                    goal_met_snapshot = None;
                    goal_met_summary = None;
                    tracing::info!("交付前发现路由切换，交付既有回复但不自动清除目标");
                }
                if record_replaced {
                    stale_session_discard = true;
                    final_text = None;
                    tracing::info!("交付前复核发现会话记录被替换，丢弃本轮旧交付");
                }
            }
        }

        // 终局形态派生（codex 设计评审 Fix5）：交付与记账的单一事实来源。
        let terminal_kind = if final_text.is_some() && !warned_delivery {
            TerminalKind::Supported
        } else if final_text.is_some() {
            TerminalKind::Unverified
        } else {
            TerminalKind::Rejected
        };

        // ---- 统一清理：取消 / 正常 / 异常在此分叉 ----
        if cancelled {
            // 取消：绝不保存半截 LLM 输出。工具执行被打断时，B1（ADR-0004）把
            // assistant(tool_calls) 与 aborted 占位结果补写为一条【闭合】工具链
            // ——模型下轮知道哪些调用没有结果、不会重复已做的工作；
            // 其余情况不留任何未闭合链。
            // Layer 5：被打断前已完成的文件写入照样落 checkpoint（文件已改，回滚点不能
            // 因取消丢失；cron turn 同理）。前台路径优先与中断工具链同事务落库、锚到
            // aborted 占位结果——否则这批写入 anchor 为 NULL，`/fork <id> files` 按消息回滚
            // 时无法归属、不会被撤销；只有没有可闭合的链（模型纯文本阶段被取消但工具已写
            // 过文件的边角）或事务失败才退回独立落库。
            let mut checkpoints =
                rewind::into_records(std::mem::take(&mut state.pending_file_checkpoints));
            if !is_cron {
                if let Some((iter_no, assistant_msg)) = interrupted_chain.take() {
                    let ids = assistant_msg
                        .content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if !ids.is_empty() {
                        let carrier = rclaw_store::synthesize_aborted_tool_results(&ids);
                        // 侧表记 aborted：面板回放时这批显示「已中断」而不是「完成」/「失败」。
                        let call_metas = ids
                            .iter()
                            .map(|id| rclaw_store::ToolCallMetaRecord::aborted(id.clone()))
                            .collect::<Vec<_>>();
                        let interrupted_result = match turn_record_id {
                            Some(record_id) => self.session.append_tool_chain_full_conditioned(
                                &msg.channel,
                                &msg.chat_id,
                                record_id,
                                &assistant_msg,
                                &carrier,
                                checkpoint_group_id,
                                &checkpoints,
                                &call_metas,
                            ),
                            None => Err(rclaw_store::StoreError::Other(
                                "缺少会话记录身份，中断工具链不写入".to_string(),
                            )),
                        };
                        match interrupted_result {
                            Ok((assistant_id, _)) => {
                                own_writes.record(assistant_id);
                                checkpoints.clear();
                                // 面板直播：中断批次闭合落库后补一次结束事件（全为 aborted
                                // 占位），直播条目由此盖上行 id——取消确认先于清理出站、
                                // 没有这一步该条目要等下一轮增量才能展开懒加载。令牌已
                                // 触发，投递不再看它。
                                if let Some(control) = self.observe_tool_calls_finished(
                                    &msg,
                                    iter_no,
                                    Some(assistant_id),
                                    &carrier,
                                    &call_metas,
                                ) {
                                    self.deliver_control(control, None).await;
                                }
                            }
                            Err(e) => tracing::warn!("中断工具链持久化失败: {e}"),
                        }
                    }
                }
            }
            rewind::flush_records_conditioned(
                &self.session,
                &msg.channel,
                &msg.chat_id,
                turn_record_id,
                checkpoint_group_id,
                &checkpoints,
            );
            if !is_cron {
                // 写一条简短 assistant 确认，保证会话历史可回放、合法（user 之后有 assistant）。
                // 模型元数据与确认行同一事务落库：面板时间后显示「这轮停在哪个模型」。
                let confirm = Message::plain(Role::Assistant, "（已停止当前任务）");
                let model_meta = turn_model_meta(
                    &turn_provider,
                    turn_executed_web_search(&messages, turn_start),
                );
                let confirm_appended = match turn_record_id {
                    Some(record_id) => self.session.append_conditioned_with_meta_model(
                        &msg.channel,
                        &msg.chat_id,
                        record_id,
                        &confirm,
                        None,
                        model_meta.as_ref(),
                    ),
                    None => Err(rclaw_store::StoreError::Other(
                        "缺少会话记录身份，取消确认不写入".to_string(),
                    )),
                };
                if let Ok(id) = &confirm_appended {
                    own_writes.record(*id);
                }
                if let Err(e) = confirm_appended {
                    tracing::warn!("取消确认持久化失败: {e}");
                }
            }
            // 路由层对 /cancel 已即时回送确认，这里不再重复 push outbound，避免刷屏。
            // 交接等待方按「取消」收尾，而不是挂到超时。仅 Agent 来源：用户 turn 的
            // 取消与交接等待无关（交接消息会被延迟重路由成自己的 Agent turn）。
            if let Some(router) = &self.bot_router {
                router.notify(
                    &msg.channel,
                    &msg.chat_id,
                    msg.handoff_id(),
                    crate::bots::HandoffOutcome::Cancelled,
                );
            }
        } else if deferred_takeover {
            // 最后一次迭代收到新用户输入：旧候选/审计作废，输入已进入
            // deferred_messages 交路由层下一轮处理，这里不发送错误兜底。
            tracing::info!("最后迭代收到用户补充，旧回复不交付，转下一轮处理");
        } else if let Some(text) = final_text.filter(|t| !t.is_empty()) {
            // 正常结束：持久化最终 assistant + 推送 outbound（与旧 handle_turn 一致）。
            let reply_text = if is_cron {
                // Unverified（警告投递）轮不打 ✅ 成功符（codex r9）；Supported 但正文
                // 附带运行时披露块（尚未确认完成的工具调用）同样不打 ✅——披露块明写
                // 「核实前不要描述为已完成」，状态符不能与之相左。
                cron_report(
                    &msg,
                    &text,
                    terminal_kind == TerminalKind::Supported && !disclosed_delivery,
                )
            } else {
                text.clone()
            };
            let mut final_persisted_ok = false;
            let mut persist_failure: Option<(Option<String>, String)> = None;
            if !is_cron {
                let mut final_msg = if had_tool_iter {
                    // 结构化（含 reasoning），满足思考模式跨轮回传。
                    let mut blocks = vec![ContentBlock::text(text.clone())];
                    if let Some(r) = &final_reasoning {
                        blocks.push(ContentBlock::reasoning(r));
                    }
                    Message {
                        id: 0,
                        role: Role::Assistant,
                        content: blocks,
                        tool_call_id: None,
                        ts: 0,
                    }
                } else {
                    Message::plain(Role::Assistant, &text)
                };
                let assistant_meta = (msg.source() == MessageSource::User)
                    .then(rclaw_store::web_store::MessageMeta::assistant_chat);
                // 模型元数据（provider/模型/档位/是否联网）与最终回复**同一事务**
                // 落侧表：会话面板在时间标签后渲染。分开写会被并发增量读取的游标
                // 甩掉（行已消费、侧表晚到就永远补不回来）。
                let model_meta = turn_model_meta(
                    &turn_provider,
                    turn_executed_web_search(&messages, turn_start),
                );
                let meta_kind = assistant_meta.as_ref().map(|_| "assistant_chat");
                let tail_before_final_append = self
                    .session
                    .session_tail_message_id(&msg.channel, &msg.chat_id)
                    .unwrap_or(0);
                let appended = match turn_record_id {
                    Some(record_id) => self
                        .session
                        .append_conditioned_with_meta_model_and_stage_rows(
                            &msg.channel,
                            &msg.chat_id,
                            record_id,
                            &final_msg,
                            meta_kind,
                            model_meta.as_ref(),
                            &goal_progress.stage_row_ids,
                        ),
                    None => Err(rclaw_store::StoreError::Other(
                        "缺少会话记录身份，最终回复不写入".to_string(),
                    )),
                };
                match appended {
                    Ok(id) => {
                        final_msg.id = id;
                        own_writes.record(id);
                        final_persisted_ok = true;
                        // 聚合交付与阶段行隐藏标记在同一事务提交完成。
                        goal_progress.stage_row_ids.clear();
                    }
                    Err(e) => {
                        let record_changed = e.to_string().contains("会话记录已变化")
                            || e.to_string().contains("缺少会话记录身份");
                        if record_changed {
                            // 会话已删除/重建：旧候选不得写进新会话，也不得投递。
                            stale_session_discard = true;
                            tracing::warn!("最终回复所属会话记录已变化，丢弃本轮交付: {e}");
                        } else {
                            // 「未保存」提示：原样保存最终回复消息供幂等重试写入（不重放
                            // 模型/工具）；含模型/来源元数据，重试按原样恢复。
                            let retry_key = save_pending_unsaved(
                                &self.session,
                                &msg.channel,
                                &msg.chat_id,
                                turn_record_id,
                                false,
                                "assistant",
                                &final_msg,
                                "assistant_append_failed",
                                msg.client_ref(),
                                meta_kind,
                                model_meta.as_ref(),
                                tail_before_final_append,
                                pending_clear_epoch,
                                pending_clear_generation,
                                &goal_progress.stage_row_ids,
                            );
                            tracing::warn!(
                                session_record = ?turn_record_id,
                                first_id = final_msg.id,
                                last_id = final_msg.id,
                                count = 1usize,
                                reason = "assistant_append_failed",
                                has_retry_key = retry_key.is_some(),
                                "最终回复持久化失败（正文不记录）: {e}"
                            );
                            persist_failure = Some((retry_key, "assistant".to_string()));
                        }
                    }
                }
                messages.push(final_msg);
            }
            completed_successfully = terminal_kind == TerminalKind::Supported;
            // Unverified（警告投递）与 Rejected 同样按失败记账：技能结果与失败
            // 信号（llm_error 仍携带原因）不做成功记功。

            // /goal 阶段审计判定 met 后的条件清除（docs/goal-stage-continuation.md）：
            // 仅在终态 Supported、无运行时披露、非 cron、最终回复成功落库，且在
            // 同一事务里复核会话行身份 + 目标原值 + 本地代次仍匹配时删除目标；
            // 实际删掉才发清除回执（intermediate，避免误解除忙碌态）。
            if let Some(snapshot) = goal_met_snapshot.take() {
                let route_ok = match self.slash.as_ref() {
                    Some(slash) => {
                        route_revision_for_request
                            == Some(slash.session_revision_of(&msg.channel, &msg.chat_id))
                    }
                    None => route_revision_for_request.is_none(),
                };
                let allowed = terminal_kind == TerminalKind::Supported
                    && !disclosed_delivery
                    && !is_cron
                    && final_persisted_ok
                    && route_ok;
                if allowed {
                    let key = Self::goal_key(&msg.channel, &msg.chat_id);
                    let expected = serde_json::json!({
                        "objective": snapshot.objective,
                        "created_at": snapshot.created_at,
                    });
                    let gen_key = Self::goal_generation_key(&msg.channel, &msg.chat_id);
                    match self.session.journal().kv_delete_if_session_goal(
                        &key,
                        &expected,
                        &msg.channel,
                        &msg.chat_id,
                        turn_record_id,
                        &gen_key,
                        snapshot.generation,
                    ) {
                        Ok(true) => {
                            self.clear_goal_confirmation(&msg.channel, &msg.chat_id);
                            let summary = goal_met_summary.take().unwrap_or_default();
                            let receipt = if summary.is_empty() {
                                "🎯 会话目标已达成（阶段审计确认），goal 已自动清除。".to_string()
                            } else {
                                format!(
                                    "🎯 会话目标已达成（阶段审计确认：{summary}），goal 已自动清除。"
                                )
                            };
                            // 自动清除通知不是命令终态回执：不带 client_ref，避免
                            // 前端提前解除忙碌态/放行排队。
                            let receipt_msg =
                                BusMessage::new(msg.channel.clone(), msg.chat_id.clone(), receipt)
                                    .with_intermediate();
                            let _ = self.outbound_tx.send(receipt_msg).await;
                        }
                        Ok(false) => {
                            tracing::debug!(
                                "目标审计通过，但目标已被更换/清除或会话已重建（不清除）"
                            );
                        }
                        Err(e) => {
                            tracing::warn!("目标满足清除条件但清除失败（目标保留）: {e}");
                        }
                    }
                } else {
                    tracing::info!(
                        persisted = final_persisted_ok,
                        disclosed = disclosed_delivery,
                        "目标判定达成但收尾条件不允许自动清除（目标保留）"
                    );
                }
            }

            // 生命周期观察者：终局（成功形态）即将交付——CLI 直写 stdout 与 outbound 投递
            // 两条路都算终局。会话已重建时旧候选直接丢弃（不写 session、不投递）。
            if stale_session_discard {
                tracing::info!("会话记录已变化，跳过最终回复交付");
            } else {
                self.observe_terminal(&msg, &reply_text);
                // CLI 的 streaming provider 输出经过完成门禁缓冲；验证通过后才一次性写 stdout。
                // 非 CLI 通道仍经 outbound 投递。
                let skip_outbound = self.opts.stream_enabled && cli;
                if skip_outbound {
                    let mut out = std::io::stdout();
                    let _ = out.write_all(reply_text.as_bytes());
                    let _ = out.write_all(b"\n");
                    let _ = out.write_all(b"> ");
                    let _ = out.flush();
                } else {
                    tracing::info!(
                        channel = %msg.channel,
                        chat_id = %msg.chat_id,
                        bytes = reply_text.len(),
                        "最终回复已写入 outbound（后续投递由通道转发链负责）"
                    );
                    let mut final_msg =
                        BusMessage::new(msg.channel.clone(), msg.chat_id.clone(), reply_text);
                    // 终态回执带原提交的 client_ref（r7 P1）：同键换代后送达的旧轮次
                    // 终态，前端按代次过滤丢弃，不再被误当当前提交解除忙碌/结算工具。
                    if let Some(client_ref) = msg.client_ref() {
                        final_msg = final_msg.with_client_ref(client_ref.to_string());
                    }
                    if let Some((retry_key, role)) = persist_failure.take() {
                        final_msg = final_msg.with_persist_failure(retry_key, &role);
                    }
                    let _ = self.outbound_tx.send(final_msg).await;
                }
                // 终局已投递：此后（外壳清理完成前）到达的命令按空闲会话回复，不标
                // intermediate——桌面端为该命令重新置位的忙碌态需要这条普通回复来解除。
                self.mark_final_delivered_if_same(&TurnKey::from_msg(&msg), &event_tx);
                // 交接回执：按 Agent 消息的关联 id 配给等待方（用户 turn 的回复
                // 不属于任何交接，跳过——否则会顶掉排队中交接的答案）。
                if let Some(router) = &self.bot_router {
                    router.notify(
                        &msg.channel,
                        &msg.chat_id,
                        msg.handoff_id(),
                        crate::bots::HandoffOutcome::Replied(text),
                    );
                }
            }
        } else {
            // 空 / 错误回复。LLM 调用失败时回送详细错误（重试耗尽 / 流式中断）；
            // LLM 成功但返回空文本时（llm_error 为 None）回送兜底文案。
            let body = llm_error
                .clone()
                .unwrap_or_else(|| "Sorry, I encountered an error.".to_string());
            let body = if !goal_progress.stage_bodies.is_empty() {
                goal_append_stage_bodies(&body, &goal_progress.stage_bodies)
            } else {
                body
            };
            let body = if is_cron {
                cron_report(&msg, &body, false)
            } else {
                body
            };
            if stale_session_discard {
                tracing::info!("会话记录已变化，跳过失败终局交付");
            } else {
                // 生命周期观察者：终局（失败形态）即将交付。
                self.observe_terminal(&msg, &body);
                let _ = self
                    .outbound_tx
                    .send(final_reply_msg(&msg, body.clone()))
                    .await;
                // 终局（失败形态）已投递：同成功分支——之后的命令回复不标 intermediate。
                self.mark_final_delivered_if_same(&TurnKey::from_msg(&msg), &event_tx);
                if let Some(router) = &self.bot_router {
                    router.notify(
                        &msg.channel,
                        &msg.chat_id,
                        msg.handoff_id(),
                        crate::bots::HandoffOutcome::Failed(body),
                    );
                }
            }
        }

        // ---- 技能结果记账与自进化信号（确定性，零 LLM 成本） ----
        //
        // 归因口径：本轮读取过入口（read SKILL.md）的顶层技能，按整轮最终成败记一次
        // outcome（供可靠性标注与 Curator 提前归档）；失败轮与用户纠正语气另记信号，
        // 供后台 review fork 优先消费（信号驱动进化，替代按节奏盲扫）。取消轮中性，不记账。
        {
            let used_skills: Vec<String> = state
                .announced_skill_paths
                .iter()
                .filter_map(|path| top_level_skill_name(&self.layout, path))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            if !used_skills.is_empty() && !cancelled {
                let usage = SkillUsageStore::new(self.layout.skills_dir.clone());
                for skill in &used_skills {
                    if let Err(error) = usage.record_outcome(skill, completed_successfully) {
                        tracing::warn!(skill = skill, %error, "技能结果记账失败");
                    }
                }
            }
            let source = format!("{}:{}", msg.channel, msg.chat_id);
            if !completed_successfully && !cancelled {
                if let Some(error) = &llm_error {
                    rclaw_tools::record_signal(
                        &self.layout.skills_dir,
                        rclaw_tools::classify_failure_signal(error),
                        &used_skills,
                        error,
                        &source,
                    );
                }
            } else if completed_successfully
                && msg.source() == MessageSource::User
                && rclaw_tools::looks_like_user_correction(&msg.content)
            {
                // 纠正语气出现在【成功收尾】的轮：上一轮行为被用户否定，经验应落进
                // 技能。归因到本轮实际读取的技能（纠正轮通常会重读涉事技能）。
                rclaw_tools::record_signal(
                    &self.layout.skills_dir,
                    "user_correction",
                    &used_skills,
                    &msg.content,
                    &source,
                );
            }
        }

        // Bot Mode：bot 会话（用户直聊与队友交接都算该 bot 的真实轮次）的记忆评审
        // 写 bot 自己的记忆（ReviewLifecycle 内部解析 persona）；技能进化保持主
        // persona 专属（技能库共享，ADR-0006）。
        if completed_successfully
            && matches!(msg.source(), MessageSource::User | MessageSource::Agent)
        {
            self.reviews.post_turn(
                msg.clone(),
                messages.clone(),
                react_iters,
                state.skill_manage_succeeded,
                state.memory_write_succeeded,
            );
        }

        // 目标阶段审计统计：只记次数 / 耗时 / 暂停类别，不记录目标正文。
        if goal_progress.audit_count > 0 {
            tracing::info!(
                audit_count = goal_progress.audit_count,
                audit_total_ms = goal_progress.audit_total_ms,
                pause_reason = ?goal_progress.pause_reason,
                "目标阶段审计汇总"
            );
        }

        // 返回未在安全点处理掉的插队输入，交上层重新路由为新 turn。
        deferred_messages.extend(drain_leftovers(&mut event_rx));
        deferred_messages
    }

    /// 执行 outcome 里的全部工具调用，组装成 user(tool_result) 消息（迁移自旧 handle_turn）。
    #[cfg_attr(not(test), allow(dead_code))]
    async fn execute_tools(
        &self,
        outcome: &rclaw_core::ChatOutcome,
        msg: &BusMessage,
        state: &mut TurnState,
        catalog: &SkillCatalog,
    ) -> ToolExecutionMessages {
        self.execute_tools_with_witness(outcome, msg, state, catalog, None)
            .await
    }

    async fn execute_tools_with_witness(
        &self,
        outcome: &rclaw_core::ChatOutcome,
        msg: &BusMessage,
        state: &mut TurnState,
        catalog: &SkillCatalog,
        continuation_witness: Option<&(GoalSnapshot, Option<u64>, Option<i64>)>,
    ) -> ToolExecutionMessages {
        let witness_guard: Option<WitnessGuard> =
            continuation_witness.map(|(snapshot, route, record)| {
                let session = self.session.clone();
                let slash = self.slash.clone();
                let channel = msg.channel.clone();
                let chat_id = msg.chat_id.clone();
                let snapshot = snapshot.clone();
                let route = *route;
                let record = *record;
                Arc::new(move || {
                    let now_snapshot =
                        Self::goal_snapshot_at(&session.journal(), &channel, &chat_id);
                    let now_route = slash
                        .as_ref()
                        .map(|slash| slash.session_revision_of(&channel, &chat_id));
                    let now_record = session.session_row_id(&channel, &chat_id).ok().flatten();
                    now_snapshot.as_ref() == Some(&snapshot)
                        && now_route == route
                        && now_record == record
                }) as WitnessGuard
            });
        execute_tool_batch(
            outcome,
            ToolExecutionContext {
                registry: &self.tools,
                layout: &self.layout,
                channels: &self.channels,
                state,
                catalog,
                policy: ToolExecutionPolicy::Foreground {
                    message: msg,
                    outbound: &self.outbound_tx,
                    send_working_status: self.opts.send_working_status,
                },
                spill: crate::turn::artifact::ToolResultSpill::from_options(&self.opts),
                witness_guard,
            },
        )
        .await
    }

    #[cfg(test)]
    async fn run_post_turn_review(
        &self,
        msg: &BusMessage,
        messages: &[Message],
        auto_memory: bool,
        auto_evolve: bool,
    ) {
        self.reviews
            .run_post_turn_review(msg, messages, auto_memory, auto_evolve, None)
            .await;
    }

    #[cfg(test)]
    async fn announce_skill_invocations(
        &self,
        msg: &BusMessage,
        tool_calls: &[rclaw_core::ToolCall],
        catalog: &SkillCatalog,
        announced_skill_paths: &mut HashSet<PathBuf>,
    ) -> Vec<SkillInvocation> {
        tool_execution::announce_skill_invocations(
            &ToolExecutionPolicy::Foreground {
                message: msg,
                outbound: &self.outbound_tx,
                send_working_status: self.opts.send_working_status,
            },
            &self.channels,
            tool_calls,
            catalog,
            announced_skill_paths,
        )
        .await
    }
}

/// 判断当前 turn 已激活的动态入口是否被 Manifest 明确声明为媒体发布器。
pub(crate) fn top_level_skill_name(layout: &Layout, skill_path: &Path) -> Option<String> {
    let canonical_root = layout.skills_dir.canonicalize().ok()?;
    let canonical_path = skill_path.canonicalize().ok()?;
    let relative = canonical_path.strip_prefix(canonical_root).ok()?;
    let mut components = relative.components();
    let name = components.next()?.as_os_str().to_str()?;
    (components.next().is_some()).then(|| name.to_string())
}

// ===========================================================================
// 测试
// ===========================================================================
#[cfg(test)]
mod tests;
