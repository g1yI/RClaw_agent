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
use rclaw_store::session::{SessionGoal, SessionStore};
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
    ToolExecutionContext, ToolExecutionPolicy, ToolMetadataSink, WitnessGuard,
};

mod compression;
mod in_turn;
mod output;
pub(crate) mod request_budget;
pub mod usage;
pub(crate) use in_turn::error_indicates_context_exceeded;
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
mod goal_checkpoint;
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
        "read" | "list" | "grep" | "glob" | "delete" => {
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

impl From<SessionGoal> for GoalSnapshot {
    fn from(goal: SessionGoal) -> Self {
        Self {
            objective: goal.objective,
            created_at: goal.created_at,
            generation: goal.generation,
        }
    }
}

impl GoalSnapshot {
    fn for_message(goal: Option<SessionGoal>, msg: &BusMessage) -> Option<Self> {
        // 延期重投仍按提交时的目标归档。期间用户可能在目标栏编辑、暂停或删除。
        if let Some(generation) = msg.interjected_goal() {
            return goal
                .filter(|goal| Some(goal.generation) == generation)
                .map(Self::from);
        }
        let submitted = if msg.content != msg.display_content() {
            commands::goal_replacement_objective(msg.display_content())
        } else {
            None
        };
        // 已提交的 /goal 即使在消费前被暂停，工具回执也归属于它。普通输入只绑定活动目标。
        goal.filter(|goal| match submitted {
            Some(text) => goal.objective == text,
            None => goal.paused_at.is_none(),
        })
        .map(Self::from)
    }
}

/// 目标重验证三态（codex R10 #48）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoalSnapshotRevalidation {
    Valid,
    Changed,
    Unknown,
}

/// 内存中的有效确认策略：持久化失败时仍保留正确策略，并标记持久化状态不确定
/// 以阻止自动续跑（避免写失败/读失败静默放宽确认要求）。
#[derive(Debug, Clone)]
struct GoalConfirmationMemory {
    snapshot: GoalSnapshot,
    required: bool,
    persistence_uncertain: bool,
    /// 持久化读取失败且尚未被明确用户指令覆盖：此时的 required 只是保守
    /// fallback，不得写回数据库覆盖未知的既有策略。
    read_unresolved: bool,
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
    /// Previous turn only. Never copied into this turn's evidence or authorization.
    previous_stage: Option<goal_checkpoint::Checkpoint>,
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

    /// 新进展只认三类独立事实：新的成功副作用回执（必须与某个原始要求相关——
    /// codex R9 #30：无关成功回执不得解锁续跑）、与原始要求相关的证据条目里的
    /// 产物当前版本变化（首次见到或内容摘要变化）、或原始要求覆盖数增加。单纯
    /// 改写旧证据措辞不再制造新进展（否则同一产物/步骤能反复消耗自动推进预算）。
    fn has_new_progress(
        &self,
        decision: &GoalAuditDecision,
        layout: &Layout,
        run: &run::Run,
    ) -> bool {
        if run
            .successful_effect_receipts()
            .any(|(id, identity, effect)| {
                !self.seen_receipt_ids.contains(&id)
                    && self.receipt_relevant_to_objective(&identity, effect)
            })
        {
            return true;
        }
        for item in &decision.evidence {
            // codex R9 #30：工件版本变化只在证据条目本身与某个原始要求相关时
            // 才算新进展（无关条目首次点名既有文件不得解锁续跑）。
            if !self.objective.is_empty()
                && !goal_requirement_fragments(&self.objective)
                    .iter()
                    .any(|fragment| goal_text_covers_requirement(fragment, item))
            {
                continue;
            }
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
            if !merged.contains(item)
                && goal_claim_backed_by_evidence(&self.objective, item, &decision.evidence)
            {
                merged.push(item.clone());
            }
        }
        let new_covered = goal_completed_coverage_count(&self.objective, &merged);
        new_covered > old_covered
    }

    /// 成功副作用回执是否与某个原始要求相关（codex R9 #30）：要求点名产物时，
    /// 回执效果身份须命中其全部产物；要求无产物时按操作类别相交判定。目标为空
    /// （无目标上下文）时退回旧语义（回执即进展）。
    fn receipt_relevant_to_objective(
        &self,
        receipt_identity: &str,
        effect: Option<&run::ArtifactEffect>,
    ) -> bool {
        if self.objective.is_empty() {
            return true;
        }
        // codex R10 #40：回执必须被正向识别为匹配某条原始要求——无产物要求仍要求
        // 要求专属操作数（去动作词后的实质锚点）命中回执身份；回执没有任何可识别
        // 操作类别时不得当作「匹配任意操作」；空回执/无关副作用不能推进目标。
        // 首行是实际执行的工具，后面的路径、查询等操作数不能授予动作类别。
        let receipt_ops = goal_operation_categories(receipt_identity.lines().next().unwrap_or(""));
        let receipt_anchors = goal_evidence_anchors(receipt_identity);
        let receipt_anchor_tokens = goal_anchor_token_set(&receipt_anchors);
        goal_requirement_fragments(&self.objective)
            .iter()
            .any(|fragment| {
                let artifacts = goal_artifact_tokens(fragment);
                let substantive = goal_substantive_requirement_anchors(fragment);
                let fragment_ops = goal_operation_categories(fragment);
                let artifacts_ok = if !artifacts.is_empty() {
                    artifacts.iter().all(|token| match effect {
                        Some(effect) => effect.matches_artifact(token),
                        None => goal_contains_artifact(receipt_identity, token),
                    })
                } else if !substantive.is_empty() {
                    substantive.iter().all(|anchor| {
                        goal_substantive_anchor_covered(anchor, &receipt_anchor_tokens)
                    })
                } else {
                    true
                };
                artifacts_ok
                    && (!artifacts.is_empty() || !substantive.is_empty())
                    && !fragment_ops.is_empty()
                    && fragment_ops.iter().all(|op| receipt_ops.contains(*op))
                    && goal_text_names_destinations(
                        receipt_identity,
                        &goal_destination_recipients(fragment, &artifacts),
                    )
            })
    }

    fn record_observed_state(
        &mut self,
        decision: &GoalAuditDecision,
        layout: &Layout,
        run: &run::Run,
    ) {
        self.seen_receipt_ids
            .extend(run.successful_effect_receipts().map(|(id, _, _)| id));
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
            // 只剥尾部句读/路径分隔，保留开头点号（.env.json 等 dotfile 不能被改成 env.json）。
            let token = raw.trim_end_matches(['.', '-', '/']).to_string();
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

fn goal_quote_pair(open: char) -> Option<char> {
    match open {
        '"' => Some('"'),
        '\'' => Some('\''),
        '`' => Some('`'),
        '“' => Some('”'),
        '‘' => Some('’'),
        '「' => Some('」'),
        '《' => Some('》'),
        '【' => Some('】'),
        _ => None,
    }
}

/// 引号内部字符区间（半开区间）。用于保留/剔除被引用的文件名或状态文本。
fn goal_quoted_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let Some(close) = goal_quote_pair(chars[i]) else {
            i += 1;
            continue;
        };
        let open = chars[i];
        if open == '\'' && i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_') {
            // 英文撇号（don't / it's）不是引号边界。
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let mut end = None;
        while j < chars.len() {
            if chars[j] == close {
                if open == '\''
                    && j + 1 < chars.len()
                    && (chars[j + 1].is_alphanumeric() || chars[j + 1] == '_')
                {
                    j += 1;
                    continue;
                }
                end = Some(j);
                break;
            }
            j += 1;
        }
        if let Some(end) = end {
            if end > i + 1 {
                spans.push((i + 1, end));
            }
            i = end + 1;
        } else {
            i += 1;
        }
    }
    spans
}

fn goal_token_separator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\''
                | '`'
                | '“'
                | '”'
                | '‘'
                | '’'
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
}

/// 清理候选产物 token：只裁尾部句读，保留开头点号（`.env.json`）；剥离前缀/
/// 后缀中文动词（“生成 report.md”“report.md 已生成”）。不替换内部 `+`/`和`。
fn goal_clean_artifact_candidate(raw: &str) -> String {
    // 连写的「检查配置是否过期并生成报告.md」只从后续动作中提取产物。
    let raw = goal_question_followup(raw).map_or(raw, |(_, action)| action);
    let mut candidate = raw
        .trim()
        .trim_start_matches([',', ';', ':', '。', '；', '：'])
        .trim_end_matches(|c: char| {
            matches!(
                c,
                '.' | ',' | ';' | ':' | '。' | '；' | '：' | '!' | '?' | '！' | '？'
            )
        })
        .to_string();
    if candidate.is_empty() || candidate.contains("://") {
        return candidate;
    }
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
    candidate.trim().to_string()
}

/// 引号内产物 token（codex R7 #27 / R8 #28 / R10 #44）：整体已呈产物形态时**字面
/// 保留**整个引号内容——含空白的引号文件名（`"结果 报告.md"`、`"已生成 报告.md"`、
/// `"生成 报告.md"`）都不得被清理剥成 `报告.md`。引号内指令（`"删除 report.md"`，
/// 破坏性动词开头且不是文件名惯用前缀）不算操作数；连词拆分只对非引号上下文生效。
fn goal_quoted_artifact_candidate(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains("://") {
        return None;
    }
    if !trimmed.chars().any(char::is_whitespace) {
        // 无空格的字面文件名仍保留，生成类前缀后夹带的第二条指令除外。
        return (goal_looks_like_artifact(trimmed)
            && !(trimmed.contains('后') && goal_quoted_span_is_instruction(trimmed)))
        .then(|| trimmed.to_string());
    }
    if goal_looks_like_artifact(trimmed) && !goal_quoted_span_is_instruction(trimmed) {
        return Some(trimmed.to_string());
    }
    // 引号内容一旦不是（或是指令）就不做任何动词清理/改写——字面操作数不得被
    // 改写或抹掉（codex R10 #44）。
    None
}

/// 引号内容的起始动作动词（codex R10 #44）：只看修剪掉礼貌前缀后的句首
/// （中文动词前缀或首个英文词），文件名中间的 `生成` 不把 `报告生成.md` 误判成指令。
fn goal_quoted_leading_action_verb(trimmed: &str) -> Option<String> {
    let lower = trimmed.to_lowercase();
    let verbs = goal_action_verbs(&lower);
    if verbs.is_empty() {
        return None;
    }
    let mut probe = lower.as_str();
    for polite in ["请", "麻烦", "please ", "please"] {
        if let Some(rest) = probe.strip_prefix(polite) {
            probe = rest.trim_start();
            break;
        }
    }
    let first_ascii_word = probe
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|word| !word.is_empty())
        .unwrap_or("");
    for verb in verbs {
        if verb.is_ascii() {
            if first_ascii_word == verb {
                return Some(verb.to_string());
            }
        } else if probe.starts_with(verb) {
            return Some(verb.to_string());
        }
    }
    None
}

/// 引号内容是否为「引号内指令」（不是文件系统操作数，codex R10 #44）：句首动作
/// 动词且不是文件名本身的惯用前缀（`已生成 报告.md` / `生成 报告.md` 这类引号
/// 文件名仍按字面操作数保留；`报告生成.md` 一类文件名内嵌动词也不误判）。
fn goal_quoted_span_is_instruction(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    // 文件名惯用前缀（完成体或生成类动词开头）：按字面文件名识别，不视为指令。
    // codex R11 B2 #3：英文同类前缀一并纳入（`"generated report.md then delete
    // report.md"` 这类引号指令也要走良性前缀后的残余扫描）。
    const BENIGN_PREFIXES: &[&str] = &[
        "已生成",
        "已经生成",
        "已创建",
        "已经创建",
        "已完成",
        "已经完成",
        "已保存",
        "已经保存",
        "已输出",
        "已经写出",
        "已写入",
        "生成",
        "创建",
        "保存",
        "输出",
        "撰写",
        "编写",
        "写入",
        "起草",
        "导出",
        "generated",
        "created",
        "saved",
        "written",
        "output",
        "exported",
        "drafted",
        "produced",
    ];
    if let Some(prefix) = BENIGN_PREFIXES
        .iter()
        .find(|prefix| lower.starts_with(*prefix))
    {
        // codex R11 B2 #7：良性前缀后允许紧跟可选 `了`/空白（`生成了 a.md` 不把
        // `了` 留作残余）。
        let mut rest = lower[prefix.len()..].trim_start();
        if let Some(after_le) = rest.strip_prefix('了') {
            rest = after_le.trim_start();
        }
        // codex R11 B1 #3：良性前缀只豁免「整体是一个产物操作数」的引号内容——
        // 去掉前缀后若仍夹带其它动作动词或子句连接/分隔（`"生成 报告.md 然后删除
        // 报告.md"`），整体仍是引号内指令，不能被当字面文件名保留。
        return goal_quoted_rest_is_instruction(rest);
    }
    if goal_quoted_leading_action_verb(trimmed).is_some()
        || lower
            .split_once(char::is_whitespace)
            .is_some_and(|(first, _)| {
                first.is_ascii() && goal_quoted_token_has_destructive_action(first)
            })
    {
        return true;
    }
    // 句首不是动作动词：即使文件名内嵌动词也按引号操作数处理；只有句首是
    // 动作动词的引号短语（`删除 report.md` / `delete report.md`）才算引号指令。
    false
}

/// 良性前缀后按完整产物扫描，不能把「修改后报告.md」「及时修改.md」拆成动作。
/// 另有独立动作、粘连的删除/外发指令或产物间夹带动作时，整个引号都不能授权。
fn goal_quoted_rest_is_instruction(rest_lower: &str) -> bool {
    let mut seen_artifact = false;
    let mut modifier = false;
    for token in rest_lower
        .split(goal_token_separator)
        .filter(|s| !s.is_empty())
    {
        let candidate = goal_clean_artifact_candidate(token);
        if !candidate.contains("://") && goal_looks_like_artifact(&candidate) {
            // 「后」只看右侧动作。「和/及/与」可在文件名内部，不按单字拆词。
            if token.match_indices('后').any(|(pos, _)| {
                let after = &token[pos + '后'.len_utf8()..];
                goal_quoted_leading_action_verb(after).is_some()
                    || GOAL_QUOTED_DESTRUCTIVE_CJK
                        .iter()
                        .any(|verb| after.starts_with(verb))
            }) || goal_quoted_token_has_embedded_destructive(token)
            {
                return true;
            }
            // 第二个产物前粘连的删除、外发等动词仍是指令。修改、更新等
            // 文件名惯用前缀只有作为独立动词时才算动作。
            let trailing = token.trim_start_matches(['再', '并', '和', '及', '与']);
            if seen_artifact
                && GOAL_QUOTED_DESTRUCTIVE_CJK.iter().any(|&verb| {
                    !matches!(
                        verb,
                        "修改" | "更新" | "编辑" | "写入" | "保存" | "创建" | "生成"
                    ) && trailing.starts_with(verb)
                })
            {
                return true;
            }
            seen_artifact = true;
            continue;
        }
        if goal_quoted_token_has_destructive_action(token) {
            return true;
        }
        if !goal_action_verbs(token).is_empty() || goal_quoted_token_has_extra_verb(token) {
            if seen_artifact {
                return true;
            }
            // 「测试 报告.md」「运行 日志.log」中的修饰词可保留。
            modifier = true;
        }
    }
    modifier && !seen_artifact
}

/// 词表外仍需按动作识别的补充词形（codex R11 B2 #3）。
fn goal_quoted_token_has_extra_verb(token_lower: &str) -> bool {
    const EXTRA_EN: &[&str] = &[
        "overwrite",
        "overwrites",
        "overwrote",
        "overwritten",
        "append",
        "appends",
        "appended",
        "modify",
        "modifies",
        "modified",
        "modifying",
        "exec",
    ];
    const EXTRA_CJK: &[&str] = &["删掉", "删去", "寄给", "发给", "追加", "写出"];
    let tokens: Vec<&str> = token_lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .collect();
    tokens.iter().any(|token| EXTRA_EN.contains(token))
        || EXTRA_CJK.iter().any(|verb| token_lower.contains(verb))
}

const GOAL_QUOTED_DESTRUCTIVE_CJK: &[&str] = &[
    "删除",
    "移除",
    "删掉",
    "删去",
    "发送",
    "发给",
    "寄给",
    "转发",
    "分享",
    "上传",
    "移动",
    "复制",
    "重命名",
    "覆盖",
    "追加",
    "修改",
    "编辑",
    "更新",
    "写入",
    "保存",
    "创建",
    "生成",
    "执行",
    "安装",
    "卸载",
    "下载",
    "导入",
];

/// 破坏性/外发动作判定（codex R11 B2 #3、#7）：文件名内嵌的普通动作词
/// （`总结报告.md`、`更新日志.md` 单产物）不据此判指令；只有破坏性/外发动作词
/// 出现在分隔后片段或与文件名粘连时才判指令。`运行` 作为文件名修饰词（`运行 日志.log`）
/// 不列入破坏性集合。
fn goal_quoted_token_has_destructive_action(token_lower: &str) -> bool {
    const DESTRUCTIVE_EN: &[&str] = &[
        "delete",
        "remove",
        "send",
        "share",
        "upload",
        "move",
        "copy",
        "rename",
        "overwrite",
        "append",
        "edit",
        "modify",
        "write",
        "save",
        "create",
        "run",
        "exec",
        "execute",
        "install",
        "uninstall",
        "download",
        "import",
        "generate",
        "deleted",
        "removed",
        "sent",
        "wrote",
        "written",
        "edited",
        "moved",
        "copied",
        "renamed",
        "created",
        "generated",
        "saved",
        "uploaded",
        "downloaded",
        "ran",
        "executed",
        "shared",
        "installed",
        "uninstalled",
        "imported",
    ];
    if GOAL_QUOTED_DESTRUCTIVE_CJK
        .iter()
        .any(|verb| token_lower.contains(verb))
    {
        return true;
    }
    let tokens: Vec<&str> = token_lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .collect();
    tokens.iter().any(|token| {
        DESTRUCTIVE_EN.contains(token)
            || matches!(
                *token,
                "overwrites"
                    | "overwrote"
                    | "overwritten"
                    | "appends"
                    | "appended"
                    | "modifies"
                    | "modified"
                    | "modifying"
                    | "exec"
            )
    })
}

/// 单个产物 token 内部夹着「产物片段 + 破坏性动作 + 产物片段」时（如
/// `报告.md删除报告.md`）仍判指令（codex R11 B2 #3）；单纯以动作词开头/含
/// 动作词的文件名词干（`修改说明.md` / `更新日志.md`）不算。
fn goal_quoted_token_has_embedded_destructive(token_lower: &str) -> bool {
    for &verb in GOAL_QUOTED_DESTRUCTIVE_CJK {
        let mut search = 0usize;
        while let Some(rel) = token_lower[search..].find(verb) {
            let pos = search + rel;
            if pos > 0 {
                let left = token_lower[..pos].trim();
                let right = token_lower[pos + verb.len()..].trim();
                let left_is_artifact = !left.is_empty()
                    && goal_looks_like_artifact(&goal_clean_artifact_candidate(left));
                let right_is_artifact = !right.is_empty()
                    && goal_looks_like_artifact(&goal_clean_artifact_candidate(right));
                if left_is_artifact && right_is_artifact {
                    return true;
                }
            }
            search = pos + verb.len().max(1);
        }
    }
    false
}

/// 产出 token 内被中文连词（以及/还有/和/及/与）隔开且两侧都是【完整】文件名
/// token 时拆成多个产物（`生成a.md和b.md` = 两个文件，codex R7 #27）；任一侧
/// 不完整则整体保留（`报告和总结.md`、`report+final.md` 仍是完整文件名）。
/// 引号内容不走本拆分（见 [`goal_quoted_artifact_candidate`]）。
fn goal_conjoined_artifact_parts(candidate: &str) -> Vec<String> {
    const CONJUNCTIONS: &[&str] = &["以及", "还有", "和", "及", "与"];
    let trimmed = candidate.trim();
    if trimmed.is_empty() || trimmed.contains("://") || !trimmed.chars().any(is_cjk_char) {
        return vec![candidate.to_string()];
    }
    for conj in CONJUNCTIONS {
        let mut search = 0usize;
        while let Some(rel) = trimmed[search..].find(conj) {
            let abs = search + rel;
            let conj_end = abs + conj.len();
            search = conj_end;
            if abs == 0 || conj_end >= trimmed.len() {
                continue;
            }
            let (left, right) = (&trimmed[..abs], &trimmed[conj_end..]);
            if !left.contains("://")
                && !right.contains("://")
                && goal_looks_like_artifact(left.trim())
                && goal_looks_like_artifact(right.trim())
            {
                let mut parts = goal_conjoined_artifact_parts(left);
                parts.extend(goal_conjoined_artifact_parts(right));
                return parts;
            }
        }
    }
    vec![candidate.to_string()]
}

/// 文本中产物 token 区间（引号内产物 + 非分隔符连续路径 token）。
/// 连词隔开的完整文件名 token 各自成段（codex R7 #27），中间的连词留在正文里。
fn goal_artifact_ranges(chars: &[char]) -> Vec<(usize, usize)> {
    let push_candidate = |ranges: &mut Vec<(usize, usize)>, base: usize, raw: &str| {
        let candidate = goal_clean_artifact_candidate(raw);
        if candidate.contains("://") {
            return;
        }
        for part in goal_conjoined_artifact_parts(&candidate) {
            if part.contains("://") || !goal_looks_like_artifact(&part) {
                continue;
            }
            if let Some(pos) = raw.find(part.as_str()) {
                let offset = raw[..pos].chars().count();
                let range_start = base + offset;
                let range_end = range_start + part.chars().count();
                if range_end > range_start {
                    ranges.push((range_start, range_end));
                }
            }
        }
        // 拆分失败且清理后整体像一个产物时，保底覆盖整个候选子串（沿用旧行为）。
        if !candidate.contains("://")
            && goal_looks_like_artifact(&candidate)
            && !ranges
                .iter()
                .any(|(start, end)| *start >= base && *end <= base + raw.chars().count())
        {
            if let Some(pos) = raw.find(candidate.as_str()) {
                let offset = raw[..pos].chars().count();
                let range_start = base + offset;
                let range_end = range_start + candidate.chars().count();
                if range_end > range_start {
                    ranges.push((range_start, range_end));
                }
            } else {
                let trimmed_chars = raw.trim_end_matches(|c: char| {
                    matches!(
                        c,
                        '.' | ',' | ';' | ':' | '。' | '；' | '：' | '!' | '?' | '！' | '？'
                    )
                });
                let range_end = base + trimmed_chars.chars().count();
                if range_end > base {
                    ranges.push((base, range_end));
                }
            }
        }
    };
    let quoted = goal_quoted_spans(chars);
    let mut ranges = Vec::new();
    for (start, end) in &quoted {
        let raw: String = chars[*start..*end].iter().collect();
        // 引号内文件名字面保留（codex R7 #27）。
        let Some(candidate) = goal_quoted_artifact_candidate(&raw) else {
            continue;
        };
        if let Some(pos) = raw.find(candidate.as_str()) {
            let offset = raw[..pos].chars().count();
            let range_start = *start + offset;
            let range_end = range_start + candidate.chars().count();
            if range_end > range_start {
                ranges.push((range_start, range_end));
            }
        } else {
            ranges.push((*start, *end));
        }
    }
    let in_quoted = |idx: usize| quoted.iter().any(|(s, e)| idx >= *s && idx < *e);
    let mut i = 0usize;
    while i < chars.len() {
        if in_quoted(i) || goal_token_separator(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && !in_quoted(i) && !goal_token_separator(chars[i]) {
            i += 1;
        }
        let raw: String = chars[start..i].iter().collect();
        // 只保护真正的产物子串：前缀/后缀中文动词（“生成 report.md”“report.md 已生成”）
        // 必须留在正文里供动作分类识别。
        push_candidate(&mut ranges, start, &raw);
    }
    ranges.sort();
    ranges
}

/// 需求拆分时需要整体保留的区间：所有引号内容 + 产物 token。
fn goal_protected_requirement_ranges(chars: &[char]) -> Vec<(usize, usize)> {
    let mut ranges = goal_quoted_spans(chars);
    ranges.extend(goal_artifact_ranges(chars));
    ranges.sort();
    ranges
}

fn goal_artifact_tokens(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let quoted = goal_quoted_spans(&chars);
    let mut out = Vec::new();
    for (start, end) in &quoted {
        let raw: String = chars[*start..*end].iter().collect();
        // 引号内文件名字面保留（codex R7 #27），不做连词拆分。
        if let Some(candidate) = goal_quoted_artifact_candidate(&raw) {
            out.push(candidate);
        }
    }
    let in_quoted = |idx: usize| quoted.iter().any(|(s, e)| idx >= *s && idx < *e);
    let mut i = 0usize;
    while i < chars.len() {
        if in_quoted(i) || goal_token_separator(chars[i]) {
            i += 1;
            continue;
        }
        let begin = i;
        while i < chars.len() && !in_quoted(i) && !goal_token_separator(chars[i]) {
            i += 1;
        }
        let raw: String = chars[begin..i].iter().collect();
        let candidate = goal_clean_artifact_candidate(&raw);
        if candidate.contains("://") {
            continue;
        }
        // 连词隔开的完整文件名 token 各自成产物（codex R7 #27）。
        for part in goal_conjoined_artifact_parts(&candidate) {
            if !part.contains("://") && goal_looks_like_artifact(&part) {
                out.push(part);
            }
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
    let file_part = token.rsplit(['/', '\\']).next().unwrap_or(token);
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

/// 正文按完整路径匹配。绝对路径回执由结构化元数据补充工作区相对路径。
fn goal_contains_artifact(haystack: &str, token: &str) -> bool {
    let key = run::normalize_artifact_path(token);
    !key.is_empty()
        && (run::artifact_token_mentioned(haystack, token)
            || goal_artifact_tokens(haystack)
                .iter()
                .any(|path| run::normalize_artifact_path(path) == key))
}

/// 产物存在性核查的三态（codex R9 #32）：`Existing` = 文件在册（版本/事实可得）；
/// `ConfirmedAbsent` = 逐段校验成功走到最终段且对象确认不存在（父目录全部为真实
/// 目录、最终段 NotFound）；`Failed` = 权限错误 / 工作区不可用 / 重定向 / 目录占用
/// / hash 失败等检查失败——不得当「确认不存在」（删除型目标要求前者）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum GoalArtifactPresence {
    Existing(String, i64, i64),
    ConfirmedAbsent,
    Failed,
}

/// 按授权根顺序逐段校验父组件后核查最终对象（先 symlink_metadata 完整路径会
/// 在拒绝前触发越界/网络重定向查找）；区分「确认不存在」与「检查失败」。
fn goal_artifact_presence(token: &str, layout: &Layout) -> GoalArtifactPresence {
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
        return GoalArtifactPresence::Failed;
    }
    let Some(components) = path
        .components()
        .map(|component| match component {
            std::path::Component::Normal(segment) => Some(segment),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return GoalArtifactPresence::Failed;
    };
    if components.is_empty() {
        return GoalArtifactPresence::Failed;
    }
    // 证据只按本轮实际产出工作区核验：项目轮里缺失的文件不能回退到存储根同名文件，
    // 工作区不可用时判为检查失败（不是确认不存在）。codex R10 #42：接受后代缺席之前
    // 必须先验证工作区根仍存在且身份一致——项目根被改名/不可用时 canonicalize
    // 失败不得回退原路径，否则首次子查找的 NotFound 会被误判为 ConfirmedAbsent。
    let roots: Vec<PathBuf> = match rclaw_tools::access::current_turn_workspace() {
        rclaw_tools::access::TurnWorkspace::Project(cwd) => {
            let Ok(canon) = std::fs::canonicalize(&cwd) else {
                return GoalArtifactPresence::Failed;
            };
            if !physical_dir_matches_recorded(&cwd.to_string_lossy(), &canon) {
                return GoalArtifactPresence::Failed;
            }
            vec![canon]
        }
        rclaw_tools::access::TurnWorkspace::Storage => {
            let Ok(canon) = std::fs::canonicalize(&layout.base) else {
                return GoalArtifactPresence::Failed;
            };
            vec![canon]
        }
        rclaw_tools::access::TurnWorkspace::Unavailable(_) => {
            return GoalArtifactPresence::Failed;
        }
    };
    for root in roots {
        let Ok(root_meta) = std::fs::symlink_metadata(&root) else {
            return GoalArtifactPresence::Failed;
        };
        if !root_meta.is_dir() || runtime_is_redirect_meta(&root_meta) {
            return GoalArtifactPresence::Failed;
        }
        let mut cur = root.clone();
        for (index, segment) in components.iter().enumerate() {
            cur.push(segment);
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if runtime_is_redirect_meta(&meta) {
                        // 重定向跳转：无法核验，按检查失败处理。
                        return GoalArtifactPresence::Failed;
                    }
                    if index + 1 < components.len() {
                        if !meta.is_dir() {
                            // 中间段被文件占用：最终对象不可能存在，但命名空间被
                            // 占用即非「干净缺席」——按检查失败保守处理。
                            return GoalArtifactPresence::Failed;
                        }
                    } else if meta.is_file() {
                        return match rclaw_store::document::file_version_and_facts(&cur) {
                            Ok((version, size, modified_at)) => {
                                GoalArtifactPresence::Existing(version, size, modified_at)
                            }
                            // hash 失败：事实不可得，检查失败。
                            Err(_) => GoalArtifactPresence::Failed,
                        };
                    } else {
                        // 最终段是目录/其它类型（如删除后被目录重建）：无法确认
                        // 原产物缺席（codex R9 #32），按检查失败处理。
                        return GoalArtifactPresence::Failed;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // 之前各段都已真实核验为目录；该段（含最终段）确认不存在，
                    // 其下对象不可能存在 ⇒ 干净缺席。
                    return GoalArtifactPresence::ConfirmedAbsent;
                }
                Err(_) => {
                    // 权限等访问失败：检查失败。
                    return GoalArtifactPresence::Failed;
                }
            }
        }
    }
    GoalArtifactPresence::Failed
}

/// 兼容入口：文件在册时返回 (版本 sha256, 大小, 修改时间)。
fn goal_artifact_facts(token: &str, layout: &Layout) -> Option<(String, i64, i64)> {
    match goal_artifact_presence(token, layout) {
        GoalArtifactPresence::Existing(version, size, modified_at) => {
            Some((version, size, modified_at))
        }
        _ => None,
    }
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
    fragments.iter().all(|fragment| {
        let artifacts = goal_artifact_tokens(fragment);
        evidence.iter().any(|item| {
            if goal_requirement_is_question_check(fragment) {
                let Some(polarity) = goal_question_answer_polarity(fragment, item) else {
                    return false;
                };
                let mut claims = completed
                    .iter()
                    .filter_map(|claim| goal_question_answer_polarity(fragment, claim));
                if claims.next() != Some(polarity) || claims.any(|value| value != polarity) {
                    return false;
                }
            }
            // 证据条目自身必须直接覆盖该要求（不能只因为交付正文同时提到两个
            // 文件名，就把同一份证据算到两条要求上），且在交付/阶段上下文或成功
            // 回执中有可核对出处。
            if goal_text_covers_requirement(fragment, item)
                && contexts
                    .iter()
                    .any(|context| goal_evidence_grounded(fragment, item, context, receipts))
            {
                return true;
            }
            // 无产物要求的证据允许通过覆盖该要求的交付/阶段上下文绑定（阶段审计
            // 证据常只写标签如「阶段 A 结果」，而正文才写出对应要求）；点名产物
            // 的要求仍必须由证据条目自身直接点中产物，不能用上下文正文替代。
            artifacts.is_empty()
                && contexts.iter().any(|context| {
                    goal_text_covers_requirement(fragment, context)
                        && goal_evidence_grounded(fragment, item, context, receipts)
                })
        })
    })
}

fn goal_sanitize_text(text: &str) -> String {
    strip_media_control_lines(text).trim().to_string()
}

/// 条款是否为「删除型」操作（codex R8 #48）：要求最终状态是不存在，而不是存在。
fn goal_clause_requires_deletion(clause: &str) -> bool {
    let ops = goal_operation_categories(clause);
    if !ops.contains("delete") {
        return false;
    }
    // 同一条款还要求生成/编辑/发送等其它非验证性操作时，不把单一「删除」状态
    // 推广到全部产物（未拆分时保守按非删除处理，避免误判）。
    !ops.iter().any(|op| {
        matches!(
            *op,
            "create" | "edit" | "send" | "convert" | "translate" | "run" | "fix" | "archive"
        )
    })
}

/// 文本中各条款点名的产物是否满足对应最终状态（codex R8 #48）：删除型条款要求
/// 目标已不存在且由本 turn 成功 delete 回执证明；其余条款要求文件存在或由本 turn
/// 成功 write/edit 回执证明。同一段文本里「删除 A 并生成 B」按各自条款分别核验。
fn goal_text_artifacts_verified(text: &str, layout: &Layout, run: &Run) -> bool {
    let clauses = goal_clauses(text);
    let clauses = if clauses.is_empty() {
        vec![text.to_string()]
    } else {
        clauses
    };
    clauses.iter().all(|clause| {
        let artifacts = goal_artifact_tokens(clause);
        if artifacts.is_empty() {
            return true;
        }
        if goal_clause_requires_deletion(clause) {
            // codex R9 #32：删除型条款只认「确认不存在」（逐段核验到 NotFound）；
            // 权限错误 / 重定向 / 目录重建 / hash 失败都是检查失败，不得当缺席。
            artifacts.iter().all(|token| {
                goal_artifact_presence(token, layout) == GoalArtifactPresence::ConfirmedAbsent
                    && run.successful_delete_receipt_mentions(token)
            })
        } else {
            // codex R10 #43：交付物要求当前存在——历史成功 write 回执不能替代已被
            // 外部删除的产物；检查失败（Failed）与确认缺席同样不算存在。
            artifacts.iter().all(|token| {
                matches!(
                    goal_artifact_presence(token, layout),
                    GoalArtifactPresence::Existing(..)
                )
            })
        }
    })
}

/// 目标要求的每个产物都必须按对应操作核验最终状态（删除型要求核验不存在 + 删除
/// 回执；其余核验文件系统存在性或本轮成功 write/edit 回执，codex R8 #48）。
fn goal_required_artifacts_verified(objective: &str, layout: &Layout, run: &Run) -> bool {
    goal_requirement_fragments(objective)
        .iter()
        .all(|fragment| goal_text_artifacts_verified(fragment, layout, run))
}

/// 审计声称完成的条目是否至少与一条证据直接对应（防止仅凭一句无证据的
/// “已完成”推进阶段覆盖计数）。否定/假设条款与否定声明不作为肯定证据（codex R8 #26）。
fn goal_claim_backed_by_evidence(objective: &str, claim: &str, evidence: &[String]) -> bool {
    // 单片段沿用题面。多片段没有唯一匹配时，不借用任一片段的终态豁免。
    let concern = goal_requirement_fragment_for_text(objective, claim).unwrap_or_default();
    if goal_requirement_is_question_check(&concern) {
        let Some(polarity) = goal_question_answer_polarity(&concern, claim) else {
            return false;
        };
        return evidence
            .iter()
            .any(|item| goal_question_answer_polarity(&concern, item) == Some(polarity));
    }
    if goal_clause_non_affirmative(claim, &concern) {
        return false;
    }
    // codex R11 B2 #4 / R11 B3 #9：claim→evidence 方向必须由 claim 的实质性操作数
    // 背书；substantive 非空时不再用反向覆盖/任意锚点兜底，CJK 复合操作数放宽为
    // 尾部核心二元组覆盖（ASCII 仍全覆盖）。
    let claim_substantive = goal_substantive_requirement_anchors(claim);
    let destinations = goal_destination_recipients(claim, &goal_artifact_tokens(claim));
    evidence.iter().any(|item| {
        if goal_clause_non_affirmative(item, &concern)
            || !goal_operations_cover(claim, item)
            || !goal_text_names_destinations(item, &destinations)
        {
            return false;
        }
        if !claim_substantive.is_empty() {
            let item_anchors = goal_evidence_anchors(item);
            return goal_claim_substantive_covered(claim, &claim_substantive, &item_anchors, item);
        }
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

/// 去掉产物 token（文件名/路径）后的文本：用于动作分类、状态词检测，避免
/// 文件名里的 `proofread` / `todo` / `pending` 被当成操作或未完成状态。
fn goal_strip_artifacts_for_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let ranges = goal_artifact_ranges(&chars);
    let mut out = String::new();
    for (idx, ch) in chars.iter().enumerate() {
        if ranges
            .iter()
            .any(|(start, end)| idx >= *start && idx < *end)
        {
            out.push(' ');
        } else {
            out.push(*ch);
        }
    }
    out
}

/// 未完成/待确认状态标记（CJK）：状态声明与状态标题（【待确认】）共用同一清单。
const GOAL_CJK_STATUS_MARKERS: &[&str] = &[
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
];

/// 去掉引号内容与产物 token 后的文本（未完成状态检测用：引用文本不是状态声明）。
/// 例外：`【…】` 是中文状态标题惯用括号，内含未完成状态标记时按状态声明保留，
/// 不当引用剔除（codex R7 #41，否则【待确认】被清空导致漏检）。
fn goal_strip_quoted_and_artifacts(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let quoted = goal_quoted_spans(&chars);
    let ranges = goal_artifact_ranges(&chars);
    let status_heading = |span: (usize, usize)| -> bool {
        let (start, end) = span;
        start > 0
            && chars[start - 1] == '【'
            && GOAL_CJK_STATUS_MARKERS.iter().any(|marker| {
                chars[start..end]
                    .iter()
                    .collect::<String>()
                    .contains(marker)
            })
    };
    let mut out = String::new();
    for (idx, ch) in chars.iter().enumerate() {
        let blank_quoted = quoted
            .iter()
            .any(|(start, end)| idx >= *start && idx < *end && !status_heading((*start, *end)));
        let blank_artifact = ranges
            .iter()
            .any(|(start, end)| idx >= *start && idx < *end);
        if blank_quoted || blank_artifact {
            out.push(' ');
        } else {
            out.push(*ch);
        }
    }
    out
}

/// 去除动作动词后的要求文本（codex R10 #39）：用于提取「实质性操作数」锚点——
/// `review budget` 与 `review timeline` 共享的动作词 `review` 不是操作数，不能
/// 靠它互相覆盖。
fn goal_requirement_operand_text(requirement: &str) -> String {
    let lower = requirement.to_lowercase();
    let verbs = goal_action_verbs(&lower);
    let mut cleaned = lower.clone();
    for verb in verbs {
        if verb.is_ascii() {
            let mut out = String::new();
            let mut token = String::new();
            let flush = |out: &mut String, token: &mut String| {
                if !token.is_empty() {
                    if token.as_str() != verb {
                        out.push_str(token);
                    }
                    token.clear();
                }
            };
            for ch in cleaned.chars() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    token.push(ch);
                } else {
                    flush(&mut out, &mut token);
                    out.push(ch);
                }
            }
            flush(&mut out, &mut token);
            cleaned = out;
        } else if !matches!(verb, "合并" | "登录")
            || goal_cjk_action_position(&lower, verb).is_some()
        {
            // 「整理合并报告」「修复登录问题」里的合并、登录限定对象，不能随动作删去。
            cleaned = cleaned.replace(verb, " ");
        }
    }
    cleaned
}

/// 只在连接字右侧紧接动作时断开，保留「合并」「和纸」「及时」等词内用法。
fn goal_action_connector(text: &str, pos: usize) -> bool {
    let Some(c @ ('并' | '及' | '和' | '与')) = text[pos..].chars().next() else {
        return false;
    };
    let after = text[pos + c.len_utf8()..].trim_start();
    goal_quoted_leading_action_verb(after).is_some()
}

fn goal_is_cross_connector_anchor(anchor: &str, reference_lower: &str) -> bool {
    anchor.chars().count() == 2
        && anchor.char_indices().any(|(offset, c)| {
            matches!(c, '并' | '及' | '和' | '与')
                && reference_lower
                    .match_indices(anchor)
                    .all(|(pos, _)| goal_action_connector(reference_lower, pos + offset))
        })
}

/// 过滤跨连接词锚点（codex R11 B4 #12）：过滤后若为空则保留原锚点集合，避免
/// 回落宽松匹配。
fn goal_filter_cross_connector_anchors(anchors: Vec<String>, reference_lower: &str) -> Vec<String> {
    let filtered: Vec<String> = anchors
        .iter()
        .filter(|anchor| !goal_is_cross_connector_anchor(anchor, reference_lower))
        .cloned()
        .collect();
    if filtered.is_empty() {
        anchors
    } else {
        filtered
    }
}

/// 要求的实质性操作数锚点（去除动作动词/泛化词/时间词），codex R10 #39。
/// codex R11 B2 #3 / R11 B4 #12：仅过滤真正跨连接词的二元组（连接词后接动作
/// 动词），保留 `合并`/`和纸`/`及时` 等词内连接字。
fn goal_substantive_requirement_anchors(requirement: &str) -> Vec<String> {
    let lower = requirement.to_lowercase();
    let operand_text = goal_requirement_operand_text(requirement);
    let base: Vec<String> = goal_evidence_anchors(&operand_text)
        .into_iter()
        .filter(|anchor| {
            anchor.chars().count() >= 2
                && !goal_is_generic_requirement_anchor(anchor)
                && !goal_incidental_time_anchor(anchor)
        })
        .collect();
    goal_filter_cross_connector_anchors(base, &lower)
}

/// 锚点归一化比较（codex R11 B2 #8）：`-`/`_` 视同词分隔，使 `customer_data` /
/// `customer-data` / `customer data` 拆出同一组 token 后可以互相覆盖。
fn goal_anchor_parts(anchor: &str) -> Vec<&str> {
    anchor
        .split(|c: char| c == '_' || c == '-' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect()
}

fn goal_anchor_token_set(anchors: &HashSet<String>) -> HashSet<String> {
    anchors
        .iter()
        .flat_map(|anchor| {
            goal_anchor_parts(anchor)
                .into_iter()
                .map(|part| part.to_string())
        })
        .collect()
}

fn goal_substantive_anchor_covered(anchor: &str, other_tokens: &HashSet<String>) -> bool {
    let parts = goal_anchor_parts(anchor);
    !parts.is_empty() && parts.iter().all(|part| other_tokens.contains(*part))
}

/// claim 操作数的 CJK 尾部核心二元组（codex R11 B2 #9）：`撰写会议纪要` 的核心
/// 二元组为 `纪要`（证据 `已撰写纪要` 即覆盖）；连接词先当分隔符，避免产生
/// `置并` 这类跨连接词二元组。
fn goal_claim_cjk_tail_anchors(claim: &str) -> Vec<String> {
    let operand = goal_requirement_operand_text(claim);
    let mut tails: Vec<String> = Vec::new();
    for run in operand.split(|c: char| !is_cjk_char(c)) {
        let run = run.trim_end_matches(|c: char| {
            matches!(c, '并' | '及' | '和' | '与')
                && claim
                    .match_indices(run)
                    .any(|(pos, _)| goal_action_connector(claim, pos + run.len() - c.len_utf8()))
        });
        let chars: Vec<char> = run.chars().collect();
        if chars.len() < 2 {
            continue;
        }
        let tail: String = chars[chars.len() - 2..].iter().collect();
        if !goal_is_generic_requirement_anchor(&tail)
            && !goal_incidental_time_anchor(&tail)
            && !tails.contains(&tail)
        {
            tails.push(tail);
        }
    }
    tails
}

/// claim 动作动词（或同义/词干形态）是否在证据中出现（codex R11 B4 #15）。
fn goal_claim_verb_in_evidence(verb: &str, item_lower: &str) -> bool {
    if !verb.is_ascii() {
        return item_lower.contains(verb);
    }
    let tokens: Vec<&str> = item_lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .collect();
    tokens.iter().any(|token| {
        *token == verb
            || token
                .strip_prefix(verb)
                .is_some_and(|tail| matches!(tail, "s" | "es" | "ed" | "d" | "ing"))
            || (verb == "write" && matches!(*token, "wrote" | "written" | "writing"))
            || (verb == "run" && *token == "ran")
            || (verb == "send" && *token == "sent")
    })
}

/// claim→evidence 实质锚点覆盖判定（codex R11 B2 #9 / R11 B4 #15）：ASCII/混合
/// 锚点仍要求全覆盖（归一后）；纯 CJK 仅在全锚点未覆盖时放宽为「尾部核心二元组 +
/// 动作动词/词干在证据中出现」；无可识别动作动词或尾部锚点为空时要求全锚点覆盖。
fn goal_claim_substantive_covered(
    claim: &str,
    claim_substantive: &[String],
    item_anchors: &HashSet<String>,
    item_text: &str,
) -> bool {
    let item_anchor_tokens = goal_anchor_token_set(item_anchors);
    let mut missing_cjk = false;
    for anchor in claim_substantive {
        if !goal_substantive_anchor_covered(anchor, &item_anchor_tokens) {
            if !anchor.chars().any(is_cjk_char) {
                return false;
            }
            missing_cjk = true;
        }
    }
    if !missing_cjk {
        return true;
    }
    let claim_verbs = goal_action_verbs(&claim.to_lowercase());
    if claim_verbs.is_empty() {
        return false;
    }
    let item_lower = item_text.to_lowercase();
    if !claim_verbs
        .iter()
        .all(|verb| goal_claim_verb_in_evidence(verb, &item_lower))
    {
        return false;
    }
    let tails = goal_claim_cjk_tail_anchors(claim);
    if tails.is_empty() {
        return false;
    }
    tails.iter().all(|tail| {
        item_anchors.contains(tail.as_str()) || item_anchor_tokens.contains(tail.as_str())
    })
}

/// 只有明确的检查类问句才接受肯定、否定两种状态结论。
const GOAL_CHECK_CJK: &[&str] = &[
    "检查", "验证", "确认", "核对", "判断", "校验", "核实", "测试",
];
const GOAL_CHECK_EN: &[&str] = &["check", "verify", "confirm", "validate", "test", "inspect"];

fn goal_requirement_is_question_check(requirement: &str) -> bool {
    let lower = requirement.to_lowercase();
    let words = lower.split(|c: char| !c.is_ascii_alphanumeric());
    (lower.contains("是否") || words.clone().any(|w| w == "whether"))
        && (GOAL_CHECK_CJK.iter().any(|v| lower.contains(v))
            || words.into_iter().any(|w| GOAL_CHECK_EN.contains(&w)))
}

/// 连词后的交付动作仍要单独核验，不能只靠状态结论通过。
fn goal_question_followup(text: &str) -> Option<(&str, &str)> {
    let (_, tail) = text.split_once("是否")?;
    if !goal_requirement_is_question_check(text) {
        return None;
    }
    tail.char_indices().find_map(|(i, c)| {
        let pos = text.len() - tail.len() + i;
        goal_action_connector(text, pos).then(|| (&text[..pos], text[pos + c.len_utf8()..].trim()))
    })
}

/// 仅去掉检查措辞和状态助词，两侧都保留「任务」「完成」「取消」等对象与谓词。
fn goal_question_state_anchors(text: &str) -> HashSet<String> {
    let mut cleaned = text.to_lowercase();
    for word in GOAL_CHECK_CJK.iter().copied().chain([
        "是否",
        "有没有",
        "已经",
        "尚未",
        "还未",
        "暂未",
        "并未",
        "没有",
        "未曾",
        "已",
        "没",
        "未",
        "曾",
        "了",
        "是",
        "否",
        "被",
    ]) {
        cleaned = cleaned.replace(word, " ");
    }
    let mut anchors = goal_evidence_anchors(&cleaned);
    anchors.retain(|a| {
        !GOAL_CHECK_EN.contains(&a.as_str())
            && !matches!(
                a.as_str(),
                "whether"
                    | "the"
                    | "a"
                    | "an"
                    | "is"
                    | "was"
                    | "are"
                    | "were"
                    | "has"
                    | "have"
                    | "had"
                    | "been"
                    | "not"
                    | "already"
                    | "please"
            )
    });
    goal_anchor_token_set(&anchors)
}

fn goal_question_answer_covers(requirement: &str, answer: &str) -> bool {
    goal_question_answer_polarity(requirement, answer).is_some()
}

/// 返回状态结论的肯否，未作判断或前后矛盾时不出证。
fn goal_question_answer_polarity(requirement: &str, answer: &str) -> Option<bool> {
    let question = if let Some((question, action)) = goal_question_followup(requirement) {
        let artifacts = goal_artifact_tokens(action);
        let destinations = goal_destination_recipients(action, &artifacts);
        let delivered = goal_clauses(answer).iter().any(|clause| {
            if artifacts.is_empty() {
                return goal_text_covers_requirement(action, clause);
            }
            // 连写的「已生成报告.md」按解析后的精确文件名核对，操作和目的地须同句。
            let actual = goal_artifact_tokens(clause);
            !goal_clause_non_affirmative(clause, action)
                && goal_operations_cover(action, clause)
                && goal_text_names_destinations(clause, &destinations)
                && artifacts
                    .iter()
                    .all(|token| actual.contains(token) || goal_contains_artifact(clause, token))
        });
        if !delivered {
            return None;
        }
        question
    } else {
        requirement
    };
    let required = goal_question_state_anchors(question);
    let lower = question.to_lowercase();
    let (_, predicate) = lower
        .split_once("是否")
        .or_else(|| lower.split_once("whether"))?;
    if goal_question_state_anchors(predicate).is_empty() {
        return None;
    }
    let mut polarity = None;
    for clause in goal_clauses(answer) {
        if !required.is_subset(&goal_question_state_anchors(&clause)) {
            continue;
        }
        let lower = clause.to_lowercase();
        if goal_clause_conditional(&clause)
            || goal_clause_is_question(&clause)
            || [
                "无法",
                "不能",
                "未能",
                "尚不",
                "未知",
                "不清楚",
                "不确定",
                "无法判断",
                "可能",
                "也许",
                "或许",
                "假设",
                "计划",
                "将会",
                "尚待",
                "待确认",
                "cannot",
                "can't",
                "could not",
                "couldn't",
                "unable",
                "unknown",
                "uncertain",
                "not sure",
                "not confirmed",
                "not verified",
                "might ",
                "maybe ",
                "will ",
            ]
            .iter()
            .any(|word| lower.contains(word))
        {
            continue;
        }
        let positive = !lower.contains(['未', '没'])
            && !lower
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
                .any(|word| matches!(word, "not" | "never" | "no") || word.ends_with("n't"));
        if polarity.is_some_and(|previous| previous != positive) {
            return None;
        }
        polarity = Some(positive);
    }
    polarity
}

/// 从 objective 的 fragments 中选出与给定文本最相关的一条（codex R11 B3 #6）：
/// 单片段可直接为阶段标签提供语境。多片段按锚点和动作重叠打分，零分或最高分
/// 并列时不授予任何片段的终态豁免。
fn goal_requirement_fragment_for_text(objective: &str, text: &str) -> Option<String> {
    let fragments = goal_requirement_fragments(objective);
    if fragments.len() <= 1 {
        return fragments.into_iter().next();
    }
    let text_lower = text.to_lowercase();
    let text_anchors = goal_anchor_token_set(&goal_evidence_anchors(text));
    let text_actions: HashSet<&str> = goal_action_verbs(&text_lower).into_iter().collect();
    let mut best_score = 0;
    let mut best = None;
    for fragment in fragments {
        let fragment_lower = fragment.to_lowercase();
        let fragment_anchors = goal_anchor_token_set(&goal_evidence_anchors(&fragment));
        let anchor_overlap = fragment_anchors
            .iter()
            .filter(|anchor| {
                let anchor: &String = anchor;
                let anchor = anchor.as_str();
                !goal_is_generic_requirement_anchor(anchor)
                    && !goal_incidental_time_anchor(anchor)
                    && text_anchors
                        .iter()
                        .any(|text_anchor| text_anchor.as_str() == anchor)
            })
            .count();
        let fragment_actions: HashSet<&str> =
            goal_action_verbs(&fragment_lower).into_iter().collect();
        let action_overlap = fragment_actions
            .iter()
            .filter(|action| {
                let action: &str = action;
                text_actions
                    .iter()
                    .any(|text_action| *text_action == action)
            })
            .count();
        let score = anchor_overlap * 2 + action_overlap * 3;
        if score > best_score {
            best_score = score;
            best = Some(fragment);
        } else if score == best_score {
            best = None;
        }
    }
    best
}

/// 文本中的操作类别集合（跨中英文同义归并）：用于按验收条件要求“操作特定”
/// 的证据，而不是只凭共享文件名放行。
fn goal_operation_categories(text: &str) -> HashSet<&'static str> {
    let cleaned = goal_strip_artifacts_for_text(text).to_lowercase();
    let tokens: Vec<&str> = cleaned
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let has_stem = |stems: &[&str]| {
        tokens
            .iter()
            .any(|token| stems.iter().any(|stem| token.starts_with(*stem)))
    };
    let has_cjk = |words: &[&str]| words.iter().any(|word| cleaned.contains(*word));
    let mut ops = HashSet::new();
    if has_stem(&[
        "creat", "generat", "writ", "wrot", "produc", "draft", "prepar", "sav", "output",
    ]) || has_cjk(&[
        "生成", "创建", "撰写", "编写", "写入", "写出", "产出", "制作", "保存", "输出", "起草",
    ]) {
        ops.insert("create");
    }
    if has_stem(&[
        "proofread",
        "review",
        "check",
        "verif",
        "validat",
        "audit",
        "inspect",
        "examin",
    ]) || has_cjk(&[
        "校对", "审阅", "审校", "核对", "检查", "验证", "复核", "审核", "校验", "校订", "审查",
        "复审", "复查",
    ]) {
        ops.insert("verify");
    }
    if has_stem(&[
        "edit", "updat", "modif", "revis", "patch", "adjust", "amend", "rewrit",
    ]) || has_cjk(&[
        "修改", "编辑", "更新", "修订", "调整", "改动", "改写", "重写",
    ]) {
        ops.insert("edit");
    }
    // codex R8 #24：delete 与 clean 拆成独立操作类别——`clean customer data`
    // 不再与 `delete customer data` 共享 delete 类别，清理类授权不能为删除背书。
    if has_stem(&["delet", "remov", "eras", "purge", "drop"])
        || has_cjk(&["删除", "移除", "删去", "删掉"])
    {
        ops.insert("delete");
    }
    if has_stem(&["clean"]) || has_cjk(&["清理", "清空", "清除", "清洗"]) {
        ops.insert("clean");
    }
    if has_stem(&["read", "summar", "view", "list", "enumerat"])
        || has_cjk(&[
            "读取", "阅读", "查看", "总结", "汇总", "摘要", "梳理", "列出", "浏览",
        ])
    {
        ops.insert("read");
    }
    if has_stem(&[
        "send", "sent", "deliver", "shar", "forward", "upload", "mail", "dispatch", "publish",
    ]) || has_cjk(&[
        "发送", "发给", "转发", "分享", "上传", "寄给", "寄送", "投递", "发布",
    ]) {
        ops.insert("send");
    }
    if has_stem(&["translat"]) || has_cjk(&["翻译", "译成"]) {
        ops.insert("translate");
    }
    if has_stem(&[
        "convert",
        "transform",
        "export",
        "import",
        "format",
        "render",
    ]) || has_cjk(&["转换", "导出", "导入", "格式化", "渲染"])
    {
        ops.insert("convert");
    }
    if has_stem(&[
        "analyz",
        "analys",
        "evaluat",
        "assess",
        "calculat",
        "statistic",
        "measur",
    ]) || has_cjk(&["分析", "评估", "统计", "计算", "测算"])
    {
        ops.insert("analyze");
    }
    if has_stem(&["run", "exec", "test", "compil", "launch", "deploy", "build"])
        || has_cjk(&["运行", "执行", "测试", "构建", "编译", "启动", "部署"])
    {
        ops.insert("run");
    }
    if has_stem(&["fix", "repair", "debug", "troubleshoot", "resolv"])
        || has_cjk(&["修复", "修正", "排查", "调试", "改正", "解决"])
    {
        ops.insert("fix");
    }
    if has_stem(&["archiv", "backup", "compress", "zip", "pack"])
        || has_cjk(&["归档", "存档", "备份", "压缩", "打包"])
    {
        ops.insert("archive");
    }
    ops
}

/// 证据必须覆盖要求中点名的全部操作类别（要求无显式操作词时不限制）。
fn goal_operations_cover(requirement: &str, evidence: &str) -> bool {
    let req_ops = goal_operation_categories(requirement);
    if req_ops.is_empty() {
        return true;
    }
    let ev_ops = goal_operation_categories(evidence);
    req_ops.iter().all(|op| ev_ops.contains(*op))
}

/// 顺带时间词（今天/today 等）不参与效果身份匹配（codex R7 #24）：已完成回执
/// 不因提议步骤新增「today / 今天」这类顺带词而匹配失败；它们也不是收件人。
fn goal_incidental_time_anchor(anchor: &str) -> bool {
    matches!(
        anchor,
        "today"
            | "tomorrow"
            | "tonight"
            | "yesterday"
            | "now"
            | "later"
            | "soon"
            | "asap"
            | "今天"
            | "明天"
            | "今晚"
            | "昨天"
            | "稍后"
            | "随后"
            | "马上"
            | "尽快"
    )
}

/// 目的地标记（`to` / `给` / `→`）之后的收件人名称（codex R8 #24/#25 / R9 #27）：
/// 独立于「描述性锚点」提取真实目的地（`signed` 这类修饰词不再被当成收件人）。
/// codex R9 #27：多词英文收件人不再坍缩成首 token——后续词只在「空白 + 非停用词
/// 的 ASCII 名字段」时并入（`to Alice Chen` = `alice chen`）；停用词（and/from/
/// please/today…）、标点或 CJK 段终止收集（`给张三并通知` 仍按助词截断）。
fn goal_destination_after_marker(lower: &str, marker_end: usize) -> Option<(String, usize)> {
    let rest = lower.get(marker_end..)?;
    let chars: Vec<char> = rest.chars().collect();
    let is_name_char = |ch: char| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '@');
    // 多词并入的终止词：连接词/顺带时间词/礼貌语/介词不是名字的一部分。
    const CONTINUATION_STOP: &[&str] = &[
        "and",
        "or",
        "the",
        "a",
        "an",
        "to",
        "from",
        "please",
        "today",
        "tomorrow",
        "tonight",
        "yesterday",
        "now",
        "later",
        "soon",
        "asap",
        "then",
        "by",
        "at",
        "on",
        "in",
        "with",
        "via",
        "about",
        "after",
        "before",
        "if",
        "but",
        "once",
        "cc",
        "bcc",
    ];
    let mut name = String::new();
    let mut word_count = 0usize;
    let mut i = 0usize;
    loop {
        // 段间空白与开引号/开括号跳过。
        while i < chars.len()
            && ((chars[i].is_whitespace() && !matches!(chars[i], '\n' | '\r'))
                || matches!(chars[i], '"' | '\'' | '`' | '“' | '「' | '『' | '(' | '['))
        {
            i += 1;
        }
        if i >= chars.len() || !is_name_char(chars[i]) {
            break;
        }
        // 收一个名字段（域名/文件名内的点允许；句末点停止）。
        let word_start = i;
        let mut word = String::new();
        while i < chars.len() {
            let ch = chars[i];
            if ch == '.' {
                if chars
                    .get(i + 1)
                    .copied()
                    .is_some_and(|next| next.is_alphanumeric())
                {
                    word.push('.');
                    i += 1;
                    continue;
                }
                break;
            }
            if is_name_char(ch) {
                word.push(ch);
                i += 1;
                continue;
            }
            break;
        }
        if word.is_empty() || word.chars().count() > 64 {
            break;
        }
        if word_count > 0 && CONTINUATION_STOP.contains(&word.as_str()) {
            i = word_start;
            break;
        }
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(&word);
        word_count += 1;
        if word_count >= 4 || name.chars().count() >= 64 {
            break;
        }
        // 多词并入只对 ASCII 名字段生效；CJK 连写（或下一字符非空白）即停。
        let ascii_word = word.is_ascii();
        if !ascii_word || !chars.get(i).copied().is_some_and(|ch| ch.is_whitespace()) {
            break;
        }
    }
    if name.is_empty() {
        return None;
    }
    // 中文连续文本里收件人后面可能紧跟连词/助词（`张三并通知`）：从第一个助词截断。
    if let Some((idx, _)) = name.char_indices().skip(1).find(|(_, ch)| {
        matches!(
            *ch,
            '并' | '和' | '与' | '及' | '给' | '的' | '了' | '吧' | '呢' | '再'
        )
    }) {
        i -= name[idx..].chars().count();
        name.truncate(idx);
    }
    let name = name.trim().trim_start_matches('@').to_string();
    if name.chars().count() < 2 || name.chars().count() > 64 {
        return None;
    }
    let end = marker_end + chars[..i].iter().map(|ch| ch.len_utf8()).sum::<usize>();
    Some((name, end))
}

/// 剔除「发送者位置」锚点后的收件人锚点集（codex R9 #27）：`from Alice` /
/// `via Alice` 里 Alice 是发送方，名字出现在从句任意位置不得作为「发送给
/// Alice」的支持证据。已知边界：CJK 的 `从张三` 无词界可分，保持原锚点
/// （fail-open 由显式目的地提取兜底）。
fn goal_recipient_anchors(text: &str) -> HashSet<String> {
    let anchors = goal_evidence_anchors(text);
    if anchors.is_empty() {
        return anchors;
    }
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
        .filter(|word| !word.is_empty())
        .collect();
    let mut senders: HashSet<String> = HashSet::new();
    for pair in words.windows(2) {
        if matches!(pair[0], "from" | "sender" | "via") {
            senders.insert(pair[1].to_string());
        }
    }
    anchors
        .into_iter()
        .filter(|anchor| !senders.contains(anchor.as_str()))
        .collect()
}

// 收件人间的连接词不能切成独立任务。右侧以动作开头时仍按新任务处理。
fn goal_recipient_list_continues(left: &str, connector: &str, right: &str) -> bool {
    if !matches!(
        connector.trim(),
        "and" | "和" | "与" | "及" | "以及" | "、" | "," | "，" | "&"
    ) {
        return false;
    }
    let right = right.trim_start();
    !right.is_empty()
        && [" to ", "给", "→", "->"]
            .iter()
            .any(|marker| left.to_ascii_lowercase().contains(marker))
        && goal_quoted_leading_action_verb(right).is_none()
        && !goal_clause_prohibitive(right)
        && !goal_clause_conditional(right)
        && !goal_clause_is_question(right)
        && !goal_operation_categories(right.split_whitespace().next().unwrap_or(""))
            .contains("send")
}

/// 仅提取显式目的地收件人（`send report.md to Alice` / `发送 report.md 给 Alice` /
/// `report.md -> Alice`）；无显式目的地时返回空（codex R8 #24/#25：要求覆盖与
/// 剩余事项匹配都按真实目的地比较，不再把 `signed` 之类的剩余描述词当收件人）。
fn goal_destination_recipients(text: &str, artifacts: &[String]) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut out: Vec<String> = Vec::new();
    for marker in [" to ", "->", "→", "给"] {
        for (start, _) in lower.match_indices(marker) {
            let mut cursor = start + marker.len();
            while let Some((name, end)) = goal_destination_after_marker(&lower, cursor) {
                goal_push_destination(&mut out, artifacts, name);
                let rest = lower[end..].trim_start_matches([' ', '\t', '"', '\'', '”', '`']);
                let Some(join) = ["and ", "以及", "和", "与", "及", "、", ",", "，", "&"]
                    .into_iter()
                    .find(|join| rest.starts_with(join))
                else {
                    break;
                };
                let next = rest[join.len()..].trim_start_matches([' ', '\t']);
                let next = next.strip_prefix("and ").unwrap_or(next);
                if !goal_recipient_list_continues(&lower[start..end], join, next) {
                    break;
                }
                cursor = lower.len() - next.len();
            }
        }
    }
    out
}

/// 目的地名称归一（codex R10 #37）：比较两侧完整目的地时统一小写/折叠空白/裁引号
/// 与句读——`Alice Smith` 与 `alice  smith` 是同一完整收件人，而 `Alice` 不是。
fn goal_normalize_destination(name: &str) -> String {
    name.trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\''
                    | '`'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | ','
                    | '，'
                    | '.'
                    | '。'
                    | '!'
                    | '?'
                    | '？'
            )
        })
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn goal_push_destination(out: &mut Vec<String>, artifacts: &[String], name: String) {
    if goal_is_generic_requirement_anchor(&name)
        || goal_incidental_time_anchor(&name)
        || artifacts
            .iter()
            .any(|token| token == &name && !name.contains('@'))
    {
        return;
    }
    let normalized = goal_normalize_destination(&name);
    if normalized.is_empty() {
        return;
    }
    if !out.contains(&normalized) {
        out.push(normalized);
    }
}

/// 文本中的收件人/对象身份锚点（codex R7 #24/#25 / R8 #24/#25）：优先按显式目的地
/// 标记提取真实收件人（`send report.md to Bob` → `bob`）；没有显式目的地时才回退到
/// 「证据锚点剔除产物 token、动作词与顺带时间词后的剩余部分」（用于结构化回执
/// 身份这类只有值没有语法文本的场景）。
fn goal_effect_recipients(text: &str, artifacts: &[String]) -> Vec<String> {
    let destinations = goal_destination_recipients(text, artifacts);
    if !destinations.is_empty() || !goal_operation_categories(text).contains("send") {
        return destinations;
    }
    let lower = text.to_lowercase();
    let actions: HashSet<&str> = goal_action_verbs(&lower).into_iter().collect();
    goal_recipient_anchors(text)
        .into_iter()
        .filter(|anchor| anchor.chars().count() >= 2)
        .filter(|anchor| !goal_is_generic_requirement_anchor(anchor))
        .filter(|anchor| !goal_incidental_time_anchor(anchor))
        .filter(|anchor| !actions.contains(anchor.as_str()))
        .filter(|anchor| {
            !actions.iter().any(|action| {
                !action.is_ascii() && (anchor.contains(*action) || action.contains(anchor.as_str()))
            })
        })
        .filter(|anchor| {
            !artifacts
                .iter()
                .any(|token| token.contains(anchor.as_str()) || anchor.contains(token.as_str()))
        })
        .collect()
}

/// 英文/中文否定与假设语气检测（codex R8 #26）：否定陈述（`I did not send invoice
/// to Bob`）、假设/计划句（`if we send ...` / `will send ...` / `计划发送 ...`）不得
/// 作为肯定完成证据。`requirement` 为目标/要求文本，用于终态词的语境界定
/// （codex R11 B1 #2：取消/中止类目标的完成态仍是肯定证据）。
fn goal_clause_non_affirmative(clause: &str, requirement: &str) -> bool {
    let mut lower = clause.to_lowercase();
    // 常见的肯定性收尾短语不是否定（`report.md written, no errors`）。
    for benign in [
        "no errors",
        "no error",
        "no issues",
        "no issue",
        "no problems",
        "no problem",
        "without errors",
        "without error",
    ] {
        lower = lower.replace(benign, " ");
    }
    // 英文按 ASCII 词检查否定词（含缩写 n't）。codex R9 #28：失败尝试/未成功
    // 结果（I failed to send X / unable to / unsuccessful）同样是辖域否定——
    // 不得作为成功完成证据。失败词另按每一次出现的上下文判定。
    let requirement_lower = requirement.to_lowercase();
    let english_words = |c: char| !(c.is_ascii_alphanumeric() || c == '\'');
    for word in lower.split(english_words).filter(|word| !word.is_empty()) {
        if (matches!(
            word,
            "not"
                | "no"
                | "never"
                | "none"
                | "nothing"
                | "nobody"
                | "nowhere"
                | "neither"
                | "nor"
                | "without"
                | "cannot"
                | "unable"
                | "unsuccessful"
                | "reject"
                | "rejected"
                | "rejection"
                | "refuse"
                | "refused"
                | "decline"
                | "declined"
                | "denied"
                | "deny"
                | "attempt"
                | "attempted"
                | "attempting"
        ) || word.ends_with("n't"))
            && !requirement_lower
                .split(english_words)
                .any(|token| token == word)
        {
            return true;
        }
        if matches!(
            word,
            "will"
                | "would"
                | "could"
                | "should"
                | "might"
                | "maybe"
                | "perhaps"
                | "probably"
                | "possibly"
                | "if"
                | "whether"
                | "suppose"
                | "assuming"
                | "assume"
        ) {
            return true;
        }
    }
    // 英文「计划/打算做…」短语（不把 `plan.md` / `plan` 这类文件名/名词当假设）。
    for phrase in [
        "plan to",
        "plans to",
        "planned to",
        "intend to",
        "intends to",
        "intended to",
        "going to",
        "want to",
        "wants to",
        "hope to",
        "hopes to",
    ] {
        if lower.contains(phrase) {
            return true;
        }
    }
    const CJK_MARKERS: &[&str] = &[
        "没有",
        "尚未",
        "还未",
        "暂未",
        "并未",
        "未曾",
        "不曾",
        "不是",
        "不要",
        "不能",
        "不会",
        "不得",
        "无法",
        "未能",
        "无需",
        "不用",
        "不必",
        "禁止",
        "严禁",
        "拒绝",
        "拒收",
        "被拒",
        "未成功",
        "尝试",
        "试图",
        "未发送",
        "未生成",
        "未完成",
        "未执行",
        "未删除",
        "未写入",
        "未创建",
        "未修改",
        "未更新",
        "未通过",
        "未找到",
        "未收到",
        "如果",
        "假如",
        "假设",
        "若是",
        "若要",
        "若需",
        "将要",
        "将会",
        "即将",
    ];
    if CJK_MARKERS
        .iter()
        .any(|marker| lower.contains(*marker) && !requirement_lower.contains(*marker))
    {
        return true;
    }
    // 中文假设/计划短语只在后面确实跟着动作时判定（`已撰写计划` 里的「计划」是产物名）。
    for head in [
        "计划", "打算", "准备", "可能", "也许", "或许", "考虑", "预计",
    ] {
        if let Some(pos) = lower.find(head) {
            let rest = &lower[pos + head.len()..];
            if !goal_action_verbs(rest).is_empty() {
                return true;
            }
        }
    }
    // 发送指令即使点名了文件和收件人，也不代表已投递。
    if goal_operation_categories(requirement).contains("send")
        && goal_operation_categories(clause).contains("send")
    {
        let result = goal_strip_artifacts_for_text(&lower);
        if !result
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| {
                matches!(
                    word,
                    "sent"
                        | "delivered"
                        | "forwarded"
                        | "shared"
                        | "uploaded"
                        | "mailed"
                        | "dispatched"
                        | "published"
                )
            })
            && ![
                "发送", "发给", "转发", "分享", "上传", "寄给", "寄送", "投递", "发布",
            ]
            .iter()
            .any(|verb| {
                result.contains(&format!("已{verb}"))
                    || result.contains(&format!("成功{verb}"))
                    || result.contains(&format!("{verb}成功"))
                    || result.contains(&format!("{verb}了"))
                    || result.contains(&format!("{verb}完成"))
            })
        {
            return true;
        }
    }
    if goal_text_terminal_failure_rejected(&lower, requirement) {
        return true;
    }
    false
}

/// 整段文本是否含「针对该要求的终态失败谓词」（codex R11 B1 #2 / R11 B2 #1、#2、
/// #5、#6 / R11 B3 #1、#2、#4、#5、#8）：
/// - 中文否定终态（`未/没/还没/没被/未被 + 族词`）仅在要求允许该族动作时拒绝
///   （`检查证书是否过期` + `证书未过期` 不拒）；
/// - 括号作为分句边界保留其中的谓词，再按语境扫描整段文本
///   （被动式、失败主语短语、`timed out`/句首尾终态词、主动过去式、中文显式
///   完成/被动态与 `X了`）；命中族必须等于要求的主动作族才放行。
fn goal_text_terminal_failure_rejected(text: &str, requirement: &str) -> bool {
    let lower = text.to_lowercase();
    if goal_failure_reported(&lower, &requirement.to_lowercase())
        || goal_cjk_negated_terminal(&lower, requirement)
    {
        return true;
    }
    if goal_operation_categories(requirement).contains("send")
        && [
            "delivery rejected",
            "delivery was rejected",
            "投递被拒",
            "发送被拒",
            "拒收",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        return true;
    }
    let cleaned = lower.replace(['(', ')', '（', '）'], ",");
    goal_terminal_predicate_families_for_requirement(&cleaned, requirement)
        .into_iter()
        .any(|family| !goal_terminal_family_allowed(requirement, family))
}

/// 中文否定终态（codex R11 B2 #6 / R11 B3 #8）：族词被 `没/没有/还没/尚未/未/
/// 没被/未被`（中间可隔 `被/有/曾`）紧跟时视为否定；仅当 requirement 本身
/// 要求该族动作（[`goal_terminal_family_allowed`]）才判非肯定。
fn goal_cjk_negated_terminal(text_lower: &str, requirement: &str) -> bool {
    const FAMILY_STEMS: &[(&str, &str)] = &[
        ("取消", "cancel"),
        ("中止", "cancel"),
        ("终止", "cancel"),
        ("停止", "cancel"),
        ("叫停", "cancel"),
        ("过期", "expire"),
        ("超时", "timeout"),
        ("中断", "interrupt"),
        ("跳过", "skip"),
        ("推迟", "postpone"),
        ("延期", "postpone"),
        ("撤销", "revoke"),
        ("撤回", "revoke"),
    ];
    const NEG_PREFIXES: &[&str] = &["没有", "还没", "尚未", "未曾", "没被", "未被", "没", "未"];
    for &(stem, family) in FAMILY_STEMS {
        let mut search = 0usize;
        while let Some(rel) = text_lower[search..].find(stem) {
            let pos = search + rel;
            let prefix = &text_lower[..pos];
            let trimmed = prefix.trim_end_matches(['被', '有', '曾']);
            if NEG_PREFIXES.iter().any(|neg| trimmed.ends_with(*neg))
                && goal_terminal_family_allowed(requirement, family)
            {
                return true;
            }
            search = pos + stem.len();
        }
    }
    false
}

/// requirement 是否把 `failed/failure` 当作主题词（codex R11 B3 #2）：
/// fail 词干 token 或中文 `失败`。
fn goal_requirement_fail_topic(requirement_lower: &str) -> bool {
    if requirement_lower.contains("失败") {
        return true;
    }
    requirement_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .any(|token| {
            matches!(
                token,
                "fail" | "fails" | "failed" | "failing" | "failure" | "failures"
            )
        })
}

/// 同一段里可以同时有「失败测试」和「发送失败」。只豁免紧邻名词的主题用法，
/// 句末、标点、非零计数及 failed to 均按实际失败处理。
fn goal_failure_reported(lower: &str, requirement: &str) -> bool {
    for (pos, _) in lower.match_indices("失败") {
        let after = &lower[pos + "失败".len()..];
        let noun = after
            .chars()
            .take_while(|c| is_cjk_char(*c))
            .take(2)
            .collect::<String>();
        if !requirement.contains("失败")
            || noun.chars().count() < 2
            || !(requirement.contains(&format!("失败{noun}"))
                || matches!(
                    noun.as_str(),
                    "原因" | "测试" | "记录" | "请求" | "任务" | "案例" | "日志"
                ))
        {
            return true;
        }
    }
    let topic = goal_requirement_fail_topic(requirement);
    for part in lower.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, ' ' | '\t')) {
        let mut words = part.split_ascii_whitespace().peekable();
        let mut prev = "";
        while let Some(word) = words.next() {
            if matches!(word, "failed" | "failing" | "failure") {
                let next = words.peek().copied().unwrap_or("");
                let zero = prev == "zero" || (!prev.is_empty() && prev.bytes().all(|b| b == b'0'));
                let counted = !prev.is_empty() && prev.bytes().all(|b| b.is_ascii_digit());
                let noun = !next.is_empty()
                    && !matches!(next, "to" | "the" | "a" | "an" | "and" | "or")
                    && next.bytes().all(|b| b.is_ascii_alphabetic())
                    && (requirement.contains(&format!("{word} {next}"))
                        || matches!(
                            next,
                            "test" | "tests" | "request" | "requests" | "records" | "jobs"
                        ));
                if next == "to" || !(word == "failed" && zero || topic && !counted && noun) {
                    return true;
                }
            }
            prev = word;
        }
    }
    false
}

/// 只有明确要求重启且给出启动结果，才可能把旧进程停止视为附带说明。
fn goal_requirement_requests_restart(requirement_lower: &str) -> bool {
    goal_ascii_token_position(requirement_lower, "restart").is_some()
        || ["重启", "重新启动", "重开"]
            .iter()
            .any(|word| goal_cjk_action_position(requirement_lower, word).is_some())
}

/// 中文终态谓词扫描（codex R11 B1 #2 / R11 B3 #1、#2、#4）：
/// - `已/被 + 终态词` 仅在句末/标点前（可跟 `了`）或后接动作动词时算失败谓词；
///   后接名词（`已取消订单`/`已过期列表`/`已停止记录`）视为名词修饰语；
/// - `取消成功`/`X了`（`取消了`/`停止了`/`跳过了`/`撤销了`…）不受此限；
/// - 只有已重启且本分句明确指向旧进程，才豁免停止副作用。
fn goal_cjk_predicate_hits(text_lower: &str, restarted: bool) -> Vec<&'static str> {
    const BOUNDARY_PREDICATES: &[(&str, &str)] = &[
        ("已取消", "cancel"),
        ("被取消", "cancel"),
        ("已中止", "cancel"),
        ("被中止", "cancel"),
        ("已停止", "cancel"),
        ("被停止", "cancel"),
        ("已终止", "cancel"),
        ("被终止", "cancel"),
        ("已超时", "timeout"),
        ("已过期", "expire"),
        ("已中断", "interrupt"),
        ("被中断", "interrupt"),
        ("已跳过", "skip"),
        ("被跳过", "skip"),
        ("已推迟", "postpone"),
        ("被推迟", "postpone"),
        ("已延期", "postpone"),
        ("被延期", "postpone"),
        ("已撤销", "revoke"),
        ("被撤销", "revoke"),
        ("已撤回", "revoke"),
        ("被撤回", "revoke"),
    ];
    const UNRESTRICTED_PREDICATES: &[(&str, &str)] = &[
        ("取消成功", "cancel"),
        ("中止成功", "cancel"),
        ("停止成功", "cancel"),
        ("终止成功", "cancel"),
        ("超时了", "timeout"),
        ("过期了", "expire"),
        ("取消了", "cancel"),
        ("停止了", "cancel"),
        ("中止了", "cancel"),
        ("终止了", "cancel"),
        ("跳过了", "skip"),
        ("推迟了", "postpone"),
        ("延期了", "postpone"),
        ("中断了", "interrupt"),
        ("撤销了", "revoke"),
        ("撤回了", "revoke"),
    ];
    let old_process_context = ["旧进程", "旧服务", "旧实例", "原进程", "原服务", "原实例"]
        .iter()
        .any(|marker| text_lower.contains(marker));
    let stop_suppressed = |pattern: &str| -> bool {
        (pattern.contains("停止") || pattern.contains("终止") || pattern.contains("中止"))
            && restarted
            && old_process_context
    };
    let mut hits: Vec<&'static str> = Vec::new();
    for &(pattern, family) in BOUNDARY_PREDICATES {
        let mut search = 0usize;
        while let Some(rel) = text_lower[search..].find(pattern) {
            let pos = search + rel;
            let after = &text_lower[pos + pattern.len()..];
            if goal_cjk_terminal_boundary_after(after) && !stop_suppressed(pattern) {
                hits.push(family);
            }
            search = pos + pattern.len().max(1);
        }
    }
    for &(pattern, family) in UNRESTRICTED_PREDICATES {
        if text_lower.contains(pattern) && !stop_suppressed(pattern) {
            hits.push(family);
        }
    }
    hits
}

/// `已/被 + 终态词` 后是否为句/子句边界（可跟可选 `了`）；后接动作动词
/// （`已取消发送`）也算谓词，后接名词（`已取消订单`）视为名词修饰语。
fn goal_cjk_terminal_boundary_after(rest: &str) -> bool {
    let rest = rest.strip_prefix('了').unwrap_or(rest);
    match rest.chars().next() {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '。' | '，'
                        | '；'
                        | '：'
                        | '！'
                        | '？'
                        | '、'
                        | '.'
                        | ','
                        | ';'
                        | ':'
                        | '!'
                        | '?'
                )
                || goal_quoted_leading_action_verb(rest).is_some()
        }
    }
}

/// 终态失败谓词扫描（codex R11 B2 #2 / R11 B3 #1、#2、#4、#5）：
/// 只认谓词/短语语境——被动式（含 have/has/had）、失败主语短语、`timed out`/
/// 句首 `Timeout`、句子/子句首尾终态词（含主动过去式）、中文显式完成/被动态
/// 与 `X了`；不裸匹配参数/名词修饰位置。调用方须已剥离括号注释。
fn goal_terminal_predicate_families_for_requirement(
    text_lower: &str,
    requirement: &str,
) -> Vec<&'static str> {
    const AUX_WORDS: &[&str] = &[
        "was", "were", "is", "are", "got", "gets", "get", "been", "be", "being", "have", "has",
        "had", "having",
    ];
    const FAILURE_SUBJECTS: &[&str] = &[
        "delivery",
        "operation",
        "task",
        "request",
        "transfer",
        "send",
        "upload",
        "job",
        "process",
        "export",
        "import",
    ];
    // 跳过的计数或被动说明必须紧邻本次 skipped，不能豁免同句的另一次失败。
    fn skipped_detail(before: &[&str]) -> bool {
        let subject = |s: &str| {
            matches!(
                s,
                "tests"
                    | "test"
                    | "checks"
                    | "check"
                    | "lines"
                    | "line"
                    | "rows"
                    | "row"
                    | "entries"
                    | "entry"
            )
        };
        let count = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        match before {
            [.., s, "was" | "were" | "is" | "are" | "been"]
            | [.., s, "have" | "has" | "had", "been"]
                if subject(s) =>
            {
                true
            }
            [.., n, s] if count(n) && subject(s) => true,
            [.., n] => count(n),
            _ => false,
        }
    }
    fn english_family(word: &str) -> Option<&'static str> {
        match word {
            "cancelled" | "canceled" | "aborted" | "stopped" | "terminated" | "killed" => {
                Some("cancel")
            }
            "expired" => Some("expire"),
            "interrupted" => Some("interrupt"),
            "skipped" => Some("skip"),
            "postponed" => Some("postpone"),
            "revoked" => Some("revoke"),
            _ => None,
        }
    }
    let restarted = goal_requirement_requests_restart(&requirement.to_lowercase())
        && (text_lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|token| matches!(token, "restarted" | "started" | "running"))
            || ["重启", "启动", "运行中"]
                .iter()
                .any(|word| text_lower.contains(word)));
    let mut hits = Vec::new();
    let segments = text_lower.split(|c: char| {
        matches!(
            c,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | '。'
                | '，'
                | '；'
                | '：'
                | '！'
                | '？'
                | '\n'
                | '\r'
        )
    });
    for segment in segments {
        hits.extend(goal_cjk_predicate_hits(segment, restarted));
        let tokens: Vec<&str> = segment
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|token| !token.is_empty())
            .collect();
        if tokens.is_empty() {
            continue;
        }
        let old_process_context = tokens.windows(2).any(|pair| {
            pair.len() == 2
                && matches!(pair[0], "old" | "previous" | "prior" | "former")
                && matches!(pair[1], "process" | "server" | "instance")
        });
        for (index, &token) in tokens.iter().enumerate() {
            let before = &tokens[..index];
            let prev = before.last().copied().unwrap_or("");
            let next = tokens.get(index + 1).copied().unwrap_or("");
            if matches!(token, "timed" | "time") && next == "out" {
                hits.push("timeout");
            }
            if token == "timeout" {
                // 参数名、赋值和时长不算超时结果，主语后的句末或谓语位置也要查。
                let parameter = matches!(prev, "with" | "of" | "set" | "a" | "an" | "the")
                    || matches!(next, "settings" | "config" | "value")
                    || next.starts_with(|c: char| c.is_ascii_digit())
                    || segment
                        .split("timeout")
                        .nth(1)
                        .is_some_and(|s| s.trim_start().starts_with('='));
                if !parameter && (index == 0 || matches!(next, "" | "after" | "occurred")) {
                    hits.push("timeout");
                }
                continue;
            }
            let Some(family) = english_family(token) else {
                continue;
            };
            if token == "stopped" && restarted && old_process_context
                || token == "skipped" && skipped_detail(before)
            {
                continue;
            }
            // 句首形容词 + 名词 + 被动谓语，或 have + 形容词 + 名词。
            // 限定词和动名词仍可引出主动宾语，如 cancelled the delivery / sending。
            let noun = next.starts_with(|c: char| c.is_ascii_alphabetic())
                && !next.ends_with("ing")
                && !matches!(
                    next,
                    "to" | "the"
                        | "a"
                        | "an"
                        | "this"
                        | "that"
                        | "my"
                        | "our"
                        | "your"
                        | "their"
                        | "it"
                        | "by"
                        | "on"
                        | "at"
                        | "after"
                        | "before"
                );
            if noun
                && (matches!(prev, "have" | "has" | "had")
                    || index == 0
                        && matches!(tokens.get(2), Some(&("were" | "was" | "are" | "is")))
                        && tokens.get(3).is_some_and(|w| {
                            w.ends_with("ed")
                                || w.ends_with("en")
                                || matches!(*w, "sent" | "done" | "run" | "made")
                        }))
            {
                continue;
            }
            // 句首主动式、助动词、失败主语或句末终态。保留 Verified token revoked。
            if index == 0
                || AUX_WORDS.contains(&prev)
                || FAILURE_SUBJECTS.contains(&prev)
                || (next.is_empty() && token != "revoked")
            {
                hits.push(family);
            }
        }
    }
    hits
}

/// 兼容入口（无 requirement 语境）；新代码请用
/// [`goal_terminal_predicate_families_for_requirement`]。
#[allow(dead_code)]
fn goal_terminal_predicate_families(text_lower: &str) -> Vec<&'static str> {
    goal_terminal_predicate_families_for_requirement(text_lower, "")
}

/// 动作动词 → 终态词族（codex R11 B2 #5）：只有要求主动作属于同族才放行该族的
/// 终态谓词（`cancel the meeting` 的 cancelled、`取消会议` 的 已取消）。
fn goal_terminal_family_for_action_verb(verb: &str) -> Option<&'static str> {
    match verb {
        "cancel" | "abort" | "stop" | "terminate" | "kill" => Some("cancel"),
        "expire" => Some("expire"),
        "interrupt" => Some("interrupt"),
        "skip" => Some("skip"),
        "postpone" => Some("postpone"),
        "revoke" => Some("revoke"),
        "取消" | "中止" | "终止" | "停止" | "叫停" => Some("cancel"),
        "中断" => Some("interrupt"),
        "跳过" => Some("skip"),
        "推迟" | "延期" => Some("postpone"),
        "撤销" | "撤回" => Some("revoke"),
        _ => None,
    }
}

/// 只取动作位置的独立英文词，路径、复合文件名和介词后的主题词不授权。
fn goal_ascii_token_position(text_lower: &str, word: &str) -> Option<usize> {
    let token_char =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\');
    text_lower.match_indices(word).find_map(|(pos, _)| {
        let before = &text_lower[..pos];
        let after = &text_lower[pos + word.len()..];
        if before.ends_with(token_char) || after.starts_with(token_char) {
            return None;
        }
        let prefix = before.trim_end();
        let prev = prefix
            .rsplit(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or("");
        let separated = prefix.ends_with([',', '，', ';', '；', ':', '：'])
            || matches!(prev, "and" | "then" | "also" | "or" | "please");
        let first_action = !matches!(
            prev,
            "about" | "on" | "for" | "of" | "in" | "to" | "with" | "regarding" | "over"
        ) && goal_action_verbs(prefix).is_empty();
        (separated || first_action).then_some(pos)
    })
}

/// 只接受句首（含礼貌前缀）或连接词后的中文动作，排除「统计取消订单数」等主题。
fn goal_cjk_action_position(text_lower: &str, word: &str) -> Option<usize> {
    text_lower.match_indices(word).find_map(|(pos, _)| {
        let mut prefix = text_lower[..pos].trim_end();
        while let Some(rest) = ["请", "帮我", "帮忙", "麻烦", "我要", "我想", "先"]
            .iter()
            .find_map(|p| prefix.strip_suffix(p))
        {
            prefix = rest.trim_end();
        }
        (prefix.is_empty()
            || prefix.ends_with([
                '再', '并', '及', '和', '与', '、', '，', ',', '；', ';', '：', ':',
            ])
            || prefix.ends_with("然后")
            || prefix.ends_with("最后")
            || prefix.ends_with("并且"))
        .then_some(pos)
    })
}

/// requirement 的**任一动作位置**是否属于某终态词族（codex R11 B2 #5 / R11 B3 #3）：
/// 不再只看最早动作（`保存配置并停止服务` 的 `停止`、`save config then stop service`
/// 的 `stop` 都算）；仍只认动作位置的族动词，不把主题/修饰/参数位置
/// （`about cancelled orders`、`超时配置`、`timeout settings`）当授权依据。
fn goal_requirement_terminal_families(requirement: &str) -> HashSet<&'static str> {
    let lower = requirement.to_lowercase();
    let mut families: HashSet<&'static str> = HashSet::new();
    for verb in goal_action_verbs(&lower) {
        if let Some(family) = goal_terminal_family_for_action_verb(verb) {
            let positioned = if verb.is_ascii() {
                goal_ascii_token_position(&lower, verb).is_some()
            } else {
                goal_cjk_action_position(&lower, verb).is_some()
            };
            if positioned {
                families.insert(family);
            }
        }
    }
    families
}

/// 要求是否允许某终态词族的完成态作为成功证据（codex R11 B2 #5 / R11 B3 #3）。
/// 此处不再自行合并 fragments：调用方（claim/grounded #6）已按具体片段传入。
fn goal_terminal_family_allowed(requirement: &str, family: &'static str) -> bool {
    goal_requirement_terminal_families(requirement).contains(family)
}

/// 兼容命名（codex R11 B2 命名保留）：返回 requirement 动作位置命中的任一终态族
/// （多族时按固定顺序取首个）；宽松版见 [`goal_requirement_terminal_families`]。
#[allow(dead_code)]
fn goal_requirement_primary_terminal_family(requirement: &str) -> Option<&'static str> {
    const ORDER: &[&str] = &[
        "cancel",
        "expire",
        "timeout",
        "interrupt",
        "skip",
        "postpone",
        "revoke",
    ];
    let families = goal_requirement_terminal_families(requirement);
    ORDER
        .iter()
        .find(|family| families.contains(*family))
        .copied()
}

/// 条件语境检测（codex R9 #26）：`If I approve delete report.md` /
/// `同意后删除 report.md` 这类条件句不是肯定可执行指令——动词与操作数都在，
/// 但授权尚未成立。只认真正的条件/等待批准措辞，不把 will/should 这类软祈使
/// 误判进来（那些仍是可执行指令）。
fn goal_clause_conditional(clause: &str) -> bool {
    let lower = clause.to_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        if matches!(
            word,
            "if" | "unless" | "whether" | "once" | "whenever" | "assuming"
        ) {
            return true;
        }
    }
    for phrase in [
        "in case",
        "in the event",
        "after i approve",
        "upon approval",
    ] {
        if lower.contains(phrase) {
            return true;
        }
    }
    // goal_clause_non_affirmative 已覆盖 如果/假如/假设/若是/若要/若需；这里补
    // 其余条件/等待批准措辞（「批准后」「同意后」= 动作以批准为前提，未批准
    // 不构成授权）。
    const CJK_CONDITIONAL: &[&str] = &[
        "要是",
        "倘若",
        "万一",
        "如果",
        "假如",
        "假设",
        "若是",
        "若要",
        "若需",
        "若我",
        "若你",
        "经我同意",
        "待我同意",
        "待我批准",
        "批准后",
        "同意后",
        "审批后",
        "确认后",
    ];
    CJK_CONDITIONAL.iter().any(|marker| lower.contains(marker))
}

/// 解释/说明语境检测（codex R9 #26）：`Explain how to delete report.md` /
/// `说明一下怎么删除 report.md` 是在请求解释，不是在指令删除——动词服务于
/// 解释请求，不得为破坏性下一步授权。
fn goal_clause_explanatory(clause: &str) -> bool {
    let lower = clause.to_lowercase();
    for word in lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        if matches!(
            word,
            "explain"
                | "explains"
                | "explained"
                | "explanation"
                | "describe"
                | "describes"
                | "describing"
                | "teach"
                | "tutorial"
                | "demonstrate"
        ) {
            return true;
        }
    }
    for phrase in [
        "tell me how",
        "walk me through",
        "show me how",
        "how do i",
        "how to",
        "how can i",
        "how should i",
        "how would i",
        "guide me",
    ] {
        if lower.contains(phrase) {
            return true;
        }
    }
    const CJK_EXPLANATORY: &[&str] = &[
        "解释",
        "说明如何",
        "说明一下",
        "如何",
        "怎么",
        "怎样",
        "举例说明",
        "演示",
        "教我",
    ];
    CJK_EXPLANATORY.iter().any(|marker| lower.contains(marker))
}

/// 疑问句检测（codex R10 #35）：`Can I delete report.md?` 这类提问不是肯定可执行
/// 指令——问号语境、中文疑问语气词与助动词+主语开头的问句一律不得为下一步授权。
fn goal_clause_is_question(clause: &str) -> bool {
    let lower = clause.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower.contains('?') || lower.contains('？') {
        return true;
    }
    const CJK_QUESTION: &[&str] = &[
        "吗",
        "是否",
        "能不能",
        "可不可以",
        "可以吗",
        "要不要",
        "会不会",
        "该不该",
    ];
    if CJK_QUESTION.iter().any(|marker| lower.contains(marker)) {
        return true;
    }
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if words.len() >= 2 {
        const AUX: &[&str] = &[
            "can", "could", "do", "does", "did", "is", "are", "was", "were", "should", "would",
            "will", "shall", "may", "might", "have", "has",
        ];
        const SUBJECT: &[&str] = &["i", "we", "you", "they", "he", "she", "it"];
        if AUX.contains(&words[0]) && SUBJECT.contains(&words[1]) {
            return true;
        }
    }
    false
}

/// 条件句、解释句与疑问句都不构成肯定可执行授权（codex R9 #26 / R10 #35）。
fn goal_clause_non_executable(clause: &str) -> bool {
    goal_clause_conditional(clause)
        || goal_clause_explanatory(clause)
        || goal_clause_is_question(clause)
}

/// 授权源里的引号内容只有「引号内指令」时才置空（codex R9 #26 / R10 #44）：被引用
/// 的指令（把“删除 report.md”翻译成英文）不是授权；被引用的纯文件名/字面操作数
/// （删除“old report.md”、生成“生成 报告.md”这类）保留，避免误伤合法流程或抹掉
/// 引号文件名。与 [`goal_quoted_span_is_instruction`] 同口径区分两类引号跨度。
fn goal_blank_executable_quotes(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let quoted = goal_quoted_spans(&chars);
    if quoted.is_empty() {
        return text.to_string();
    }
    let blankable: Vec<(usize, usize)> = quoted
        .into_iter()
        .filter(|(start, end)| {
            let inner: String = chars[*start..*end].iter().collect();
            goal_quoted_span_is_instruction(&inner)
        })
        .collect();
    if blankable.is_empty() {
        return text.to_string();
    }
    chars
        .iter()
        .enumerate()
        .map(|(idx, ch)| {
            if blankable
                .iter()
                .any(|(start, end)| idx >= *start && idx < *end)
            {
                ' '
            } else {
                *ch
            }
        })
        .collect()
}

/// 下一步必须对应审计列出的未完成事项之一：动作、操作数与收件人身份都要匹配，
/// 不能只因为 remaining 与 next_step 共享同一个文件名就放行（例如
/// remaining=归档 report.md、next_step=发送 report.md 不是同一件事；
/// remaining=发送 report.md 给 Bob、next_step=发送 report.md 给 Alice 也不是
/// 同一件事——收件人身份必须一致，codex R7 #24）。
fn goal_next_step_matches_remaining(remaining: &[String], next_step: &str) -> bool {
    let next = next_step.trim();
    if next.is_empty() {
        return false;
    }
    let next_lower = next.to_lowercase();
    let next_artifacts = goal_artifact_tokens(next);
    let next_actions = goal_action_verbs(&next_lower);
    let next_ops = goal_operation_categories(next);
    let next_recipients = goal_destination_recipients(next, &next_artifacts);
    let next_anchors: Vec<String> = goal_evidence_anchors(next)
        .into_iter()
        .filter(|anchor| anchor.chars().count() >= 2 && !goal_is_generic_requirement_anchor(anchor))
        .filter(|anchor| !goal_incidental_time_anchor(anchor))
        .collect();
    remaining.iter().any(|item| {
        let item = item.trim();
        if item.is_empty() {
            return false;
        }
        let item_lower = item.to_lowercase();
        let item_artifacts = goal_artifact_tokens(item);
        let item_actions = goal_action_verbs(&item_lower);
        let item_ops = goal_operation_categories(item);
        let item_recipients = goal_destination_recipients(item, &item_artifacts);
        let operands_ok = if next_artifacts.is_empty() || item_artifacts.is_empty() {
            true
        } else {
            next_artifacts
                .iter()
                .all(|token| goal_contains_artifact(item, token))
        };
        let next_has_action = !next_actions.is_empty() || !next_ops.is_empty();
        let item_has_action = !item_actions.is_empty() || !item_ops.is_empty();
        let actions_ok = if !next_has_action || !item_has_action {
            true
        } else {
            next_actions
                .iter()
                .any(|action| item_actions.contains(action))
                || next_ops.iter().any(|op| item_ops.contains(*op))
        };
        // 收件人身份（codex R8 #24/#25）：只比较显式目的地；任一侧点名收件人时
        // 两侧必须一致（单侧省略不再视为泛化——省略收件人的步骤不算同一件事），
        // `signed` 这类描述性锚点不再冒充收件人。
        let recipients_ok = if next_recipients.is_empty() && item_recipients.is_empty() {
            true
        } else {
            next_recipients
                .iter()
                .all(|recipient| item_recipients.contains(recipient))
                && item_recipients
                    .iter()
                    .all(|recipient| next_recipients.contains(recipient))
        };
        let text_covers =
            goal_text_covers_requirement(item, next) || goal_text_covers_requirement(next, item);
        if text_covers && operands_ok && actions_ok && recipients_ok {
            return true;
        }
        if operands_ok && actions_ok && recipients_ok {
            if next_artifacts
                .iter()
                .any(|token| goal_contains_artifact(item, token))
            {
                return true;
            }
            if !next_anchors.is_empty() {
                let item_anchors: Vec<String> = goal_evidence_anchors(item)
                    .into_iter()
                    .filter(|anchor| !goal_incidental_time_anchor(anchor))
                    .collect();
                if next_anchors
                    .iter()
                    .any(|anchor| item_anchors.contains(anchor))
                {
                    return true;
                }
            }
        }
        false
    })
}

fn goal_evidence_grounded(
    objective: &str,
    evidence: &str,
    candidate: &str,
    receipts: &str,
) -> bool {
    // 阶段标签可沿用唯一题面，多片段只采用得分唯一最高的要求。
    let concern = goal_requirement_fragment_for_text(objective, evidence).unwrap_or_default();
    if goal_requirement_is_question_check(&concern) {
        // 不滤掉「未完成」「已过期」等结论，但证据仍须原文可查，不能反转结论。
        let norm = goal_normalize_evidence(evidence);
        let Some(polarity) = goal_question_answer_polarity(&concern, evidence) else {
            return false;
        };
        return norm.len() >= 4
            && [candidate, receipts].iter().any(|source| {
                goal_normalize_evidence(source).contains(&norm)
                    && goal_question_answer_polarity(&concern, source) == Some(polarity)
            });
    }
    // codex R11 B2 #1：evidence/candidate/receipts 任一整段含针对该要求的终态
    // 失败谓词即整段拒绝（不能只过滤含终态词的分句而让前半句继续出证）。
    if goal_text_terminal_failure_rejected(evidence, &concern)
        || goal_text_terminal_failure_rejected(candidate, &concern)
        || goal_text_terminal_failure_rejected(receipts, &concern)
    {
        return false;
    }
    // codex R8 #26：否定/假设子句不是肯定完成证据——证据自身须含肯定子句，
    // 候选/回执里为其背书的也必须是肯定子句（`I did not send invoice to Bob`
    // 不得为归一化后的 `send invoice to Bob` 背书）。codex R11 B1 #2：取消/超时等
    // 失败终态同样按非肯定过滤（concern 提供具体目标片段的语境界定）。
    let affirmative_evidence_clauses: Vec<String> = goal_clauses(evidence)
        .into_iter()
        .filter(|clause| !goal_clause_non_affirmative(clause, &concern))
        .collect();
    if affirmative_evidence_clauses.is_empty() {
        return false;
    }
    let effective_evidence = affirmative_evidence_clauses.join("\n");
    let norm = goal_normalize_evidence(&effective_evidence);
    if norm.is_empty() {
        return false;
    }
    let candidate_affirmative: Vec<String> = goal_clauses(candidate)
        .into_iter()
        .filter(|clause| !goal_clause_non_affirmative(clause, &concern))
        .collect();
    let receipts_affirmative: Vec<String> = goal_clauses(receipts)
        .into_iter()
        .filter(|clause| !goal_clause_non_affirmative(clause, &concern))
        .collect();
    let candidate_affirmative_text = candidate_affirmative.join(" ");
    let receipts_affirmative_text = receipts_affirmative.join(" ");
    let candidate_norm = goal_normalize_evidence(&candidate_affirmative_text);
    let receipts_norm = goal_normalize_evidence(&receipts_affirmative_text);
    let artifacts = goal_artifact_tokens(&effective_evidence);
    // 证据中的操作词也必须在交付正文或成功回执中有出处（不能仅凭文件名背书）。
    let operations = goal_operation_categories(&effective_evidence);
    // 点名产物时，收件人/对象身份也必须同处出证（codex R7 #25）。
    let recipients = goal_effect_recipients(&effective_evidence, &artifacts);
    if !artifacts.is_empty() {
        if operations.is_empty() && recipients.is_empty() {
            // 纯产物验收：任意单处出现即可（沿用旧语义；仍只认肯定子句）。
            return artifacts.iter().all(|token| {
                goal_contains_artifact(&candidate_affirmative_text, token)
                    || goal_contains_artifact(&receipts_affirmative_text, token)
            });
        }
        // codex R7 #25：操作与其操作数（文件/路径 + 收件人）必须在【同一条】
        // 证据子句或同一份结构化回执里同时出现——候选 stating “report.md 已生成、
        // notes.md 已校对” 不得把两处出处拼起来为捏造的「校对 report.md」背书。
        let mut clauses = candidate_affirmative
            .into_iter()
            .chain(receipts_affirmative);
        let grounded_in_single_clause = clauses.any(|clause| {
            let clause_ops = goal_operation_categories(&clause);
            let operations_ok =
                operations.is_empty() || operations.iter().all(|op| clause_ops.contains(*op));
            let artifacts_ok = artifacts
                .iter()
                .all(|token| goal_contains_artifact(&clause, token));
            let recipients_ok = recipients.is_empty() || {
                // codex R10 #37：两侧比较完整的归一化目的地列表——`to Alice Smith`
                // 的完整收件人是 `alice smith`，只写 `Alice` 的证据不得为它出证，
                // 全名证据也不得因词锚捷径被拒。发送者位置的 from Alice 不是目的地。
                let evidence_destinations =
                    goal_destination_recipients(&effective_evidence, &artifacts);
                let clause_destinations =
                    goal_destination_recipients(&clause, &goal_artifact_tokens(&clause));
                let expected: Vec<String> = if evidence_destinations.is_empty() {
                    recipients.clone()
                } else {
                    evidence_destinations
                };
                let expected: std::collections::HashSet<String> = expected
                    .iter()
                    .map(|name| goal_normalize_destination(name))
                    .collect();
                let actual: std::collections::HashSet<String> = clause_destinations
                    .iter()
                    .map(|name| goal_normalize_destination(name))
                    .collect();
                !actual.is_empty() && actual == expected
            };
            operations_ok && artifacts_ok && recipients_ok
        });
        return grounded_in_single_clause;
    }
    // 无文件时，归一化子串也不能把 Bob Smith 认作 Bob。
    let destinations = goal_destination_recipients(&effective_evidence, &artifacts);
    if !destinations.is_empty() {
        return norm.len() >= 4
            && candidate_affirmative
                .iter()
                .chain(&receipts_affirmative)
                .any(|clause| {
                    goal_normalize_evidence(clause).contains(&norm)
                        && goal_text_names_destinations(clause, &destinations)
                        && goal_operations_cover(&effective_evidence, clause)
                });
    }
    if !operations.is_empty() {
        let mut context_ops = goal_operation_categories(&candidate_affirmative_text);
        context_ops.extend(goal_operation_categories(&receipts_affirmative_text));
        if !operations.iter().all(|op| context_ops.contains(*op)) {
            return false;
        }
    }
    norm.len() >= 4 && (candidate_norm.contains(&norm) || receipts_norm.contains(&norm))
}
/// 从目标文本拆分原始要求条目（编号列表 / 分号 / 「先…再…最后」）。
/// 不截断条目数：目标里的每一条原始要求都必须保留，否则完成度会被低估。
/// 独立可执行连言拆分（codex R9 #29）：`review budget and review timeline` 是两条
/// 独立要求——两侧各自带动作词/操作类别时按 " and " 拆开，完成覆盖分别要求各自
/// 的操作数（单个已完成条目 + 单条证据不再能同时满足两条）。引号内容与产物
/// token 内的 and 不拆（`"sales and costs.md"` 是一个文件名）；单侧无动作
/// （`budget and timeline`）不拆（不是独立可执行的连言）。
fn goal_split_actionable_ascii_conjuncts(piece: &str) -> Vec<String> {
    let trimmed = piece.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() < 5 {
        return vec![trimmed.to_string()];
    }
    let quoted = goal_quoted_spans(&chars);
    let artifacts = goal_artifact_ranges(&chars);
    let protected = |idx: usize| -> bool {
        quoted
            .iter()
            .chain(artifacts.iter())
            .any(|(start, end)| idx >= *start && idx < *end)
    };
    let is_and_at = |i: usize| -> bool {
        chars[i] == ' '
            && chars[i + 1].eq_ignore_ascii_case(&'a')
            && chars[i + 2].eq_ignore_ascii_case(&'n')
            && chars[i + 3].eq_ignore_ascii_case(&'d')
            && chars[i + 4] == ' '
    };
    let mut split_at: Option<usize> = None;
    for i in 0..=(chars.len() - 5) {
        if is_and_at(i)
            && !protected(i)
            && !protected(i + 4)
            && !goal_recipient_list_continues(
                &chars[..i].iter().collect::<String>(),
                "and",
                &chars[i + 5..].iter().collect::<String>(),
            )
        {
            split_at = Some(i);
            break;
        }
    }
    let Some(pos) = split_at else {
        return vec![trimmed.to_string()];
    };
    let left = chars[..pos].iter().collect::<String>().trim().to_string();
    let right = chars[pos + 5..]
        .iter()
        .collect::<String>()
        .trim()
        .to_string();
    // 两侧都独立可执行（各自带动作词或操作类别）才拆。
    let actionable = |text: &str| -> bool {
        !goal_action_verbs(&text.to_lowercase()).is_empty()
            || !goal_operation_categories(text).is_empty()
    };
    if left.is_empty() || right.is_empty() || !actionable(&left) || !actionable(&right) {
        return vec![trimmed.to_string()];
    }
    let mut parts = goal_split_actionable_ascii_conjuncts(&left);
    parts.extend(goal_split_actionable_ascii_conjuncts(&right));
    parts
}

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
                // codex R10 #39：编号列表项同样按独立可执行连言拆分——列表分支
                // 此前直接整条入账，绕过了内层 `and` 拆分。
                for part in goal_split_actionable_ascii_conjuncts(item) {
                    if !fragments.iter().any(|existing| existing == &part) {
                        fragments.push(part);
                    }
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
    // 逐字符切分：引号内与路径/产物 token 内的 `和` / `+` 等字面字符不得当分隔符
    // （report+final.md、报告和总结.md 必须保持完整文件名）。
    let chars: Vec<char> = trimmed.chars().collect();
    let protected = goal_protected_requirement_ranges(&chars);
    const MARKERS: &[&str] = &[
        "以及", "然后", "接着", "最后", "和", "、", "+", "；", ";", "，", ",", "再", "\n",
    ];
    let mut pieces: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let inside = protected.iter().any(|(start, end)| i >= *start && i < *end);
        let marker_len = if inside {
            None
        } else {
            MARKERS.iter().find_map(|marker| {
                // 动作后直接跟「和纸」一类操作数时不能从「和」拆成两个要求。
                if *marker == "和"
                    && goal_action_verbs(&current)
                        .iter()
                        .any(|verb| current.ends_with(*verb))
                    && goal_quoted_leading_action_verb(&chars[i + 1..].iter().collect::<String>())
                        .is_none()
                {
                    return None;
                }
                let marker_chars: Vec<char> = marker.chars().collect();
                let end = i.checked_add(marker_chars.len())?;
                if end <= chars.len() && chars[i..end] == marker_chars[..] {
                    if goal_recipient_list_continues(
                        &current,
                        marker,
                        &chars[end..].iter().collect::<String>(),
                    ) {
                        return None;
                    }
                    Some(marker_chars.len())
                } else {
                    None
                }
            })
        };
        if let Some(len) = marker_len {
            pieces.push(std::mem::take(&mut current));
            i += len;
            continue;
        }
        current.push(chars[i]);
        i += 1;
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    // codex R9 #29：独立可执行连言（两侧各带动词的 " and "）拆成独立要求，
    // 覆盖计数分别要求各自的操作数。
    let pieces: Vec<String> = pieces
        .into_iter()
        .flat_map(|piece| goal_split_actionable_ascii_conjuncts(&piece))
        .collect();
    let fragments: Vec<String> = pieces
        .into_iter()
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

/// 文本是否点名要求的目的地收件人（codex R8 #25 / R10 #37）：两侧都按**完整**
/// 归一化目的地列表比较（`Alice Smith` 与 `Alice` 不是同一收件人）；不再用不受限
/// 的词锚捷径（`from Alice` 的发送者位置或部分词都不算点名目的地）。
fn goal_text_names_destinations(text: &str, recipients: &[String]) -> bool {
    if recipients.is_empty() {
        return true;
    }
    let destinations = goal_destination_recipients(text, &goal_artifact_tokens(text));
    let normalized_destinations: Vec<String> = destinations
        .iter()
        .map(|destination| goal_normalize_destination(destination))
        .collect();
    normalized_destinations.len() == recipients.len()
        && recipients.iter().all(|recipient| {
            normalized_destinations.contains(&goal_normalize_destination(recipient))
        })
}

fn goal_text_covers_requirement(requirement: &str, completed: &str) -> bool {
    let req = goal_normalize_evidence(requirement);
    if req.is_empty() {
        return false;
    }
    if goal_requirement_is_question_check(requirement) {
        return goal_question_answer_covers(requirement, completed);
    }
    // codex R11 B2 #1：终态失败谓词作用于整段文本——不能只过滤含终态词的分句而让
    // 「成功前半句」继续通过（`Send report.md to Bob. Delivery cancelled.`）。
    if goal_text_terminal_failure_rejected(completed, requirement) {
        return false;
    }
    // codex R8 #26：否定/假设子句不构成完成证据（`I did not send invoice to Bob`
    // 不得覆盖 `send invoice to Bob`）。
    let affirmative_clauses: Vec<String> = goal_clauses(completed)
        .into_iter()
        .filter(|clause| !goal_clause_non_affirmative(clause, requirement))
        .collect();
    if affirmative_clauses.is_empty() {
        return false;
    }
    // 点名了产物（文件/路径）的要求必须用精确产物身份匹配：不能靠共享动词
    // “生成”把 a.md 的证据算到 b.md 头上；同一个文件的不同验收条件（generate
    // report.md / proofread report.md）还必须匹配各自的操作类别。
    let req_artifacts = goal_artifact_tokens(requirement);
    // codex R8 #25：要求点名了收件人/目的地时，证据必须点名同一目的地。
    let req_destinations = goal_destination_recipients(requirement, &req_artifacts);
    if !req_artifacts.is_empty() {
        // codex R7 #25：操作必须与其操作数落在 completed 的【同一条】子句里，
        // 「已生成 report.md，并校对了 notes.md」不得为「校对 report.md」背书
        // （不再把整段 completed 的操作类别与任意位置出现的产物拼在一起）。
        return affirmative_clauses.into_iter().any(|clause| {
            req_artifacts
                .iter()
                .all(|token| goal_contains_artifact(&clause, token))
                && goal_operations_cover(requirement, &clause)
                && goal_text_names_destinations(&clause, &req_destinations)
        });
    }
    let affirmative = affirmative_clauses.join(" ");
    let done = goal_normalize_evidence(&affirmative);
    if done.is_empty() {
        return false;
    }
    if !goal_operations_cover(requirement, &affirmative) {
        return false;
    }
    if !goal_text_names_destinations(&affirmative, &req_destinations) {
        return false;
    }
    let done_anchors = goal_evidence_anchors(&affirmative);
    // codex R10 #39 / R11 B1 #1：实质性操作数锚点（去动作词）判定必须排在所有子串
    // 捷径之前——`review budget` 与 `review timeline` 不得靠共享动作词 `review`
    // 互相覆盖，也不能被 `req.contains(&done)` 的旧捷径（`"reviewbudget"` 含
    // `"review"`）绕过；要求有多项操作数时全部都必须出现，避免单操作数证据覆盖
    // 复合要求。
    let substantive = goal_substantive_requirement_anchors(requirement);
    if !substantive.is_empty() {
        // 连字符、下划线和空白按相同分词口径比较。
        let done_anchor_tokens = goal_anchor_token_set(&done_anchors);
        return substantive
            .iter()
            .all(|anchor| goal_substantive_anchor_covered(anchor, &done_anchor_tokens));
    }
    if done.contains(&req) {
        return true;
    }
    if req.contains(&done) && done.chars().count() >= 4 {
        return true;
    }
    let req_anchors = goal_evidence_anchors(requirement);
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
        "中止",
        "终止",
        "叫停",
        "中断",
        "跳过",
        "推迟",
        "延期",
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
        "撤销",
        "撤回",
        "继续",
        "完成",
        "校对",
        "审阅",
        "审校",
        "归档",
        "存档",
        "备份",
        "翻译",
        "评估",
        "验证",
        "校验",
        "核实",
        "复核",
        "审核",
        "起草",
        "产出",
        "制作",
        "汇总",
        "统计",
        "提取",
        "排查",
        "调试",
        "审校",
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
        "abort",
        "terminate",
        "kill",
        "interrupt",
        "expire",
        "revoke",
        "skip",
        "postpone",
        "clean",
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
        "generate",
        "proofread",
        "archive",
        "draft",
        "produce",
        "verify",
        "validate",
        "translate",
        "summarize",
        "inspect",
        "analyze",
        "assess",
        "prepare",
        "deliver",
        "grade",
        "proof",
        "polish",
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

/// 字符区间 → 字节区间（同一字符串内）：供按字节 offset 的 `find` 切分保护
/// 引号内容与产物 token（codex R9 #33：引号工件 span 贯穿所有切分 pass）。
fn goal_protected_byte_ranges(clause: &str) -> Vec<(usize, usize)> {
    let chars: Vec<char> = clause.chars().collect();
    goal_quoted_spans(&chars)
        .into_iter()
        .chain(goal_artifact_ranges(&chars))
        .map(|(start, end)| {
            let byte_start: usize = chars[..start].iter().map(|c| c.len_utf8()).sum();
            let byte_end = byte_start
                + chars[start..end]
                    .iter()
                    .map(|c| c.len_utf8())
                    .sum::<usize>();
            (byte_start, byte_end)
        })
        .collect()
}

/// 按空白包围的连词切分授权子句（`send report.md to Alice and send notes.md
/// to Bob` 必须拆成两个动作-操作数组合）；保留原有标点分句。codex R9 #33：
/// 引号内与产物 token 内的连词不拆——`"sales and costs.md"` 是一个文件名。
fn goal_split_ascii_conjunction(clause: &str, conjunction: &str) -> Vec<String> {
    let lower = clause.to_ascii_lowercase();
    let needle = conjunction.to_ascii_lowercase();
    let protected = goal_protected_byte_ranges(clause);
    let in_protected = |byte_idx: usize| -> bool {
        protected
            .iter()
            .any(|(start, end)| byte_idx >= *start && byte_idx < *end)
    };
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut search = 0usize;
    while let Some(offset) = lower[search..].find(needle.as_str()) {
        let abs = search + offset;
        if !in_protected(abs)
            && !in_protected(abs + needle.len().saturating_sub(1))
            && !goal_recipient_list_continues(
                &lower[start..abs],
                &needle,
                &lower[abs + needle.len()..],
            )
        {
            parts.push(clause[start..abs].trim().to_string());
            start = abs + needle.len();
        }
        search = start.max(abs + needle.len());
    }
    parts.push(clause[start..].trim().to_string());
    parts.into_iter().filter(|part| !part.is_empty()).collect()
}

/// 英文句点分句（codex R7 #23 / R8 #23）：只有 `. ` + 空白 + ASCII 字母才是句子
/// 边界（`send report.md to Alice. Send notes.md to Bob` 拆两句）；`report.md`
/// 的句点后直接跟字母（无空白）不是句子边界，产物区间与引号区间内的句点同样不拆。
/// CJK 句子已有 `。` 分句，这里只认 ASCII 字母避免「和」误断。
fn goal_split_sentence_periods(clause: &str) -> Vec<String> {
    if !clause.contains('.') {
        return vec![clause.to_string()];
    }
    let chars: Vec<char> = clause.chars().collect();
    let quoted = goal_quoted_spans(&chars);
    let artifacts = goal_artifact_ranges(&chars);
    let protected = |idx: usize| -> bool {
        quoted
            .iter()
            .chain(artifacts.iter())
            .any(|(start, end)| idx >= *start && idx < *end)
    };
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '.' && !protected(i) {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            // 句点后必须真有空白（`j > i + 1`）：`report.md` 的点后直接是 `md`，
            // 不是句子边界。
            if j > i + 1 && j < chars.len() && chars[j].is_ascii_alphabetic() && !protected(j) {
                parts.push(current.clone());
                current.clear();
                i = j;
                continue;
            }
        }
        current.push(ch);
        i += 1;
    }
    parts.push(current);
    parts
        .into_iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

/// 无空白中文连词分句（codex R7 #23）：连词两侧【都含动作动词】才拆——
/// `发送report.md给Alice和发送notes.md给Bob` 拆成两个动作-收件人组合；
/// 文件名内的连词（`报告和总结.md`）、单个动作的多个收件人
/// （`发送report.md给Alice和Bob`）两侧不同时带动词，保持完整。
/// 无空白中文连词分句（codex R7 #23）：连词两侧【都含动作动词】才拆——
/// `发送report.md给Alice和发送notes.md给Bob` 拆成两个动作-收件人组合；
/// 文件名内的连词（`报告和总结.md`）、单个动作的多个收件人
/// （`发送report.md给Alice和Bob`）两侧不同时带动词，保持完整。
/// codex R9 #33：引号内容与产物 token 内的连词同样不拆。
fn goal_split_cjk_conjunction_clauses(clause: &str, conjunction: &str) -> Vec<String> {
    if !clause.contains(conjunction) {
        return vec![clause.to_string()];
    }
    let protected = goal_protected_byte_ranges(clause);
    let in_protected = |byte_idx: usize| -> bool {
        protected
            .iter()
            .any(|(start, end)| byte_idx >= *start && byte_idx < *end)
    };
    let mut search = 0usize;
    while let Some(rel) = clause[search..].find(conjunction) {
        let abs = search + rel;
        let conj_end = abs + conjunction.len();
        search = conj_end;
        if abs == 0 || conj_end >= clause.len() || in_protected(abs) {
            continue;
        }
        let (left, right) = (&clause[..abs], &clause[conj_end..]);
        // “最后核对并列出待办”共用右侧宾语。左侧已有独立宾语时仍分句核对。
        let left = left.trim();
        let first = ["最后", "然后", "接着", "先", "再", "请"]
            .iter()
            .find_map(|prefix| left.strip_prefix(prefix))
            .unwrap_or(left)
            .trim();
        if matches!(conjunction, "并" | "并且" | "和" | "及" | "以及")
            && goal_action_verbs(first).contains(&first)
            && goal_quoted_leading_action_verb(right.trim_start()).is_some()
        {
            continue;
        }
        if !goal_recipient_list_continues(left, conjunction, right)
            && !goal_action_verbs(&left.to_lowercase()).is_empty()
            && !goal_action_verbs(&right.to_lowercase()).is_empty()
        {
            let mut parts = goal_split_cjk_conjunction_clauses(left, conjunction);
            parts.extend(goal_split_cjk_conjunction_clauses(right, conjunction));
            return parts;
        }
    }
    vec![clause.to_string()]
}

fn goal_clauses(text: &str) -> Vec<String> {
    // 第一段标点切分按字符扫描，引号内的句读不拆（codex R9 #33：
    // `"生成 a.md，然后生成 b.md"` 的引号工件 span 贯穿所有切分 pass）。
    let chars: Vec<char> = text.chars().collect();
    let quoted = goal_quoted_spans(&chars);
    let in_quoted = |idx: usize| {
        quoted
            .iter()
            .any(|(start, end)| idx >= *start && idx < *end)
    };
    let mut clauses: Vec<String> = Vec::new();
    let mut current = String::new();
    for (idx, ch) in chars.iter().copied().enumerate() {
        if matches!(
            ch,
            '。' | '！' | '!' | '？' | '?' | '；' | ';' | '，' | ',' | '\n' | '\r'
        ) && !in_quoted(idx)
        {
            // codex R10 #35：条件从句的辖域跨越逗号/换行/分号——`If I approve, delete
            // report.md` 不得在逗号处拆成独立授权句；保留条件头与后续动作在同一
            // 子句里，后续 conjunction 拆分对条件子句同样不拆（见下）。
            let separator_joins_condition = matches!(ch, '；' | ';' | '，' | ',' | '\n' | '\r');
            let comma_joins = matches!(ch, ',' | '，') && {
                let tail = chars[idx + 1..].iter().collect::<String>();
                let next = tail.trim_start().to_ascii_lowercase();
                let coordinated_ban = goal_clause_prohibitive(&current)
                    && [
                        "and ", "or ", "then ", "also ", "并", "和", "或", "及", "以及", "再",
                        "然后",
                    ]
                    .iter()
                    .any(|join| next.starts_with(join));
                coordinated_ban || goal_recipient_list_continues(&current, &ch.to_string(), &tail)
            };
            if (separator_joins_condition && goal_clause_conditional(&current)) || comma_joins {
                current.push(ch);
                continue;
            }
            // 问号属于句子的疑问语态：保留在子句尾部供疑问句检测（不能丢掉）。
            if matches!(ch, '？' | '?') {
                current.push(ch);
            }
            clauses.push(std::mem::take(&mut current));
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        clauses.push(current);
    }
    let mut clauses: Vec<String> = clauses
        .into_iter()
        .map(|clause| clause.trim().to_string())
        .filter(|clause| !clause.is_empty())
        .collect();
    // 英文句点分句（codex R7 #23）：句号也是句子边界。条件子句不拆（codex R10
    // #35：`If I approve, ... and ...` 的辖域贯穿整个条件句，拆开会产生独立授权句）。
    let mut dotted = Vec::new();
    for clause in &clauses {
        if goal_clause_conditional(clause) || goal_clause_is_question(clause) {
            dotted.push(clause.clone());
        } else {
            dotted.extend(goal_split_sentence_periods(clause));
        }
    }
    clauses = dotted;
    for conjunction in [
        " and ", " then ", " also ", " but ", " 和 ", " 以及 ", " 并且 ", " 同时 ", " 然后 ",
        " 接着 ",
    ] {
        let mut split = Vec::new();
        for clause in clauses {
            if goal_clause_conditional(&clause)
                || goal_clause_is_question(&clause)
                || (conjunction != " but " && goal_clause_prohibitive(&clause))
            {
                split.push(clause);
            } else {
                split.extend(goal_split_ascii_conjunction(&clause, conjunction));
            }
        }
        clauses = split;
    }
    // 无空白中文连词分句（codex R7 #23）：仅当两侧都是动作子句才拆，避免把
    // 文件名里的连词当分隔符。先长后短，避免「并且」被「并」截断。条件子句不拆
    // （codex R10 #35）。
    for conjunction in [
        "以及", "并且", "同时", "然后", "接着", "和", "及", "并", "且",
    ] {
        let mut split = Vec::new();
        for clause in clauses {
            if goal_clause_conditional(&clause)
                || goal_clause_is_question(&clause)
                || goal_clause_prohibitive(&clause)
            {
                split.push(clause);
            } else {
                split.extend(goal_split_cjk_conjunction_clauses(&clause, conjunction));
            }
        }
        clauses = split;
    }
    clauses
}

fn goal_clause_prohibitive(clause: &str) -> bool {
    // 只规范语态匹配用的副本，文件名与操作数仍按原文匹配。
    let mut cleaned = clause
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .replace('’', "'");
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
        "不允许",
        "不准",
        "未经许可",
        "无需",
        "不用",
        "不必",
        "do not",
        "don't",
        "never",
        "avoid",
        "must not",
        "mustn't",
        "cannot",
        "couldn't",
        "wouldn't",
        "won't",
        "can't",
        "may not",
        "should not",
        "shouldn't",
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
    // codex R9 #26：引号内的指令文本先置空（不是授权）；条件句（If I approve …）
    // 与解释句（Explain how to …）不是肯定可执行指令，明确的条件禁令仍能收紧授权——
    // 动词+操作数齐备但不构成授权语境。
    let source = goal_blank_executable_quotes(&format!("{objective}\n{user_authorized}"));
    let clauses = goal_clauses(&source);
    let positive: Vec<String> = clauses
        .iter()
        .filter(|clause| !goal_clause_prohibitive(clause) && !goal_clause_non_executable(clause))
        .cloned()
        .collect();
    let prohibitive: Vec<String> = clauses
        .iter()
        // 条件不是正向授权，但条件中的明确禁令仍应约束旧授权。
        .filter(|clause| {
            goal_clause_prohibitive(clause)
                && !goal_clause_explanatory(clause)
                && !goal_clause_is_question(clause)
        })
        .cloned()
        .collect();
    if positive.is_empty() {
        return false;
    }
    let actions = goal_action_verbs(&next_lower);
    let next_ops = goal_operation_categories(next_step);
    let artifacts: Vec<String> = goal_artifact_tokens(next_step);
    // codex R10 #36：完整目的地操作数（`send report.md to Alice`）必须与原始授权
    // 子句里的**目的地位置**一致——`send report.md from Alice to Bob` 的 Alice 是
    // 发送者，不构成投递给 Alice 的授权。
    let next_destinations = goal_destination_recipients(next_step, &artifacts);
    let required_anchors: Vec<String> = goal_evidence_anchors(next_step)
        .into_iter()
        .filter(|anchor| anchor.chars().count() >= 2 && !goal_is_generic_requirement_anchor(anchor))
        .collect();
    let clause_authorizes_all = |clause: &str| -> bool {
        let clause_lower = clause.to_lowercase();
        let clause_ops = goal_operation_categories(clause);
        if !next_destinations.is_empty() || next_ops.contains("send") {
            let clause_destinations =
                goal_destination_recipients(clause, &goal_artifact_tokens(clause));
            if clause_destinations.len() != next_destinations.len()
                || !next_destinations
                    .iter()
                    .all(|name| clause_destinations.contains(name))
            {
                return false;
            }
        }
        // codex R8 #24：有明确动作词时必须逐字命中该动作（类别回退仅在识别不到
        // 动作词时才用）——`clean customer data` 不能凭共享类别为 `delete
        // customer data` 授权，危险动作需要针对具体动作与操作数的显式授权。
        let actions_ok = if actions.is_empty() {
            next_ops.is_empty() || next_ops.iter().all(|op| clause_ops.contains(*op))
        } else {
            actions
                .iter()
                .all(|action| goal_clause_mentions_action(&clause_lower, action))
        };
        if !actions_ok {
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
        let clause_ops = goal_operation_categories(clause);
        // 禁止子句提到本动作（即使只说 it 这种模糊指代、没有字面产物）⇒
        // 无法证明它不适用于本下一步，保守拒绝自动推进。
        if actions
            .iter()
            .any(|action| goal_clause_mentions_action(&clause_lower, action))
            || (!next_ops.is_empty() && clause_ops.iter().any(|op| next_ops.contains(*op)))
        {
            return true;
        }
        // 点名了本产物但子句没有任何可识别动作（如“not report.md”）同样模糊。
        let clause_has_action = !goal_action_verbs(&clause_lower).is_empty();
        !clause_has_action
            && artifacts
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
fn goal_text_has_unfinished_marker(text: &str, objective: &str) -> bool {
    // 先剔除引用内容与文件名/路径 token：`todo.md`、`pending.csv`、`"待确认"`
    // 是产物名或引用文本，不是未完成状态声明。
    let cleaned = goal_strip_quoted_and_artifacts(text);
    let lower = cleaned.to_lowercase();
    // codex R8 #50：按子句判断否定——中文前缀沿用旧规则（无/没有/不存在/不是），
    // 英文识别子句级否定词（`No pending items.` / `Nothing pending.`），并在转折
    // 连词后重新起算（`No pending bugs but pending review` 仍是未完成）。
    let prefix_is_negated = |abs: usize| -> bool {
        let prefix = lower[..abs]
            .rsplit([
                '。', '.', '！', '!', '？', '?', '；', ';', '，', ',', ':', '：', '\n', '\r',
            ])
            .next()
            .unwrap_or("");
        let mut scoped = prefix;
        let mut last_break = 0usize;
        for sep in [
            " but ",
            " however ",
            " yet ",
            " though ",
            " while ",
            " whereas ",
            " 但是",
            " 但",
            "然而",
        ] {
            if let Some(pos) = prefix.rfind(sep) {
                let end = pos + sep.len();
                if end > last_break {
                    last_break = end;
                }
            }
        }
        if last_break > 0 {
            scoped = &prefix[last_break..];
        }
        let tail: String = scoped
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if tail.ends_with('无')
            || tail.ends_with("没有")
            || tail.ends_with("不存在")
            || tail.ends_with("不是")
        {
            return true;
        }
        // codex R9 #35：英文否定词只绑定到标记自身短语所在的独立连言——
        // `No errors and approval pending.` 里 `no` 属于第一个连言，不得压制
        // 第二个连言里的 `approval pending`（否则未决审批被误判成无）。
        let mut conjunct_scoped = scoped;
        let mut last_conjunct = 0usize;
        for sep in [" and ", " or ", "以及", "并且", "同时", "、"] {
            if let Some(pos) = conjunct_scoped.rfind(sep) {
                let end = pos + sep.len();
                if end > last_conjunct {
                    last_conjunct = end;
                }
            }
        }
        if last_conjunct > 0 {
            conjunct_scoped = &conjunct_scoped[last_conjunct..];
        }
        conjunct_scoped
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
            .filter(|word| !word.is_empty())
            .any(|word| {
                matches!(
                    word,
                    "no" | "not"
                        | "none"
                        | "nothing"
                        | "nobody"
                        | "nowhere"
                        | "never"
                        | "without"
                        | "zero"
                        | "neither"
                        | "nor"
                ) || word.ends_with("n't")
            })
    };
    for marker in GOAL_CJK_STATUS_MARKERS {
        let mut from = 0usize;
        while let Some(pos) = lower[from..].find(marker) {
            let abs = from + pos;
            // 「列出尚未完成的任务」的定语和「任务是否完成」的结论不是新待办。
            // 只豁免本次命中的短语，其他待确认、进行中等标记仍独立检查。
            let topic = matches!(*marker, "尚未完成" | "还未完成")
                && ((lower[abs + marker.len()..].starts_with('的') && objective.contains(marker))
                    || (goal_requirement_is_question_check(objective)
                        && goal_question_answer_covers(objective, &lower[..abs + marker.len()])));
            if !topic && !prefix_is_negated(abs) {
                return true;
            }
            from = abs + marker.len();
        }
    }
    let is_word_char = |ch: Option<char>| {
        ch.is_some_and(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '\\' | '+')
        })
    };
    // 句末句号不是文件名字符（codex R7 #41）：`Approval pending.` 的句点不得把
    // `pending` 边界判定成文件名内部；只有句号后紧跟文件名字符（pending.txt）
    // 才算文件名的一部分。
    let is_terminal_or_separator_after = |idx: usize| -> bool {
        match lower[idx..].chars().next() {
            None => true,
            Some('.') => match lower[idx + 1..].chars().next() {
                None => true,
                Some(next) => {
                    !(next.is_ascii_alphanumeric() || matches!(next, '_' | '-' | '/' | '\\' | '+'))
                }
            },
            Some(c) => !is_word_char(Some(c)),
        }
    };
    for marker in ["todo", "pending"] {
        let mut from = 0usize;
        while let Some(pos) = lower[from..].find(marker) {
            let abs = from + pos;
            let before = lower[..abs].chars().next_back();
            let after_index = abs + marker.len();
            if !is_word_char(before)
                && is_terminal_or_separator_after(after_index)
                && !prefix_is_negated(abs)
            {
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

/// 把引号内的引用文本替换为空格（保持字符位置）：引用内容不是用户指令
/// （`把“不用每阶段确认”翻译成英文` 不得撤销确认策略，codex R8 #29）。
fn goal_blank_quoted(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let quoted = goal_quoted_spans(&chars);
    if quoted.is_empty() {
        return text.to_string();
    }
    chars
        .iter()
        .enumerate()
        .map(|(idx, ch)| {
            if quoted
                .iter()
                .any(|(start, end)| idx >= *start && idx < *end)
            {
                ' '
            } else {
                *ch
            }
        })
        .collect()
}

/// 用户是否在目标里明确要求「每阶段等我确认」（例如“每阶段确认”“逐步确认”）。
/// 处理否定（“不用每阶段确认”）与“每一步”等说法；`Do not proceed without my
/// confirmation after each stage` 是双重否定要求，不能按 `without my confirmation`
/// 误判成撤销。引号内引用文本不参与判定（codex R8 #29）。
/// codex R9 #34：按拆分后的确认指令判定——`No need to confirm the filename,
/// but wait for my confirmation after each stage.` 的撤销短语只作用于自己的
/// scope，第二从句的阶段确认要求不失效（任一非撤销从句要求阶段确认即为要求）。
fn goal_requires_stage_confirmation(objective: &str) -> bool {
    goal_confirmation_directives(objective)
        .iter()
        .any(|directive| goal_positive_confirmation(directive))
}

fn goal_positive_confirmation(directive: &str) -> bool {
    if goal_confirmation_revoked(directive)
        || goal_confirmation_is_question(directive)
        || goal_clause_explanatory(directive)
    {
        return false;
    }
    let lower = directive.to_lowercase();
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
            let stripped_once = trimmed_line.trim_start_matches(['请', '先', ' ', '\t']);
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

const GOAL_CONFIRMATION_REVOCATION_PHRASES: &[&str] = &[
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
    "不用等我确认",
    "无需确认",
    "不必确认",
    "不用每步确认",
    "不用每一步确认",
    "无需逐步确认",
];

/// 撤销短语是否被同一子句内前缀的否定词双重否定（`Do not advance without my
/// confirmation after each stage` 实际是要求确认，不是撤销；codex R7 #28）。
/// 否定词按一般规则识别（不限于「proceed/continue」这类有限动词清单），
/// 覆盖 `Do not advance without…` / `Never send anything without…` 等任意动词。
/// 撤销短语自身的开头否定（不用/无需/不要）不计入：只检查短语之前的前缀，
/// 且前缀按句读切到最后一段，逗号隔开的独立指令不受殃及。
fn goal_confirmation_revocation_is_double_negative(lower: &str, index: usize) -> bool {
    let prefix = &lower[..index];
    let clause = prefix
        .rsplit([
            '。', '.', '！', '!', '？', '?', '；', ';', '，', ',', '\n', '\r',
        ])
        .next()
        .unwrap_or(prefix);
    const NEGATIONS: &[&str] = &[
        "do not",
        "don't",
        "does not",
        "doesn't",
        "cannot",
        "can't",
        "must not",
        "mustn't",
        "should not",
        "shouldn't",
        "will not",
        "won't",
        "shall not",
        "shan't",
        "never",
        "without",
        "不要",
        "不能",
        "不得",
        "不许",
        "禁止",
        "严禁",
        "勿",
    ];
    NEGATIONS.iter().any(|pattern| clause.contains(pattern))
}

/// 用户是否显式撤销了“每阶段等我确认”的要求。引号内引用内容不参与判定
/// （codex R8 #29）。
fn goal_confirmation_revoked(text: &str) -> bool {
    let blanked = goal_blank_quoted(text);
    let lower = blanked.to_lowercase();
    GOAL_CONFIRMATION_REVOCATION_PHRASES.iter().any(|phrase| {
        lower
            .match_indices(*phrase)
            .any(|(index, _)| !goal_confirmation_revocation_is_double_negative(&lower, index))
    })
}

/// 按到达顺序拆分确认指令（换行与句末标点；保留逗号内的整句语义，
/// 避免“查一下天气，不用确认”被拆成独立确认命令）。句末标点（含问号）
/// 保留在指令内：问号是句子的语态，「不用每阶段确认？」是提问不是撤销，
/// 拆分时把问号丢掉会让提问被当成撤销命令（codex R7 #28）。
/// codex R8 #29：引号内引用文本先置空（不是指令）；ASCII 句点按真实句界
/// （后随空白 + ASCII 字母）拆分——`No need to confirm the filename. Wait for my
/// confirmation after each stage.` 拆成两条独立指令分别判定，否定句不再压制
/// 后面的正向确认要求。
fn goal_confirmation_directives(text: &str) -> Vec<String> {
    let blanked = goal_blank_quoted(text);
    let chars: Vec<char> = blanked.chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if matches!(
            ch,
            '\n' | '\r' | '。' | '！' | '!' | '？' | '?' | '；' | ';'
        ) {
            current.push(ch);
            parts.push(std::mem::take(&mut current));
            i += 1;
            continue;
        }
        if ch == '.' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j > i + 1 && j < chars.len() && chars[j].is_ascii_alphabetic() {
                current.push(ch);
                parts.push(std::mem::take(&mut current));
                i = j;
                continue;
            }
        }
        current.push(ch);
        i += 1;
    }
    if !current.is_empty() {
        parts.push(current);
    }
    // codex R9 #34：对比从句拆成独立指令——`No need to confirm the filename,
    // but wait for my confirmation after each stage.` 里撤销短语只作用于自己的
    // scope，第二从句的阶段确认要求不得被同句的撤销压掉。
    let contrastive = [
        " but ",
        " however ",
        " yet ",
        " although ",
        " though ",
        "但是",
        "但",
        "不过",
        "然而",
        "可是",
    ];
    let mut split_parts: Vec<String> = Vec::new();
    for part in parts {
        // 问句保留整句语气。说明、条件的后半句不能独立撤销已有确认要求。
        if goal_confirmation_is_question(&part) {
            continue;
        }
        let guarded = goal_clause_explanatory(&part)
            || (goal_confirmation_revoked(&part) && goal_clause_conditional(&part));
        // 在小写副本上切分：确认判定的关键词匹配本身就大小写不敏感。
        let mut rest = part.to_lowercase();
        // 取最早出现的对比连词，逐段切分。
        while let Some((marker, pos)) = contrastive
            .iter()
            .filter_map(|marker| rest.find(marker).map(|pos| (*marker, pos)))
            .min_by_key(|(_, pos)| *pos)
        {
            let head = rest[..pos].trim().to_string();
            rest = rest[pos + marker.len()..].trim().to_string();
            if !head.is_empty() {
                push_confirmation_part(&mut split_parts, head, guarded);
            }
        }
        if !rest.is_empty() {
            push_confirmation_part(&mut split_parts, rest, guarded);
        }
    }
    split_parts
        .into_iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

// 只有独立点名阶段并明确要求确认的逗号分句才能脱离上下文。
// “文件名不用确认，每阶段等我确认”保留后者；“查天气，不用确认”不能撤销策略。
fn push_confirmation_part(out: &mut Vec<String>, part: String, guarded: bool) {
    if guarded || goal_confirmation_revoked(&part) {
        let mut found = false;
        for clause in part.split(['，', ',']).map(str::trim) {
            if goal_positive_confirmation(clause) {
                out.push(clause.to_string());
                found = true;
            }
        }
        if found || guarded {
            return;
        }
    }
    out.push(part);
}

fn goal_confirmation_scope_text(text: &str) -> bool {
    let blanked = goal_blank_quoted(text);
    let lower = blanked.to_lowercase();
    [
        "每阶段",
        "每个阶段",
        "每一步",
        "每步",
        "每个步骤",
        "每完成一个阶段",
        "每完成一步",
        "每次阶段",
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
    let blanked = goal_blank_quoted(text);
    let mut cleaned = blanked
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
    for phrase in GOAL_CONFIRMATION_REVOCATION_PHRASES {
        cleaned = cleaned.replace(*phrase, "");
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
    // codex R8 #29：引号内引用文本不算指令；撤销必须落在明确、无歧义的范围上
    // （纯确认命令或点名阶段/当前目标范围），不能凭句子里顺带出现的撤销短语翻转。
    let cleaned = goal_blank_quoted(text);
    let revoked = goal_confirmation_revoked(&cleaned);
    let requires = goal_requires_stage_confirmation(&cleaned);
    if !revoked && !requires {
        return false;
    }
    if goal_confirmation_is_question(&cleaned)
        || goal_clause_explanatory(&cleaned)
        || (revoked && goal_clause_conditional(&cleaned))
    {
        return false;
    }
    // 只有明确指向阶段确认/当前目标的指令或纯确认命令才改持久化策略；
    // 不能因为与目标共享某个泛词（或“以后”这类时间词）就误改。
    let _ = snapshot;
    let scoped = goal_confirmation_scope_text(&cleaned);
    let pure = goal_confirmation_pure_command(&cleaned);
    if revoked && !requires {
        return pure || scoped;
    }
    scoped || pure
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

/// 敏感配置/凭据文件名：不得进入文档索引、自动发现或可编辑交付物范围。
/// 委托给 rclaw-store 的共享策略（codex R7 #15）：内置浏览器自动发现、运行时文档
/// 注册、同步扫描与文档动作共用同一份清单，避免两侧清单漂移（cookies.txt、
/// service-account.json 等一侧漏拦）。入参可能是调用方已小写的文件名，共享策略
/// 内部仍会 trim + ASCII 小写，兼容两种传入习惯。
fn is_sensitive_document_name(name_lower: &str) -> bool {
    rclaw_store::path_util::is_sensitive_document_name(name_lower)
}

/// 相对路径任一段落是否为敏感目录段（secrets/credentials/...）。
/// 同样委托共享策略，避免 `.secrets` 等新增段只在单侧生效。
fn is_sensitive_document_dir_segment_runtime(segment: &str) -> bool {
    rclaw_store::path_util::is_sensitive_document_dir_segment(segment)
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
    if segments
        .iter()
        .any(|segment| is_sensitive_document_dir_segment_runtime(segment))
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
    if is_sensitive_document_name(&name_lower) {
        return true;
    }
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
        // 本批各调用捕获的效果元数据 / 成功标记：write/edit/delete 三条分支共用。
        let metadata_at = |idx: usize| -> Option<&serde_json::Map<String, Value>> {
            tool_metadata
                .get(idx)
                .and_then(|value| value.as_ref())
                .and_then(Value::as_object)
        };
        let successful_at =
            |idx: usize| -> bool { blocks.get(idx).is_some_and(|(_, is_error)| !*is_error) };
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
            // codex R7 #20：把终结同路径的删除折进身份转换链再墓碑化。同批内
            // write A→B + delete B 时数据库仍登记着 A（登记延迟到整批结束），
            // 直接拿删除前身份 B 匹配必然失配，旧记录 A 会一直挂着「活跃」。
            // 沿本批更早的成功 write/edit 回溯被删对象（B）的写前身份（A），
            // 墓碑化最初被索引验证过的那个身份。链头写前身份为空（本批新建
            // 后被删）说明批前不存在登记，无可墓碑。
            let mut tombstone_identity = before_identity.to_string();
            let mut back = index;
            while back > 0 {
                back -= 1;
                let prev_call = &calls[back];
                if !matches!(prev_call.name.as_str(), "write" | "edit") || !successful_at(back) {
                    continue;
                }
                let Some(prev) = metadata_at(back) else {
                    continue;
                };
                let Some(prev_path) = prev.get("path").and_then(Value::as_str) else {
                    continue;
                };
                if resolve_tool_candidate(prev_path, &turn_base, storage_mode) != joined {
                    continue;
                }
                let Some(prev_identity) = prev
                    .get("identity")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                else {
                    break;
                };
                if prev_identity != tombstone_identity {
                    break;
                }
                let prev_before = prev
                    .get("before_identity")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if prev_before.trim().is_empty() {
                    tombstone_identity.clear();
                    break;
                }
                tombstone_identity = prev_before.to_string();
            }
            if !tombstone_identity.is_empty() {
                // 文件已被删除，按词法规范路径定位旧登记并移入墓碑（不重建 / 不复用旧 ID）。
                for (root, root_key) in &roots {
                    let Some(rel) = lexical_rel_under(root, &joined) else {
                        continue;
                    };
                    if !is_deliverable_rel_anywhere(&rel) {
                        continue;
                    }
                    if let Ok(Some(existing)) = documents.find_by_path(root_key, &rel) {
                        if existing.file_identity == tombstone_identity {
                            if let Err(error) = documents.tombstone_if_identity(&existing) {
                                tracing::warn!("删除交付物墓碑化失败（{rel}）: {error}");
                            }
                        }
                    }
                    break;
                }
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
        // 同一批内连续对同一路径的已验证写入（A→B→C）：中间状态 B 在延迟登记时
        // 早已不是磁盘当前对象，且数据库仍是 A。合并为单次身份转换（最早写前身份
        // A → 最终对象 C），否则 C 回执期望 B 会触发“外部替换”而丢失收藏/来源。
        // codex R7 #20：终结同路径的删除也折进链——删除对象身份即上一环写入产物，
        // 继续向更早的成功写入回溯，保证 write A→B + delete B + write B→C 这类
        // 「删后重建」最终对齐到最初被索引验证过的 A，而不是留下失配的旧记录。
        let mut chain_before = before_identity.to_string();
        let mut back = index;
        while back > 0 {
            back -= 1;
            let prev_call = &calls[back];
            if prev_call.name == "delete" {
                let same_path = metadata_at(back)
                    .and_then(|effect| effect.get("path"))
                    .and_then(Value::as_str)
                    .is_some_and(|path| {
                        resolve_tool_candidate(path, &turn_base, storage_mode) == joined
                    });
                if !same_path {
                    continue;
                }
                let Some(deleted_identity) = metadata_at(back)
                    .and_then(|effect| effect.get("before_identity"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                else {
                    // 删除元数据缺失或空：链在这里断开，保守起见不再向前折。
                    break;
                };
                chain_before = deleted_identity.to_string();
                continue;
            }
            if !matches!(prev_call.name.as_str(), "write" | "edit") || !successful_at(back) {
                continue;
            }
            let Some(prev) = metadata_at(back) else {
                continue;
            };
            let Some(prev_path) = prev.get("path").and_then(Value::as_str) else {
                continue;
            };
            if resolve_tool_candidate(prev_path, &turn_base, storage_mode) != joined {
                continue;
            }
            let Some(prev_identity) = prev
                .get("identity")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            else {
                break;
            };
            if prev_identity != chain_before {
                break;
            }
            let prev_before = prev
                .get("before_identity")
                .and_then(Value::as_str)
                .unwrap_or("");
            if prev_before.trim().is_empty() {
                chain_before.clear();
                break;
            }
            chain_before = prev_before.to_string();
        }
        let mut superseded = false;
        let mut chain_tail = identity.to_string();
        for (next_index, next_call) in calls.iter().enumerate().skip(index + 1) {
            if next_call.name == "delete" {
                let same_path = metadata_at(next_index)
                    .and_then(|effect| effect.get("path"))
                    .and_then(Value::as_str)
                    .is_some_and(|path| {
                        resolve_tool_candidate(path, &turn_base, storage_mode) == joined
                    });
                if same_path {
                    break;
                }
                continue;
            }
            if !matches!(next_call.name.as_str(), "write" | "edit") || !successful_at(next_index) {
                continue;
            }
            let Some(next) = metadata_at(next_index) else {
                continue;
            };
            let Some(next_path) = next.get("path").and_then(Value::as_str) else {
                continue;
            };
            if resolve_tool_candidate(next_path, &turn_base, storage_mode) != joined {
                continue;
            }
            let Some(next_identity) = next
                .get("identity")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            else {
                continue;
            };
            let next_before = next
                .get("before_identity")
                .and_then(Value::as_str)
                .unwrap_or("");
            if next_before != chain_tail {
                break;
            }
            superseded = true;
            chain_tail = next_identity.to_string();
        }
        if superseded {
            continue;
        }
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
            producers.lock().unwrap_or_else(|e| e.into_inner()).insert(
                producer_key,
                DocumentProducer {
                    channel: channel.to_owned(),
                    chat_id: chat_id.to_owned(),
                    record_id,
                    identity: identity.to_owned(),
                },
            );
        }
        // 可信写入路径：仅在写前对象身份确为该可用记录时刷新既有记录；创建/
        // 重建成新对象时返回 false，改走带已验证身份的普通登记分配新 ID。
        match documents.update_trusted_existing(
            &root_key,
            &rel,
            size,
            version,
            modified_at,
            &chain_before,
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
    let s = s.trim_end_matches([',', ';', ')', ']', '}', '。', '，', '；']);
    let s = s.strip_prefix("./").unwrap_or(s);
    if s.is_empty() || !is_document_deliverable_ext(&document_ext_lower(s)) {
        return None;
    }
    // 敏感配置/凭据文件绝不作为可发现交付物（不自动授予阅读/编辑入口）。
    // 统一走共享路径策略（文件名 + 敏感目录段），候选里可能出现反斜杠分隔的
    // Windows 写法，先归一成 `/` 再交给共享判定（codex R7 #15）。
    let normalized_for_policy = s.replace('\\', "/");
    if rclaw_store::path_util::is_sensitive_document_rel(&normalized_for_policy) {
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
/// 同一路径同一摘要仍可能换了文件。只认写入时记录的对象与会话行。
struct DocumentProducer {
    channel: String,
    chat_id: String,
    record_id: Option<i64>,
    identity: String,
}

static OUTPUT_PRODUCER_LOCK: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, DocumentProducer>>,
> = std::sync::OnceLock::new();

fn document_producer_matches(
    path: &Path,
    version: &str,
    identity: &str,
    channel: &str,
    chat_id: &str,
    record_id: Option<i64>,
) -> bool {
    let key = format!("{}\u{0}{version}", path.to_string_lossy());
    OUTPUT_PRODUCER_LOCK
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&key)
        .is_some_and(|producer| {
            record_id.is_some()
                && producer.record_id == record_id
                && producer.identity == identity
                && producer.channel == channel
                && producer.chat_id == chat_id
        })
}

/// 从最终交付文本解析文档路径候选（codex R8 #13/#27 共用）：模型生成的路径在触碰
/// 文件系统前先做词法收窄（拒绝网络/UNC 路径、父目录穿越与未落在授权根内的绝对
/// 路径，Windows 上避免触发远端文件系统访问），根内且无重定向跳转，必须实际存在
/// 并 canonicalize。返回（候选规范路径列表，提及路径字符串集合）。
fn mentioned_document_candidates(
    turn_base: &Path,
    layout: &Layout,
    roots: &[(PathBuf, String)],
    text: &str,
) -> (Vec<PathBuf>, HashSet<String>) {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut mentioned_keys: HashSet<String> = HashSet::new();
    for raw in extract_document_path_candidates(text) {
        use std::path::Component;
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
            for (root, _) in roots {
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
            let mut bases = vec![turn_base.to_path_buf()];
            if layout.base != turn_base {
                bases.push(layout.base.clone());
            }
            for base in bases {
                let joined = base.join(&model_path);
                for (root, _) in roots {
                    if runtime_strip_root_lexical(&joined, root).is_some()
                        && !path_has_redirect_between(root, &joined)
                    {
                        options.push((joined, root.clone()));
                        break;
                    }
                }
            }
        }
        let mut chosen: Option<PathBuf> = None;
        for (candidate, _root) in options {
            if candidate.exists() {
                chosen = Some(candidate);
                break;
            }
        }
        if let Some(candidate) = chosen {
            if let Ok(canon) = candidate.canonicalize() {
                mentioned_keys.insert(canon.to_string_lossy().into_owned());
                candidates.push(canon);
            }
        }
    }
    (candidates, mentioned_keys)
}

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
    let (mut candidates, mentioned_keys) =
        mentioned_document_candidates(&turn_base, layout, &roots, text);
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
                && doc.file_identity == observed_identity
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
        let producer_matches_this_turn = document_producer_matches(
            &canon,
            &version,
            &observed_identity,
            channel,
            chat_id,
            record_id,
        );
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

/// 把最终 assistant 消息与其交付文档的关联补落到文档来源表（codex R8 #13）。
///
/// 已验证的生产者事实（codex R9 #19 / chat_retry_persist 契约）：最终回复落库
/// 失败登记待重试载荷时，把当时验证过的「工作区相对路径 + 内容 sha256 + 会话行
/// 身份」持久化进载荷——可选字段名必须是 `document_producer_facts`（JSON 数组，
/// 元素 `{"rel_path": String, "sha256": String, "chat_id": i64}`；`chat_id` 取
/// 会话行主键，即两侧共有的 i64 会话身份）。重试路径的来源绑定只接受与持久化
/// 事实匹配（路径+digest+chat）的 assistant 投递，不再以「当前重算的项目 +
/// 用户消息」为绑定依据——同名同内容的替换文件不得继承旧生产者的来源。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DocumentProducerFact {
    /// 工作区相对路径（相对于捕获时的授权根）。
    pub rel_path: String,
    /// 捕获时验证的文件内容摘要（版本 sha256）。
    pub sha256: String,
    /// 会话行主键（持久化与重试两侧共有的 i64 会话身份）。
    pub chat_id: i64,
    /// 捕获时的授权根 key/path（codex R10 #29：重试在 turn 作用域之外时按 fact
    /// 自己的根解析并重验证该根，不再拿当前默认根碰运气）。旧载荷缺省空串。
    #[serde(default)]
    pub root: String,
    /// 捕获时验证的文件对象身份（inode/文件 ID，codex R10 #28）：同内容替换文件
    /// 不得继承旧生产者来源。旧载荷缺省空串。
    #[serde(default)]
    pub file_identity: String,
    /// 生产者回合锚点（捕获时会话尾部 message id；0 = 旧载荷未知，codex R10 #28）。
    #[serde(default)]
    pub turn_anchor: i64,
}

/// 待重试登记时捕获最终回复文本对应的已验证生产者事实（codex R9 #19）：只收
/// 「本轮生产者证据」仍在的候选（记录了写入时文件身份与会话行的可信登记，
/// 与来源绑定同一证据门槛），文件事实以当前盘上对象复核。捕获失败返回空表
/// （重试侧对空事实 fail-closed：不做任何绑定）。
#[allow(clippy::too_many_arguments)]
pub fn verified_document_producer_facts(
    session: &rclaw_store::SessionStore,
    layout: &rclaw_store::fs::Layout,
    turn_base: Option<PathBuf>,
    channel: &str,
    chat_id: &str,
    record_id: Option<i64>,
    text: &str,
) -> Vec<DocumentProducerFact> {
    let Some(record_id) = record_id else {
        return Vec::new();
    };
    if text.trim().is_empty() {
        return Vec::new();
    }
    let (storage_root, default_project) = runtime_workspace_roots(layout);
    let turn_base = turn_base.map(|base| base.canonicalize().unwrap_or(base));
    let project_root = turn_base
        .clone()
        .filter(|root| *root != storage_root)
        .or(default_project);
    let roots = runtime_roots_list(storage_root, project_root.clone());
    let base_for_relative = turn_base
        .or_else(|| project_root.clone())
        .unwrap_or_else(|| layout.base.clone());
    let (candidates, _mentioned_keys) =
        mentioned_document_candidates(&base_for_relative, layout, &roots, text);
    // 生产者回合锚点：捕获时会话尾部消息 id（普通最终绑定=已落库最终消息；
    // 待重试登记=最终消息追加前的尾部，重试成功后由 checkpoint 回合边界核验）。
    let turn_anchor = session
        .session_tail_message_id(channel, chat_id)
        .unwrap_or(0);
    if turn_anchor <= 0 {
        return Vec::new();
    }
    let mut facts: Vec<DocumentProducerFact> = Vec::new();
    let mut seen = HashSet::new();
    for canon in candidates {
        let Some((root, root_key)) = roots
            .iter()
            .find_map(|(root, key)| canon.starts_with(root).then(|| (root.clone(), key.clone())))
        else {
            continue;
        };
        let Some(rel) = runtime_rel_under(&root, &canon) else {
            continue;
        };
        // 隐私/内部路径门槛与来源绑定一致。
        if !is_deliverable_rel_anywhere(&rel) {
            continue;
        }
        let path_lock = rclaw_tools::files::workspace_file_mutation_lock(&canon.to_string_lossy());
        let _path_guard = path_lock.blocking_lock();
        let Some((version, _size, _modified_at, identity)) = verified_runtime_facts(&canon, &root)
        else {
            continue;
        };
        if identity.is_empty() {
            continue;
        }
        // 仅有路径与摘要的检查点不能证明这仍是写入时的对象。
        if !document_producer_matches(
            &canon,
            &version,
            &identity,
            channel,
            chat_id,
            Some(record_id),
        ) {
            continue;
        }
        if seen.insert((root_key.clone(), rel.clone())) {
            facts.push(DocumentProducerFact {
                rel_path: rel,
                sha256: version,
                chat_id: record_id,
                root: root_key,
                file_identity: identity,
                turn_anchor,
            });
        }
    }
    facts
}

/// 最终回复落库成功后调用（桌面端未保存重试 `chat_retry_persist` 成功后也调用，
/// 传 `turn_base = None`）。从 `text` 解析文档路径候选（复用交付补录的提取/根限制/
/// 重定向守卫），只对可验证归属本会话/本轮的产物（同一生产者证据/checkpoint，或既有
/// 索引记录本身就是本会话来源）确保存在
/// `NewDocumentOrigin::conversation(channel, chat_id, record_id, Some(final_message_id))`
/// 来源——后台 `register_turn_document_outputs` 尚未完成时也能独立登记；重复调用
/// 幂等（来源按 message_id 去重，文件事实与身份校验通过才更新）。
#[allow(clippy::too_many_arguments)]
pub fn bind_final_message_document_origins(
    session: &rclaw_store::SessionStore,
    layout: &rclaw_store::fs::Layout,
    turn_base: Option<PathBuf>,
    channel: &str,
    chat_id: &str,
    record_id: Option<i64>,
    text: &str,
    final_message_id: i64,
) {
    if text.trim().is_empty() || final_message_id <= 0 {
        return;
    }
    // codex R10 #28：普通最终绑定与重试路径走同一「已验证生产者事实」闸门——
    // 不能绕过事实过滤直接绑定当前盘上的同名/同内容替换文件。
    let producer_facts = verified_document_producer_facts(
        session,
        layout,
        turn_base.clone(),
        channel,
        chat_id,
        record_id,
        text,
    );
    if producer_facts.is_empty() {
        return;
    }
    bind_final_message_document_origins_inner(
        session,
        layout,
        turn_base,
        channel,
        chat_id,
        record_id,
        text,
        final_message_id,
        &producer_facts,
    );
}

/// 带「持久化生产者事实」约束的来源绑定（codex R9 #19，chat_retry_persist 重试
/// 路径用）：只接受与持久化事实匹配（路径 + digest + chat）的 assistant 投递，
/// 不再以「当前重算的项目 + 用户消息 + 任意生产者证据」为绑定依据。事实为空
/// （旧载荷 / 捕获失败）时 fail-closed：不做任何绑定。
#[allow(clippy::too_many_arguments)]
pub fn bind_final_message_document_origins_matching(
    session: &rclaw_store::SessionStore,
    layout: &rclaw_store::fs::Layout,
    turn_base: Option<PathBuf>,
    channel: &str,
    chat_id: &str,
    record_id: Option<i64>,
    text: &str,
    final_message_id: i64,
    producer_facts: &[DocumentProducerFact],
) {
    if producer_facts.is_empty() {
        return;
    }
    bind_final_message_document_origins_inner(
        session,
        layout,
        turn_base,
        channel,
        chat_id,
        record_id,
        text,
        final_message_id,
        producer_facts,
    );
}

/// 来源绑定共享实现；`producer_facts` 每条事实必须匹配授权根（fact.root）、
/// 相对路径、内容摘要、文件对象身份、会话行与生产者回合（checkpoint 回合边界）。
#[allow(clippy::too_many_arguments)]
fn bind_final_message_document_origins_inner(
    session: &rclaw_store::SessionStore,
    layout: &rclaw_store::fs::Layout,
    turn_base: Option<PathBuf>,
    channel: &str,
    chat_id: &str,
    record_id: Option<i64>,
    text: &str,
    final_message_id: i64,
    producer_facts: &[DocumentProducerFact],
) {
    if text.trim().is_empty() || final_message_id <= 0 || producer_facts.is_empty() {
        return;
    }
    let (storage_root, _) = runtime_workspace_roots(layout);
    // 补发没有回合工作区，必须重查会话当前绑定的项目。旧绝对路径本身不能授权。
    let project_root = match turn_base {
        Some(base) => base
            .canonicalize()
            .ok()
            .filter(|root| *root != storage_root),
        None => match session.projects().project_dir_source(channel, chat_id) {
            Ok(rclaw_store::project::DirSource::Project(dir)) => {
                validate_workspace_hint(&dir, layout)
            }
            _ => None,
        },
    };
    let roots = runtime_roots_list(storage_root, project_root);
    let documents = session.documents();
    let origin = rclaw_store::document::NewDocumentOrigin::conversation(
        channel,
        chat_id,
        record_id,
        Some(final_message_id),
    );
    let mut candidates: Vec<(PathBuf, String, PathBuf, DocumentProducerFact)> = Vec::new();
    for fact in producer_facts {
        if Some(fact.chat_id) != record_id
            || fact.file_identity.trim().is_empty()
            || fact.turn_anchor <= 0
            || fact.turn_anchor > final_message_id
        {
            continue;
        }
        let Some((root, key)) = roots.iter().find(|(_, key)| key == &fact.root) else {
            continue;
        };
        let Ok(canon) = root.join(&fact.rel_path).canonicalize() else {
            continue;
        };
        if runtime_rel_under(root, &canon).as_deref() != Some(fact.rel_path.as_str()) {
            continue;
        }
        candidates.push((root.clone(), key.clone(), canon, fact.clone()));
    }
    let mut seen: HashSet<String> = HashSet::new();
    for (root, root_key, canon, fact) in candidates {
        let Some(rel) = runtime_rel_under(&root, &canon) else {
            continue;
        };
        let key = format!(
            "{}\u{0}{}\u{0}{}\u{0}{}",
            root_key, rel, fact.sha256, final_message_id
        );
        if !seen.insert(key) {
            continue;
        }
        // 隐私/内部路径门槛与交付补录一致（敏感配置/凭据/内部目录不进入来源表）。
        if !is_deliverable_rel_anywhere(&rel) {
            continue;
        }
        let path_lock = rclaw_tools::files::workspace_file_mutation_lock(&canon.to_string_lossy());
        let _path_guard = path_lock.blocking_lock();
        let Some((version, size, modified_at, observed_identity)) =
            verified_runtime_facts(&canon, &root)
        else {
            continue;
        };
        // codex R10 #28：事实逐项核对——摘要、会话行、文件对象身份（防同内容替换）。
        if version != fact.sha256 || Some(fact.chat_id) != record_id {
            continue;
        }
        if observed_identity != fact.file_identity {
            continue;
        }
        // 生产者回合核验：checkpoint 锚点必须落在同一 user→assistant 回合内。
        let Some(rid) = record_id else {
            continue;
        };
        let turn_verified = session
            .checkpoint_verified_for_message(
                rid,
                final_message_id.min(fact.turn_anchor.saturating_add(1)),
                &version,
                &root_key,
                &rel,
            )
            .unwrap_or(false);
        if !turn_verified {
            continue;
        }
        let name = canon
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| rel.clone());
        // 记录缺失 / missing / 身份已变化：由可信生产者证据 upsert（同一身份校验门
        // 槛）；既有匹配记录则仅补来源并保持事实（幂等）。
        let _ = documents.upsert_file_with_identity(
            &root_key,
            &rel,
            &name,
            &document_ext_lower(&rel),
            size,
            &version,
            modified_at,
            &observed_identity,
            Some(&origin),
            true,
        );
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
/// `document_producer_facts` = 最终 assistant 回复的已验证生产者事实（codex R9
/// #19）：随载荷持久化，重试侧的来源绑定只认与事实匹配的投递。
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
    document_producer_facts: Option<Vec<DocumentProducerFact>>,
) -> Option<String> {
    let key = pending_unsaved_key(role, channel, chat_id, client_ref);
    let document_producer_facts = document_producer_facts
        .filter(|facts| !facts.is_empty())
        .and_then(|facts| serde_json::to_value(&facts).ok());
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
        document_producer_facts,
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
- 本轮文件工具（read/write/edit/list/delete/glob/grep）与 shell 的工作根是 {cwd_q}：相对路径相对它解析，shell 未显式传 cwd 时默认也在它。\n\
- agent 存储根是 {base_q}：记忆、技能、会话状态等内部文件一律用存储区【绝对路径】或专用工具访问；不要把项目文件写进存储区。\n\
- 技能脚本路径用存储区绝对路径（如 {base_q}/skills/...）；调用文件工具 / shell 时本轮【不要】用相对 `skills/` 前缀——它现在指向项目目录。这条只约束工具调用的路径解析：回复正文里引用交付文件（给用户点的文档卡）仍按工作区相对路径书写，如 `skills/ai-berkshire/reports/报告.md`。\n\
- Manifest 专用工具（skill__*）的路径参数始终以 agent 存储根解析，无法直接访问存储根之外的项目文件。不要把项目相对路径原样传给它；需要跨根复制时先遵守文件授权规则并核对实际输入和输出路径。\n\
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
    let key_at = |value: &Value| -> Option<String> {
        value
            .get("key")
            .and_then(Value::as_str)
            .map(truncate_ledger_string)
            .filter(|key| !key.is_empty())
    };
    let target_at = |value: &Value| -> Option<String> {
        value
            .get("target")
            .and_then(Value::as_str)
            .map(truncate_ledger_string)
            .filter(|target| !target.is_empty())
    };
    let reduced = match archived.receipt.tool.as_str() {
        "shell" => json!({ "command": string_at("command") }),
        "memory" => match parsed.get("operations").and_then(Value::as_array) {
            Some(operations) => {
                let mut actions: Vec<Value> = Vec::new();
                for operation in operations {
                    let mut entry = serde_json::Map::new();
                    entry.insert(
                        "action".to_string(),
                        Value::String(truncated_action_at(operation)),
                    );
                    if let Some(key) = key_at(operation) {
                        entry.insert("key".to_string(), Value::String(key));
                    }
                    let entry = Value::Object(entry);
                    if !actions.contains(&entry) {
                        actions.push(entry);
                    }
                    if actions.len() >= EFFECT_LEDGER_OPERATIONS_MAX {
                        break;
                    }
                }
                let mut reduced = serde_json::Map::new();
                reduced.insert("operations".to_string(), Value::Array(actions));
                if let Some(target) = target_at(&parsed) {
                    reduced.insert("target".to_string(), Value::String(target));
                }
                Value::Object(reduced)
            }
            None => {
                let mut reduced = serde_json::Map::new();
                reduced.insert(
                    "action".to_string(),
                    Value::String(truncated_action_at(&parsed)),
                );
                if let Some(key) = key_at(&parsed) {
                    reduced.insert("key".to_string(), Value::String(key));
                }
                if let Some(target) = target_at(&parsed) {
                    reduced.insert("target".to_string(), Value::String(target));
                }
                Value::Object(reduced)
            }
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
        _ => {
            // codex R8 #49：其余工具（SendMessage 等）保留全部结构化操作数字段
            // （收件人 to/recipient、目标 path/url/target 等），不止 path——否则
            // 跨 turn 重复检测会丢掉收件人身份。自由文本内容字段仍丢弃。
            let mut kept = serde_json::Map::new();
            for key in run::RECEIPT_OPERAND_FIELDS {
                if let Some(value) = parsed.get(*key) {
                    kept.insert((*key).to_string(), truncate_ledger_value(value));
                }
            }
            if kept.is_empty() {
                json!({})
            } else {
                Value::Object(kept)
            }
        }
    };
    archived.receipt.input = reduced.to_string();
    archived
}

/// 递归截断 JSON 值里的字符串（账本缩减用，保持合法 JSON）。
fn truncate_ledger_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(truncate_ledger_string(text)),
        Value::Array(items) => Value::Array(items.iter().map(truncate_ledger_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), truncate_ledger_value(item)))
                .collect(),
        ),
        other => other.clone(),
    }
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
    pub tools_used: u64,
    pub compression_enabled: bool,
    pub compression_threshold: u64,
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
/// `/search dis` 关掉的 backend 直连工具和 Bot Mode 的 `denied_tools`。
fn static_request_schemas(
    tools: &ToolRegistry,
    search: Option<&rclaw_tools::WebSearchControl>,
    persona: Option<&crate::bots::BotPersona>,
) -> Vec<ToolSchema> {
    let mut static_schema: Vec<ToolSchema> = tools.request_schemas();
    if let Some(control) = search {
        static_schema.retain(|schema| {
            context::search_tool_backend(&schema.name)
                .map(|backend| control.is_enabled(backend))
                .unwrap_or(true)
        });
    }
    if let Some(bot) = persona {
        static_schema.retain(|schema| !bot.def.denied_tools.contains(&schema.name));
    }
    static_schema
}

/// 输入框补全与下一轮模型请求共用工具开关、搜索来源和智能体限制。
pub fn slash_tool_schemas(
    tools: &ToolRegistry,
    slash: &SlashRegistry,
    persona: Option<&crate::bots::BotPersona>,
    channel: &str,
    chat_id: &str,
) -> Vec<ToolSchema> {
    let mut schemas = static_request_schemas(tools, slash.web_search_control().as_deref(), persona);
    // escalate 只在工作流或计划步骤的子代理中有提问上下文。
    schemas.retain(|tool| tool.name != "escalate");
    let search = slash.paid_search_state(channel, chat_id);
    if search.supported && !search.current {
        TurnState::new(&schemas).disable_search(&mut schemas);
    }
    schemas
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
    let schemas = static_request_schemas(tools, search, None);
    let tools_used = schemas
        .iter()
        .map(compression::estimate_tool_schema_tokens)
        .sum::<usize>() as u64;
    let request_used =
        estimate_request_tokens(Some(&system), &request_messages, &[]) as u64 + tools_used;
    let context_length = if opts.context_length > 0 {
        opts.context_length
    } else {
        crate::options::COMPRESSION_DEFAULT_ASSUMED_CONTEXT_LENGTH
    } as u64;
    Ok(ContextUsageSnapshot {
        tools_used,
        compression_enabled: opts.session_compression_enabled,
        compression_threshold: opts.compression_threshold_tokens as u64,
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
    Pause,
    Resume,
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
    Set {
        receipt: String,
        objective: String,
        generation: Option<i64>,
    },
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
    if arg.eq_ignore_ascii_case("pause") || arg == "暂停" {
        return GoalCommand::Pause;
    }
    if arg.eq_ignore_ascii_case("resume") || arg == "恢复" {
        return GoalCommand::Resume;
    }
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
/// - [`session_created`](Self::session_created)：要求会话缺席的首发成功写入，携带
///   同一事务返回的会话行主键；开轮本身不能证明写入成功；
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
    fn session_created(&self, _msg: &BusMessage, _record_id: i64) {}
    /// saved 为 (会话行主键, 回复行主键)。会话已创建但终局未落库时，回复行主键为 0。
    fn turn_terminal(&self, msg: &BusMessage, reply: &str, saved: Option<(i64, i64)>);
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

type EffectLedger = HashMap<(String, String, Option<i64>), VecDeque<ArchivedEffect>>;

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

    /// 跨 turn 的成功副作用回执账本（`(channel, chat_id, 目标代次) → 最近 N 条`）。
    /// 回执表每 turn 清空，完成闸门核对「报告已写入」这类对先前 turn 动作的声明时无从
    /// 对账（真机误拒实测：纯报告型回复被判「write_or_update 无回执」后整条回复被丢）。
    /// 本 turn 匹配失败时回退此账本；目标代次（`Option<i64>`，无目标 = None）隔离
    /// 不同目标（codex R8 #49）：旧目标的成功写入不得阻塞新目标要求的新写入。
    effect_ledger: Mutex<EffectLedger>,

    /// 每阶段确认策略的内存有效值（按会话 + 目标快照）；持久化失败/不确定时据此
    /// 阻止自动续跑而不是回退到原目标重新推断。
    goal_confirmation_memory: Mutex<HashMap<(String, String), GoalConfirmationMemory>>,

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

/// 目标待办账本读取结果（codex R7 #30）：missing 与 unreadable 必须区分——
/// unreadable（读取失败 / 存在不确定标记）不能当成「没有待办」，否则新一轮会
/// 拿空账本推进、存储恢复后还会用空快照把已持久化的待办清掉。
enum GoalPendingLedger {
    /// 读取失败，或上一次写入失败留下不确定标记：状态未知，必须阻塞自动推进。
    Unreadable,
    /// 快照匹配的完整账本。
    Data(
        std::collections::BTreeMap<String, String>,
        std::collections::BTreeMap<String, String>,
    ),
}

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
            session.clone(),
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
            goal_confirmation_memory: Mutex::new(HashMap::new()),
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
        self.observe_result(msg, reply, false, None);
    }

    fn observe_result(
        &self,
        msg: &BusMessage,
        reply: &str,
        success: bool,
        saved: Option<(i64, i64)>,
    ) {
        if let (Some(id), Some(sync)) = (msg.cron_job_id(), self.sync_control()) {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sync.cron_result(
                    &msg.channel,
                    &msg.chat_id,
                    id,
                    msg.cron_job_name().unwrap_or(id),
                    reply,
                    success,
                );
            }))
            .is_err()
            {
                tracing::warn!("同步定时任务结果异常");
            }
        }
        self.observe("turn_terminal", |observer| {
            observer.turn_terminal(msg, reply, saved)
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

    /// 同步：取该会话在给定目标代次下的跨 turn 回执账本快照（turn 开始时注入新
    /// [`Run`]）。只取同代次回执（codex R8 #49）：旧目标的成功写入不阻塞新目标。
    fn ledger_seed(
        &self,
        channel: &str,
        chat_id: &str,
        goal_generation: Option<i64>,
    ) -> Vec<ArchivedEffect> {
        self.effect_ledger
            .lock()
            .expect("effect ledger 锁未被毒化")
            .get(&(channel.to_string(), chat_id.to_string(), goal_generation))
            .map(|receipts| receipts.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 同步：把本 turn 的成功副作用回执追加进会话账本（容量 [`EFFECT_LEDGER_CAP`]，
    /// 超出淘汰最旧）。成功 / 拒绝 / 取消收尾都调用——副作用已真实发生。
    ///
    /// 入账时截断 input：保留动作/操作数/收件人等结构化字段，丢弃文件内容等大字段
    /// （codex R8 #49）；账本按目标代次隔离（`goal_generation`）。
    fn ledger_extend(
        &self,
        channel: &str,
        chat_id: &str,
        goal_generation: Option<i64>,
        receipts: Vec<ArchivedEffect>,
    ) {
        if receipts.is_empty() {
            return;
        }
        let mut ledger = self.effect_ledger.lock().expect("effect ledger 锁未被毒化");
        let entry = ledger
            .entry((channel.to_string(), chat_id.to_string(), goal_generation))
            .or_default();
        for receipt in receipts {
            entry.push_back(reduce_ledger_receipt_input(receipt));
        }
        while entry.len() > EFFECT_LEDGER_CAP {
            entry.pop_front();
        }
    }

    /// 同步：删除单个会话的全部代次账本（[`Self::forget_session`] 调用）。被删会话的
    /// 历史回执不能再给新会话的动作声明作证；同时防止聊天 id 反复增删把账本撑大。
    fn ledger_forget(&self, channel: &str, chat_id: &str) {
        self.effect_ledger
            .lock()
            .expect("effect ledger 锁未被毒化")
            .retain(|(entry_channel, entry_chat, _), _| {
                entry_channel.as_str() != channel || entry_chat.as_str() != chat_id
            });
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

    fn interjection(&self, msg: &BusMessage) -> Interjection {
        let mut extra = msg.clone();
        if msg.source() == MessageSource::User && msg.interjected_goal().is_none() {
            let goal = self
                .session
                .journal()
                .session_goal(&msg.channel, &msg.chat_id);
            // 插话可以在暂停期间收紧本目标的确认要求，仍须记录其代次。
            let submitted = commands::goal_replacement_objective(msg.display_content());
            let generation = goal
                .ok()
                .flatten()
                .filter(|goal| submitted.is_none_or(|text| text == goal.objective))
                .map(|goal| goal.generation);
            extra = extra.with_interjected_goal(generation);
        }
        Interjection::AppendMessage(extra)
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
                match tx.try_send(self.interjection(msg)) {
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
        static_request_schemas(
            &self.tools,
            self.slash
                .as_ref()
                .and_then(|s| s.web_search_control())
                .as_deref(),
            persona,
        )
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

    /// 解析阶段审计输出：`decision` / `completed` / `remaining` / `evidence` /
    /// `next_step` / `reason` 六个字段全部存在且类型正确，否则返回 None（目标保持）。
    /// 严格决策不变量：met 要求非空 completed/evidence、empty remaining、null next_step、
    /// 非空 reason；continue 要求非空 completed/evidence/remaining/next_step/reason；
    /// blocked 要求非空 reason。所有文本先剥离媒体控制行。
    fn parse_goal_audit_decision(text: &str) -> Option<GoalAuditDecision> {
        // 直接反序列化具名字段，避免 Value 在重复键时静默保留最后一项。
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Audit {
            decision: String,
            completed: Vec<String>,
            remaining: Vec<String>,
            evidence: Vec<String>,
            next_step: Value,
            reason: String,
        }
        let mut body = text.trim();
        if body.starts_with("```") {
            let (label, rest) = body.split_once('\n')?;
            if !matches!(
                label.trim().to_ascii_lowercase().as_str(),
                "```" | "```json"
            ) {
                return None;
            }
            body = rest.strip_suffix("```")?.trim();
        }
        if !body.starts_with('{') || !body.ends_with('}') {
            return None;
        }
        let value: Audit = serde_json::from_str(body).ok()?;
        let decision = match value.decision.as_str() {
            "continue" => GoalDecisionKind::Continue,
            "blocked" => GoalDecisionKind::Blocked,
            "met" => GoalDecisionKind::Met,
            _ => return None,
        };
        let clean = |text: &str| {
            let cleaned = goal_sanitize_text(text);
            (!cleaned.is_empty()).then_some(cleaned)
        };
        let string_array = |items: Vec<String>| {
            items
                .iter()
                .map(|text| clean(text))
                .collect::<Option<Vec<_>>>()
        };
        let completed = string_array(value.completed)?;
        let remaining = string_array(value.remaining)?;
        let evidence = string_array(value.evidence)?;
        let next_step = match value.next_step {
            Value::Null => None,
            Value::String(text) => Some(clean(&text)?),
            _ => return None,
        };
        let reason = clean(&value.reason)?;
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
        // 旧口径包装：读取失败折叠为 None（需区分失败的新调用方走
        // [`Self::goal_snapshot_at_checked`]，见 codex R9 #36）。
        Self::goal_snapshot_at_checked(journal, channel, chat_id)
            .ok()
            .flatten()
    }

    /// 同 [`Self::goal_snapshot_at`]，但把读取失败显式区分出来（codex R9 #36）：
    /// `Ok(Some/None)` = 读取成功（有/无目标）；`Err(())` = 读取失败——存在性
    /// 未知，调用方不得折叠成「无目标」重绑/清账本。
    fn goal_snapshot_at_checked(
        journal: &rclaw_store::journal::JournalStore,
        channel: &str,
        chat_id: &str,
    ) -> Result<Option<GoalSnapshot>, ()> {
        Ok(journal
            .session_goal(channel, chat_id)
            .map_err(|_| ())?
            .filter(|goal| goal.paused_at.is_none())
            .map(GoalSnapshot::from))
    }

    // 插话可在本轮第一次自动推进前替换目标。只把最后一次替换及后续原文
    // 用于新目标的授权和确认，模型消息与已发生的工具事实仍按原顺序保留。
    #[allow(clippy::too_many_arguments)]
    fn absorb_goal_interjections(
        &self,
        msg: &BusMessage,
        bound: &mut Result<Option<GoalSnapshot>, ()>,
        effective: &mut String,
        inputs: &[BusMessage],
        run: &mut Run,
        progress: &mut GoalTurnProgress,
        record_id: Option<i64>,
    ) -> Result<String, String> {
        let interjections: Vec<_> = inputs
            .iter()
            .map(|msg| msg.display_content().to_owned())
            .collect();
        run.extend_goal(&interjections);
        // 瞬时失败时保留原绑定重读，仍不确定则明确暂停，不把本批限制当成空输入。
        let journal = self.session.journal();
        let read = || journal.session_goal(&msg.channel, &msg.chat_id);
        let stored = read().or_else(|_| read()).map_err(|_| {
            "无法核对插话对应的会话目标，已暂停自动推进。请核对目标并重申本次要求。".to_string()
        })?;
        // 这批用户输入已落库。即使刚设的目标已暂停、编辑或删除，也要处理原请求
        // 和同批的普通插话，但只有仍匹配的活动目标能接管本轮授权和回执。
        let replacement = interjections
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, text)| commands::goal_replacement_objective(text).map(|s| (i, s)));
        let mut batch = interjections.as_slice();
        if let Some((index, objective)) = replacement {
            batch = &interjections[index + 1..];
            effective.clear();
            effective.push_str(objective);
        }
        // 一批插话中可能穿插目标栏操作。逐条按提交时的代次应用确认策略，
        // 与旧轮是否能继续推进分开判断，暂停时也保留同代用户的要求。
        let mut current = stored.map(GoalSnapshot::from);
        if let Some(snapshot) = current.as_ref() {
            let generation = Some(Some(snapshot.generation));
            for input in inputs.iter().filter(|m| m.interjected_goal() == generation) {
                let text = input.display_content();
                self.sync_goal_confirmation(
                    snapshot,
                    &msg.channel,
                    &msg.chat_id,
                    commands::goal_replacement_objective(text).unwrap_or(text),
                    record_id,
                );
            }
            if replacement.is_some_and(|(index, _)| inputs[index].interjected_goal() != generation)
            {
                current = None;
            }
        }
        if replacement.is_none() && bound.is_err() {
            effective.clear();
        }
        let latest = batch.join("\n");
        if !latest.trim().is_empty() {
            if !effective.is_empty() {
                effective.push('\n');
            }
            effective.push_str(&latest);
        }
        if replacement.is_none() && bound.as_ref().is_ok_and(|previous| previous != &current) {
            return Ok(String::new());
        }
        let latest = if replacement.is_some() {
            effective.clone()
        } else {
            latest
        };
        if let Some(snapshot) = current.as_ref() {
            // 新插话自己的确认策略已按当前快照处理；初读失败时无法判定
            // 原指令（含禁令）是否同属此目标，只有显式替换才有新的授权起点。
            if bound.is_err() && replacement.is_none() {
                return Err("无法核对原指令与插话是否属于同一目标，已暂停自动推进。请核对目标并重申本次要求。".to_string());
            }
            if user_message_pauses_goal(&latest) {
                progress.bind(snapshot, record_id);
                progress.pause_reason = Some("用户要求暂停自动推进".to_string());
                return Err(compose_goal_pause_note(
                    progress,
                    None,
                    "已按你的要求暂停自动推进；目标保留，回复继续即可接着推进。",
                ));
            }
        }
        *bound = Ok(current);
        Ok(latest)
    }

    fn goal_generation_key(channel: &str, chat_id: &str) -> String {
        rclaw_store::session::session_goal_generation_key(channel, chat_id)
    }

    fn goal_confirm_key(channel: &str, chat_id: &str) -> String {
        rclaw_store::session::session_goal_confirm_key(channel, chat_id)
    }

    /// 目标范围内的未完成后台执行身份（跨 turn 恢复用，绑定目标快照）。
    /// 键规则单一事实源在 store（会话删除 / 全清的级联清理用同一规则）。
    fn goal_pending_key(channel: &str, chat_id: &str) -> String {
        rclaw_store::session::session_goal_pending_key(channel, chat_id)
    }

    /// 账本「持久化不确定」标记键（codex R7 #30）：上次写入失败时落此标记，
    /// 读取端把账本视为状态未知而非空，阻塞自动推进。
    fn goal_pending_uncertain_key(channel: &str, chat_id: &str) -> String {
        rclaw_store::session::session_goal_pending_uncertain_key(channel, chat_id)
    }

    /// 账本 JSON 值是否属于该目标快照。
    fn goal_pending_value_matches_snapshot(value: &Value, snapshot: &GoalSnapshot) -> bool {
        value.get("objective").and_then(Value::as_str) == Some(snapshot.objective.as_str())
            && value.get("created_at").and_then(Value::as_i64) == Some(snapshot.created_at)
            && value.get("generation").and_then(Value::as_i64) == Some(snapshot.generation)
    }

    fn goal_pending_maps(
        value: &Value,
    ) -> Option<(
        std::collections::BTreeMap<String, String>,
        std::collections::BTreeMap<String, String>,
    )> {
        Some((
            serde_json::from_value(value.get("pending")?.clone()).ok()?,
            serde_json::from_value(value.get("failures")?.clone()).ok()?,
        ))
    }

    /// 账本与写失败标记取同一快照。缺账本或只有旧代账本时仍须恢复问答。
    fn load_goal_pending_work(
        journal: &rclaw_store::journal::JournalStore,
        channel: &str,
        chat_id: &str,
        snapshot: &GoalSnapshot,
        reconcile: bool,
    ) -> GoalPendingLedger {
        let Ok((ledger, marker)) = journal.kv_get_two(
            &Self::goal_pending_key(channel, chat_id),
            &Self::goal_pending_uncertain_key(channel, chat_id),
        ) else {
            return GoalPendingLedger::Unreadable;
        };
        let older = |value: &Value| {
            value
                .get("generation")
                .and_then(Value::as_i64)
                .is_some_and(|generation| generation >= 0 && generation < snapshot.generation)
        };
        let mut maps = match ledger {
            Some(value) if Self::goal_pending_value_matches_snapshot(&value, snapshot) => {
                Self::goal_pending_maps(&value)
            }
            Some(value) if !older(&value) => return GoalPendingLedger::Unreadable,
            _ => Some(Default::default()),
        };
        if let Some(marker) = marker.filter(|value| !older(value)) {
            if !reconcile
                || !Self::goal_pending_value_matches_snapshot(&marker, snapshot)
                || marker.get("uncertain").and_then(Value::as_bool) != Some(true)
            {
                return GoalPendingLedger::Unreadable;
            }
            // 写失败时 delta 保存的是整份尝试提交的状态，包括已删除的键。
            // 缺少完整映射的旧标记不能据以清账。
            maps = marker
                .get("delta")
                .and_then(Self::goal_pending_maps)
                .filter(|(pending, failures)| {
                    marker.get("has_work").and_then(Value::as_bool)
                        == Some(!pending.is_empty() || !failures.is_empty())
                });
        }
        let Some((mut pending, mut failures)) = maps else {
            return GoalPendingLedger::Unreadable;
        };
        let Ok((superseded, unresolved)) =
            crate::agent_tools::ask_user::question_ids_for_goal_checked(
                journal,
                channel,
                chat_id,
                &snapshot.objective,
                snapshot.created_at,
                snapshot.generation,
            )
        else {
            return GoalPendingLedger::Unreadable;
        };
        for id in superseded {
            let key = format!("question:{id}");
            pending.remove(&key);
            failures.remove(&key);
        }
        for id in unresolved {
            pending
                .entry(format!("question:{id}"))
                .or_insert_with(|| format!("ask_user: awaiting_user ({id})"));
        }
        GoalPendingLedger::Data(pending, failures)
    }

    // 正常提交、失败补记和确认策略在各自写事务内使用同一套会话与目标见证。
    fn goal_write_matches(
        tx: &rusqlite::Transaction<'_>,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
    ) -> rclaw_store::Result<bool> {
        use rusqlite::OptionalExtension;
        let goal_key = Self::goal_key(channel, chat_id);
        let gen_key = Self::goal_generation_key(channel, chat_id);
        let current_session: Option<i64> = tx
            .query_row(
                "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                rusqlite::params![channel, chat_id],
                |row| row.get(0),
            )
            .optional()?;
        match record_id {
            Some(expected) if current_session != Some(expected) => return Ok(false),
            None if current_session.is_none() => return Ok(false),
            _ => {}
        }
        let goal_text: Option<String> = tx
            .query_row(
                "SELECT value FROM kv WHERE key = ?1",
                rusqlite::params![goal_key],
                |row| row.get(0),
            )
            .optional()?;
        let goal_matches = goal_text
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .is_some_and(|goal| {
                goal.get("objective").and_then(Value::as_str) == Some(snapshot.objective.as_str())
                    && goal.get("created_at").and_then(Value::as_i64) == Some(snapshot.created_at)
            });
        if !goal_matches {
            return Ok(false);
        }
        let gen_text: Option<String> = tx
            .query_row(
                "SELECT value FROM kv WHERE key = ?1",
                rusqlite::params![gen_key],
                |row| row.get(0),
            )
            .optional()?;
        let gen_matches = match gen_text {
            Some(text) => serde_json::from_str::<i64>(&text).ok() == Some(snapshot.generation),
            None => snapshot.generation == 0,
        };
        Ok(gen_matches)
    }

    /// 在同一写事务里复核会话行、目标快照与既有账本后写入/删除待办账本
    /// （codex R8 #31）：任何一项在核对与写入之间变化都放弃本次写入（`Ok(false)`），
    /// 不覆盖/不清理新目标或重建会话的账本。`ledger = None` 表示删除账本。
    #[allow(clippy::too_many_arguments)]
    fn commit_goal_pending_work_tx(
        journal: &rclaw_store::journal::JournalStore,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
        ledger: Option<&Value>,
    ) -> rclaw_store::Result<bool> {
        use rusqlite::OptionalExtension;
        let pending_key = Self::goal_pending_key(channel, chat_id);
        let uncertain_key = Self::goal_pending_uncertain_key(channel, chat_id);
        let ledger_text = match ledger {
            Some(value) => Some(serde_json::to_string(value).map_err(|error| {
                rclaw_store::StoreError::Other(format!("待办账本序列化失败: {error}"))
            })?),
            None => None,
        };
        journal.db().transaction(|tx| {
            if !Self::goal_write_matches(tx, snapshot, channel, chat_id, record_id)? {
                return Ok(false);
            }
            // 既有账本：同快照或更早代次的陈旧账本允许覆盖/删除；若账本代次
            // 不早于当前目标（同代次却属别的快照，或比当前更新），说明状态不一致，
            // 拒绝替它做决定（codex R8 #31）。
            let existing_text: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    rusqlite::params![pending_key],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(existing) = existing_text.as_deref() {
                let allowed = serde_json::from_str::<Value>(existing)
                    .ok()
                    .is_some_and(|value| {
                        (Self::goal_pending_value_matches_snapshot(&value, snapshot)
                            && Self::goal_pending_maps(&value).is_some())
                            || value.get("generation").and_then(Value::as_i64)
                                .is_some_and(|generation| generation >= 0 && generation < snapshot.generation)
                    });
                if !allowed {
                    return Ok(false);
                }
            }
            match ledger_text {
                Some(text) => {
                    tx.execute(
                        "INSERT INTO kv(key, value, updated_at) VALUES (?1, ?2, ?3) \
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                        rusqlite::params![
                            pending_key,
                            text,
                            chrono::Utc::now().timestamp_millis()
                        ],
                    )?;
                }
                None => {
                    tx.execute(
                        "DELETE FROM kv WHERE key = ?1",
                        rusqlite::params![pending_key],
                    )?;
                }
            }
            // codex R10 #49：只清理属于本目标快照的不确定标记——别代标记不得被
            // 本次成功写入（哪怕来自无关非空账本）顺手清掉。
            let uncertain_text: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE key = ?1",
                    rusqlite::params![uncertain_key],
                    |row| row.get(0),
                )
                .optional()?;
            let clear_uncertain = match uncertain_text.as_deref() {
                Some(text) => serde_json::from_str::<Value>(text)
                    .ok()
                    .is_some_and(|marker| {
                        Self::goal_pending_value_matches_snapshot(&marker, snapshot)
                            && marker.get("uncertain").and_then(Value::as_bool) == Some(true)
                    }),
                None => false,
            };
            if clear_uncertain {
                tx.execute(
                    "DELETE FROM kv WHERE key = ?1",
                    rusqlite::params![uncertain_key],
                )?;
            }
            Ok(true)
        })
    }

    fn persist_goal_pending_work(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
        run: &mut Run,
        goal_generation: Option<i64>,
    ) {
        let key = Self::goal_pending_key(channel, chat_id);
        let uncertain_key = Self::goal_pending_uncertain_key(channel, chat_id);
        let journal = self.session.journal();
        if run.pending_ledger_unresolved() {
            match Self::load_goal_pending_work(&journal, channel, chat_id, snapshot, true) {
                GoalPendingLedger::Unreadable => {
                    tracing::warn!("目标待办账本仍不可读，拒绝覆盖既有状态（{key}）");
                    return;
                }
                GoalPendingLedger::Data(pending, failures) => {
                    run.restore_pending_work(pending, failures);
                    run.clear_pending_ledger_unresolved();
                }
            }
        }
        let (pending, failures) = run.pending_work_snapshot();
        let ledger_has_work = !pending.is_empty() || !failures.is_empty();
        let ledger_value = if !ledger_has_work {
            None
        } else {
            Some(serde_json::json!({
                "objective": &snapshot.objective,
                "created_at": snapshot.created_at,
                "generation": snapshot.generation,
                "pending": &pending,
                "failures": &failures,
            }))
        };
        match Self::commit_goal_pending_work_tx(
            &journal,
            snapshot,
            channel,
            chat_id,
            record_id,
            ledger_value.as_ref(),
        ) {
            Ok(true) => {
                run.clear_pending_ledger_uncertain();
                run.clear_pending_ledger_unresolved();
            }
            Ok(false) => {
                // 会话/目标/账本在核对与写入之间变化（替换/删除/并发新目标）：
                // 不覆盖新状态，也不落不确定标记（旧执行不得触碰新目标/新会话）。
                run.mark_pending_ledger_unresolved();
                tracing::info!(
                    goal_generation = ?goal_generation,
                    "目标待办账本持久化跳过：会话/目标/账本已变化（{key}）"
                );
            }
            Err(error) => {
                // codex R7 #30：写入失败不得静默 fail-open——留下不确定标记
                // （读取端视为状态未知）并阻塞本轮自动推进。
                // codex R9 #37：标记携带 has_work——写失败时内存里是否有未落库
                // 工作；重启后空内存 + has_work 标记不得被空提交解除阻塞。
                tracing::warn!("目标待办持久化失败（{key}）: {error}");
                run.mark_pending_ledger_uncertain();
                let marker = serde_json::json!({
                    "uncertain": true,
                    "reason": "write_failed",
                    "has_work": ledger_has_work,
                    "objective": &snapshot.objective,
                    "created_at": snapshot.created_at,
                    "generation": snapshot.generation,
                    "delta": {
                        "pending": &pending,
                        "failures": &failures,
                    },
                });
                let _ = journal.db().transaction(|tx| {
                    if Self::goal_write_matches(tx, snapshot, channel, chat_id, record_id)? {
                        journal.kv_set_tx(tx, &uncertain_key, &marker)?;
                    }
                    Ok(())
                });
            }
        }
    }

    // 跨连接可能在旧命令提交后立刻建立新目标。只清除已无目标或可证实过期的状态。
    fn clear_goal_confirmation(&self, channel: &str, chat_id: &str) {
        use rusqlite::OptionalExtension;
        let journal = self.session.journal();
        let key = (channel.to_string(), chat_id.to_string());
        let previous = self
            .goal_confirmation_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .map(|entry| entry.snapshot.clone());
        let result = journal.db().transaction(|tx| {
            let read = |key: String| -> rclaw_store::Result<Option<String>> {
                Ok(tx
                    .query_row(
                        "SELECT value FROM kv WHERE key = ?1",
                        rusqlite::params![key],
                        |row| row.get(0),
                    )
                    .optional()?)
            };
            let current = if read(Self::goal_key(channel, chat_id))?.is_some() {
                let raw = read(Self::goal_generation_key(channel, chat_id))?;
                Some(
                    raw.as_deref()
                        .map(serde_json::from_str::<i64>)
                        .transpose()?
                        .unwrap_or(0),
                )
            } else {
                None
            };
            for name in [
                rclaw_store::session::session_goal_pause_key(channel, chat_id),
                Self::goal_confirm_key(channel, chat_id),
                Self::goal_pending_key(channel, chat_id),
                Self::goal_pending_uncertain_key(channel, chat_id),
            ] {
                if let Some(generation) = current {
                    let older = read(name.clone())?
                        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                        .and_then(|value| value.get("generation")?.as_i64())
                        .is_some_and(|old| old >= 0 && old < generation);
                    if !older {
                        continue;
                    }
                }
                journal.kv_delete_tx(tx, &name)?;
            }
            Ok(current)
        });
        if let (Ok(current), Some(previous)) = (result, previous) {
            let mut memory = self
                .goal_confirmation_memory
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if current.is_none_or(|generation| previous.generation < generation)
                && memory
                    .get(&key)
                    .is_some_and(|entry| entry.snapshot == previous)
            {
                memory.remove(&key);
            }
        }
    }

    /// 内存里的有效确认策略（快照匹配才生效）：(required, 持久化不确定, 读取未解决)。
    fn goal_confirmation_memory_get(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
    ) -> Option<(bool, bool, bool)> {
        let map = self
            .goal_confirmation_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.get(&(channel.to_string(), chat_id.to_string()))
            .filter(|state| &state.snapshot == snapshot)
            .map(|state| {
                (
                    state.required,
                    state.persistence_uncertain,
                    state.read_unresolved,
                )
            })
    }

    fn set_goal_confirmation_memory(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        required: bool,
        persistence_uncertain: bool,
        read_unresolved: bool,
    ) {
        let mut map = self
            .goal_confirmation_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.insert(
            (channel.to_string(), chat_id.to_string()),
            GoalConfirmationMemory {
                snapshot: snapshot.clone(),
                required,
                persistence_uncertain,
                read_unresolved,
            },
        );
    }

    /// 该目标代次的显式「每阶段确认」策略持久化读取：
    /// `Ok(Some(bool))` = 已持久化；`Ok(None)` = 尚未为该代次初始化；
    /// `Err(())` = 读取失败，策略状态不确定（不得回退到原目标假设）。
    fn goal_confirmation_policy_persisted(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
    ) -> std::result::Result<Option<bool>, ()> {
        let value = match self
            .session
            .journal()
            .kv_get_strict(&Self::goal_confirm_key(channel, chat_id))
        {
            Ok(value) => value,
            Err(_) => return Err(()),
        };
        let Some(value) = value else {
            return Ok(None);
        };
        let objective = value.get("objective").and_then(Value::as_str).ok_or(())?;
        let created_at = value.get("created_at").and_then(Value::as_i64).ok_or(())?;
        let generation = value
            .get("generation")
            .and_then(Value::as_i64)
            .filter(|generation| *generation >= 0)
            .ok_or(())?;
        if generation < snapshot.generation {
            return Ok(None);
        }
        if generation != snapshot.generation
            || objective != snapshot.objective
            || created_at != snapshot.created_at
        {
            return Err(());
        }
        value
            .get("required")
            .and_then(Value::as_bool)
            .map(Some)
            .ok_or(())
    }

    fn store_goal_confirmation(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        required: bool,
        record_id: Option<i64>,
        initialize: bool,
    ) {
        let journal = self.session.journal();
        let key = Self::goal_confirm_key(channel, chat_id);
        let value = serde_json::json!({
            "objective": &snapshot.objective,
            "created_at": snapshot.created_at,
            "generation": snapshot.generation,
            "required": required,
        });
        let result = journal.db().transaction(|tx| {
            use rusqlite::OptionalExtension;
            if !Self::goal_write_matches(tx, snapshot, channel, chat_id, record_id)? {
                return Ok(false);
            }
            // 推断初值不能覆盖另一连接在初读之后刚提交的指令或未知状态。
            if initialize {
                let raw: Option<String> = tx
                    .query_row(
                        "SELECT value FROM kv WHERE key = ?1",
                        rusqlite::params![key],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(raw) = raw {
                    let old = serde_json::from_str::<Value>(&raw)?;
                    if !old
                        .get("generation")
                        .and_then(Value::as_i64)
                        .is_some_and(|n| n >= 0 && n < snapshot.generation)
                    {
                        return Ok(false);
                    }
                }
            }
            journal.kv_set_tx(tx, &key, &value)?;
            Ok(true)
        });
        match result {
            Ok(true) => self
                .set_goal_confirmation_memory(snapshot, channel, chat_id, required, false, false),
            Ok(false) => {}
            Err(error) => {
                tracing::warn!("每阶段确认策略持久化失败（策略保留在内存并阻止自动续跑）: {error}");
                self.set_goal_confirmation_memory(
                    snapshot, channel, chat_id, required, true, false,
                );
            }
        }
    }

    /// 每轮请求前同步「每阶段确认」显式策略：按目标代次初始化，只有适用的用户
    /// 指令（目标相关/明确阶段范围/纯确认指令）才能翻转；多条插队指令按到达
    /// 顺序逐条应用，后到的撤销/恢复覆盖先到的决定。
    fn sync_goal_confirmation(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        latest_user: &str,
        record_id: Option<i64>,
    ) {
        // 只有尚未落盘的策略需要重试。健康缓存不能代替另一连接的新决定。
        let memory = self.goal_confirmation_memory_get(snapshot, channel, chat_id);
        let retry = memory.and_then(|(required, uncertain, unreadable)| {
            (uncertain && !unreadable).then_some(required)
        });
        let persisted = self.goal_confirmation_policy_persisted(snapshot, channel, chat_id);
        let mut required = retry
            .or_else(|| persisted.ok().flatten())
            .unwrap_or_else(|| {
                memory.is_some_and(|(required, _, _)| required)
                    || goal_requires_stage_confirmation(&snapshot.objective)
            });
        let mut changed = false;
        for directive in goal_confirmation_directives(latest_user) {
            if !goal_confirmation_instruction_applicable(snapshot, &directive) {
                continue;
            }
            let revoked = goal_confirmation_revoked(&directive);
            let requires = goal_requires_stage_confirmation(&directive);
            if revoked && !requires {
                // 显式策略指令本身就是决定：即使值与当前相同也记 changed，
                // 以便覆盖未解决的持久化读取（codex R7 #39）。
                required = false;
                changed = true;
            } else if requires && !revoked {
                required = true;
                changed = true;
            }
        }
        if !changed {
            match persisted {
                Err(()) => {
                    if retry.is_none() {
                        self.set_goal_confirmation_memory(
                            snapshot, channel, chat_id, required, true, true,
                        );
                    }
                    return;
                }
                // 先前写失败的撤销不覆盖后来读到的确认要求。
                Ok(Some(current)) if retry != Some(true) || current => {
                    self.set_goal_confirmation_memory(
                        snapshot, channel, chat_id, current, false, false,
                    );
                    return;
                }
                _ => {}
            }
        }
        if persisted == Ok(Some(required)) {
            self.set_goal_confirmation_memory(snapshot, channel, chat_id, required, false, false);
            return;
        }
        self.store_goal_confirmation(
            snapshot,
            channel,
            chat_id,
            required,
            record_id,
            !changed && retry != Some(true),
        );
    }

    /// 续跑前复核持久策略；未写入的指令与不可读策略都阻止自动推进。
    fn goal_confirmation_continuation_block(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
    ) -> Option<&'static str> {
        const CONFIRM_REQUIRED: &str = "目标要求每阶段等待确认，当前阶段完成后停下等待用户确认";
        let memory = self.goal_confirmation_memory_get(snapshot, channel, chat_id);
        if let Some((_, true, false)) = memory {
            return Some("每阶段确认策略的持久化状态不确定，暂停自动推进");
        }
        match self.goal_confirmation_policy_persisted(snapshot, channel, chat_id) {
            Ok(Some(required)) => required.then_some(CONFIRM_REQUIRED),
            Ok(None) => {
                let required = memory.is_some_and(|(required, _, _)| required)
                    || goal_requires_stage_confirmation(&snapshot.objective);
                required.then_some(CONFIRM_REQUIRED)
            }
            Err(()) => Some("无法确认每阶段确认策略（持久化读取失败），暂停自动推进"),
        }
    }

    /// 目标重验证三态（codex R10 #48）：`Valid` = 会话行与目标代次均核对一致；
    /// `Changed` = 明确已替换/清除；`Unknown` = 读失败（状态未知，不得当作可推进）。
    fn goal_snapshot_revalidation(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
        include_paused: bool,
    ) -> GoalSnapshotRevalidation {
        match self.session.journal().session_goal(channel, chat_id) {
            Ok(Some(goal))
                if (record_id.is_none() || goal.record_id == record_id)
                    && (include_paused || goal.paused_at.is_none())
                    && goal.generation == snapshot.generation
                    && goal.created_at == snapshot.created_at
                    && goal.objective == snapshot.objective =>
            {
                GoalSnapshotRevalidation::Valid
            }
            Ok(_) => GoalSnapshotRevalidation::Changed,
            Err(_) => GoalSnapshotRevalidation::Unknown,
        }
    }

    /// 快照是否仍对应当前目标（包括暂停中的目标）。
    /// 持久化/写事务前的软核对：读取失败交给事务内复核（R9 #36），不把待办误判
    /// 成「目标已替换」而丢掉；推进/完成决策改用 `goal_snapshot_verified_for_decision`。
    fn goal_snapshot_still_valid(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
    ) -> bool {
        !matches!(
            self.goal_snapshot_revalidation(snapshot, channel, chat_id, record_id, true),
            GoalSnapshotRevalidation::Changed
        )
    }

    /// 推进/完成决策闸门（codex R10 #48）：只有完整重验证成功才允许继续/清除；
    /// 读失败（Unknown）标记目标状态未解决并阻塞所有推进/完成决策，保留最后绑定
    /// 等待读取恢复。
    fn goal_snapshot_verified_for_decision(
        &self,
        snapshot: &GoalSnapshot,
        channel: &str,
        chat_id: &str,
        record_id: Option<i64>,
        run: &mut Run,
    ) -> bool {
        match self.goal_snapshot_revalidation(snapshot, channel, chat_id, record_id, false) {
            GoalSnapshotRevalidation::Valid => {
                run.clear_goal_state_unresolved();
                true
            }
            GoalSnapshotRevalidation::Changed => false,
            GoalSnapshotRevalidation::Unknown => {
                run.mark_goal_state_unresolved();
                false
            }
        }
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
            Self::bound_goal_audit_text(&completed_block, 6000),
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
                    block.push_str(&Self::bound_goal_audit_text(
                        &format!("\n- {}", progress.completed.join("\n- ")),
                        2400,
                    ));
                }
                if !progress.evidence.is_empty() {
                    block.push_str("\n证据：");
                    block.push_str(&Self::bound_goal_audit_text(
                        &format!("\n- {}", progress.evidence.join("\n- ")),
                        2400,
                    ));
                }
                if let Some(next) = &progress.next_step {
                    block.push_str(&format!("\n下一步：{next}"));
                }
            }
        }
        Some(block)
    }

    /// `/goal [目标文本|pause|resume|clear]`：设定当前会话的长期目标。
    ///
    /// - 无参：显示当前目标（或未设定提示）；
    /// - `pause` / `resume`：暂停 / 恢复提醒与自动推进；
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
            command @ (GoalCommand::Show | GoalCommand::Pause | GoalCommand::Resume) => {
                use rclaw_store::session::GoalAction;
                let goal = match journal.session_goal(channel, chat_id) {
                    Ok(Some(goal)) => goal,
                    Ok(None) => {
                        return GoalCommandOutcome::Reply(
                            "当前会话未设定目标。用 /goal <目标文本> 设定。".into(),
                        )
                    }
                    Err(error) => {
                        return GoalCommandOutcome::Reply(format!("读取会话目标失败：{error}"))
                    }
                };
                if !matches!(witness, commands::RecordWitness::Any)
                    && record_witness(witness).0 != goal.record_id
                {
                    return GoalCommandOutcome::Reply("会话记录已变化，命令未执行".into());
                }
                if matches!(command, GoalCommand::Show) {
                    let hint = if goal.paused_at.is_some() {
                        "目标已暂停，用 /goal resume 恢复。"
                    } else if self.opts.goal_audit_enabled {
                        "付费模型按阶段推进，核对达成后自动清除。网页模型需重新发送目标内容并手动清除。用 /goal pause 暂停。"
                    } else {
                        "自动阶段推进与完成审计已关闭。用 /goal pause 暂停提醒。"
                    };
                    return GoalCommandOutcome::Reply(format!(
                        "🎯 当前会话目标：{}\n\n{hint}用 /goal clear 清除，/goal <新目标> 覆盖。",
                        goal.objective
                    ));
                }
                let pause = matches!(command, GoalCommand::Pause);
                let action = if pause {
                    GoalAction::Pause
                } else {
                    GoalAction::Resume
                };
                let result = journal.update_session_goal(channel, chat_id, &goal, action);
                GoalCommandOutcome::Reply(match result {
                    Err(error) => format!("更新会话目标失败：{error}"),
                    Ok(_) if pause => "⏸ 已暂停本机的目标提醒与自动推进。当前请求不会被取消，用 /goal resume 恢复。".into(),
                    Ok(_) => "🎯 会话目标已恢复。付费模型可发送「继续」，网页模型请重新发送目标内容。".into(),
                })
            }
            GoalCommand::Clear => {
                // 未设定时也按成功回执（幂等，不制造错误噪音）。
                let (expected, absent) = record_witness(witness);
                match journal.kv_delete_if_session(&key, channel, chat_id, expected, absent) {
                    Ok(true) => {}
                    Ok(false) => {
                        return GoalCommandOutcome::Reply("会话记录已变化，命令未执行".to_string())
                    }
                    Err(error) => {
                        tracing::warn!("清除会话目标失败: {error}");
                        return GoalCommandOutcome::Reply("清除目标失败，请稍后重试。".to_string());
                    }
                }
                goal_checkpoint::remove_stale(&journal, channel, chat_id);
                self.clear_goal_confirmation(channel, chat_id);
                GoalCommandOutcome::Reply("✅ 会话目标已清除。".to_string())
            }
            GoalCommand::Set(objective) => {
                let objective = objective.trim();
                if objective.chars().count() > 2000 {
                    return GoalCommandOutcome::Reply(
                        "目标文本过长（上限 2000 字符）；请提炼为可核对的结果性描述。".to_string(),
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
                let mut generation = None;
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
                } else {
                    // 回执发送和 turn 准入之间可能发生同名重设，必须携带写入事务返回的代次。
                    generation = if matches!(witness, commands::RecordWitness::Any) {
                        journal.kv_set_and_increment(&key, &payload, &gen_key).ok()
                    } else {
                        journal
                            .kv_set_if_session_and_increment(
                                &key, &payload, channel, chat_id, expected, absent, &gen_key,
                            )
                            .ok()
                            .flatten()
                    };
                    if generation.is_some() {
                        rclaw_store::web_store::GoalTicketWrite::Applied
                    } else {
                        rclaw_store::web_store::GoalTicketWrite::Rejected
                    }
                };
                match outcome {
                    rclaw_store::web_store::GoalTicketWrite::Applied => {
                        // 新目标不继承旧目标的“每阶段确认”要求。
                        goal_checkpoint::remove_stale(&journal, channel, chat_id);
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
                            generation,
                        }
                    }
                    rclaw_store::web_store::GoalTicketWrite::AlreadyApplied => {
                        GoalCommandOutcome::Set {
                            receipt: "🎯 该发送已处理过目标设定（重复投递未改写目标）。"
                                .to_string(),
                            objective: objective.to_string(),
                            generation,
                        }
                    }
                    rclaw_store::web_store::GoalTicketWrite::Rejected => GoalCommandOutcome::Reply(
                        "发送凭证或会话记录已变化，目标未写入；请重新发送".to_string(),
                    ),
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
                match tx.try_send(self.interjection(&msg)) {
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
    pub fn invalidate_model_selection(&self, channel: &str, chat: &str) {
        if let Some(slash) = self.slash.as_ref() {
            slash.forget_session_model_cached_only(channel, chat);
        }
    }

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
        mut msg: BusMessage,
        cancel: CancellationToken,
        event_rx: mpsc::Receiver<Interjection>,
        event_tx: mpsc::Sender<Interjection>,
    ) {
        let key = TurnKey::from_msg(&msg);

        // Web 首发已在提交事务建行。领取或拒绝后无法再查 pending 票，
        // 先绑定票据中用户消息所属的会话，失败通知也不能跳转到同名新行。
        if let (None, Some(send_id)) = (msg.expected_record_id(), msg.web_send_id()) {
            if let Some(row) = self
                .session
                .pending_turn_binding(send_id)
                .ok()
                .flatten()
                .filter(|ticket| ticket.channel == msg.channel && ticket.chat_id == msg.chat_id)
                .and_then(|ticket| ticket.session_row_id)
            {
                msg = msg.with_expected_record_id(row);
            }
        }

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
        let mut bot_reject_reason = if bot_scoped {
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
        // 交接和群聊也冻结本次覆盖。失效的选择走同一拒绝回执，调用者无需等到超时。
        let bot_override = match (&persona, &self.slash) {
            (Some(_), Some(slash)) => {
                match slash.bot_session_override(&msg.channel, &msg.chat_id) {
                    Ok(provider) => provider,
                    Err(reason) => {
                        bot_reject_reason = Some(reason);
                        None
                    }
                }
            }
            _ => None,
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
                                    bot_override,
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
        bot_override: Option<Arc<dyn rclaw_llm::Provider>>,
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
        let base_provider = if let Some(bot) = &persona {
            bot_override.or_else(|| bot.provider.clone())
        } else {
            self.slash
                .as_ref()
                .and_then(|slash| slash.session_provider(&msg.channel, &msg.chat_id))
        }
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
        let mut static_schema = self.request_tool_schemas(persona.as_deref());
        let mut state = TurnState::new(&static_schema);
        state.apply_persona(persona.as_deref());
        let search_disabled = self.slash.as_ref().is_some_and(|slash| {
            let search = slash.paid_search_state(&msg.channel, &msg.chat_id);
            search.supported && !search.current
        });
        if search_disabled {
            state.disable_search(&mut static_schema);
        }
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
        // 目标快照在轮开始时捕获一次；请求期若刷新到新的目标快照（首轮读取失败后
        // 恢复、或轮内插队/设定了目标）再与阶段进度一起重绑（codex R8 #32），后续
        // 持久化绑定当前快照（codex R7 #31）。读取失败显式区分（codex R9 #36）：
        // 存在性未知 ≠ 无目标，先阻塞自动推进直至成功重读。
        // 自动续轮中的 /goal 插话可能延期到下一轮才重投。原指令仍按普通请求处理，
        // 不得拿它授权、审计或登记已经改成另一项任务的目标。
        let stored_goal = self
            .session
            .journal()
            .session_goal(&msg.channel, &msg.chat_id)
            .map_err(|_| ());
        // 暂停后新开的普通轮不继承工具账本，但仍可显式修改本目标的逐阶段确认策略。
        let paused_policy = stored_goal
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .filter(|goal| {
                goal.paused_at.is_some()
                    && msg.interjected_goal().is_none()
                    && msg.content == msg.display_content()
            })
            .cloned()
            .map(GoalSnapshot::from);
        let goal_pending_snapshot_read =
            stored_goal.map(|goal| GoalSnapshot::for_message(goal, &msg));
        // 授权与待办分别记录首次核实；插话可以先核实目标，也可以核实当前无目标。
        let mut intent_snapshot = goal_pending_snapshot_read.clone();
        // codex R10 #47：首轮目标读取失败 ⇒ 初始绑定不确定；后续首次成功读取时
        // 必须保留/对账这段窗口里观察到的生命周期事件，不能直接清空。
        let mut initial_goal_binding_uncertain = goal_pending_snapshot_read.is_err();
        // 跨 turn 回执账本按目标代次隔离（codex R8 #49）：只继承同目标代次的历史回执，
        // 旧目标的成功写入不得阻塞新目标要求的新写入。
        let mut ledger_goal_generation = goal_pending_snapshot_read
            .as_ref()
            .ok()
            .and_then(|snapshot| snapshot.as_ref())
            .map(|s| s.generation);
        let mut run = Run::new_with_base(&msg.content, self.opts.max_tool_iter, &self.layout.base);
        let mut goal_pending_snapshot = match goal_pending_snapshot_read {
            Ok(snapshot) => snapshot,
            Err(()) => {
                run.mark_goal_state_unresolved();
                tracing::warn!(
                    "目标状态读取失败（{}:{}），存在性未知：自动推进已阻塞直至读取恢复",
                    msg.channel,
                    msg.chat_id
                );
                None
            }
        };
        run.seed_effect_receipts(self.ledger_seed(
            &msg.channel,
            &msg.chat_id,
            ledger_goal_generation,
        ));
        // 恢复上一 turn 遗留的目标范围内未完成后台执行身份（后台任务跨 turn 仍在跑时，
        // 新 turn 不能从空 pending 账本开始审计/自动推进）。快照在轮开始时捕获一次并
        // 整轮保持：后续持久化必须绑定【同一份】目标快照（codex R7 #31），慢工具调用
        // 期间目标被替换时，旧执行的账本不得挂到新目标上（也不得被清掉）。
        if let Some(snapshot) = &goal_pending_snapshot {
            match Self::load_goal_pending_work(
                &self.session.journal(),
                &msg.channel,
                &msg.chat_id,
                snapshot,
                false,
            ) {
                GoalPendingLedger::Data(pending, failures) => {
                    run.restore_pending_work(pending, failures);
                }
                // codex R7 #30：读取失败 / 上次写入失败留下不确定标记 → 状态未知，
                // 阻塞自动推进直至读取恢复；不能用空账本顶替未知状态。
                GoalPendingLedger::Unreadable => {
                    run.mark_pending_ledger_unresolved();
                    tracing::warn!(
                        "目标待办账本持久化读取失败（{}:{}），自动推进已阻塞",
                        msg.channel,
                        msg.chat_id
                    );
                }
            }
        }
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
        let persisted_msg = persisted_user_message(&msg);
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
                    if let (true, Some(record_id)) = (require_absent, committed_record) {
                        self.observe("session_created", |observer| {
                            observer.session_created(&msg, record_id)
                        });
                    }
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
                                None,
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
        let mut turn_usage = rclaw_store::usage::TurnUsage::default();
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
        let mut effective_user_content = msg.content.clone();
        // 最后一次推理迭代收到新用户输入：输入延后到下一轮，旧候选/审计不得交付。
        let mut deferred_takeover = false;
        // 最近一条用户指令（初始消息或最新插队）：暂停/确认等按最新指令判断。
        let mut latest_user_instruction = msg.content.clone();
        // 每份用户指令只应用一次，后续迭代不能重放旧撤销来覆盖外部的新策略。
        if !is_cron && msg.source() == MessageSource::User {
            if let Some(snapshot) = intent_snapshot
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .or(paused_policy.as_ref())
            {
                self.sync_goal_confirmation(
                    snapshot,
                    &msg.channel,
                    &msg.chat_id,
                    &latest_user_instruction,
                    turn_record_id,
                );
            }
        }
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
        let mut iteration_limit = self.opts.max_tool_iter;
        let goal_ceiling = iteration_limit.saturating_mul(self.opts.goal_max_windows.clamp(1, 8));
        let mut output_snapshot_before: Option<HashMap<String, (i64, i64)>> = None;
        if !cancelled {
            // turn 开始：重置工具的 per-turn 状态（如 memory 工具的同 turn 失败熔断计数，
            // 避免计数跨 turn 累积）。
            self.tools.reset_turn_state();
            'react: for iter in 0..goal_ceiling {
                if iter >= iteration_limit {
                    break;
                }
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
                        // 用户接管后按普通请求处理，旧续轮见证失效不得吞掉已落库的插话。
                        continuation_witness = None;
                        // 补充并入 turn 目标：完成闸门对「目标点名的动作必须本 turn
                        // 回执证明」的约束要覆盖 turn 中新到达的请求。
                        latest_user_instruction = match self.absorb_goal_interjections(
                            &msg,
                            &mut intent_snapshot,
                            &mut effective_user_content,
                            &interjections,
                            &mut run,
                            &mut goal_progress,
                            turn_record_id,
                        ) {
                            Ok(latest) => latest,
                            Err(note) => {
                                state.validated_media_markers.clear();
                                final_text = Some(goal_append_stage_bodies(
                                    &note,
                                    &goal_progress.stage_bodies,
                                ));
                                break 'react;
                            }
                        };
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
                let mut retry_limit = None;
                // 手动计数而非 `for attempt in 0..=max_retries`：reactive compact 后的原地
                // 重试不消耗重试预算（它不是「同样的请求再试一次」），否则 max_retries=0
                // 时压缩成功却因循环耗尽而既无结果也无错误文案地结束本轮。
                let mut attempt: u32 = 0;
                'retry: loop {
                    if cancel.is_cancelled() {
                        cancelled = true;
                        break 'retry;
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
                    // codex R9 #36：请求期目标读取失败 ≠ 目标消失——保留最后已验证
                    // 绑定（goal_snapshot_for_request 不被读失败改成 None），不重绑、
                    // 不清账本；尚无任何绑定时标记存在性未知并阻塞自动推进。
                    // 重试和压缩后，冻结见证与本次请求必须使用同一次读取。
                    // 在重绑账本或清空旧阶段正文前拦截换代和读取失败。
                    let stored = self
                        .session
                        .journal()
                        .session_goal(&msg.channel, &msg.chat_id);
                    let paused = matches!(&stored, Ok(Some(goal)) if goal.paused_at.is_some());
                    let request_snapshot_read = stored.map_err(|_| ()).map(|goal| {
                        if intent_snapshot.is_err() {
                            GoalSnapshot::for_message(goal, &msg)
                        } else {
                            goal.map(GoalSnapshot::from)
                        }
                    });
                    route_revision_for_request = self
                        .slash
                        .as_ref()
                        .map(|slash| slash.session_revision_of(&msg.channel, &msg.chat_id));
                    if let Some((bound_snapshot, bound_route, bound_record)) =
                        continuation_witness.as_ref()
                    {
                        let now_snapshot =
                            request_snapshot_read.as_ref().ok().and_then(Option::as_ref);
                        let now_record = self
                            .session
                            .session_row_id(&msg.channel, &msg.chat_id)
                            .ok()
                            .flatten();
                        if paused
                            || now_snapshot != Some(bound_snapshot)
                            || route_revision_for_request != *bound_route
                            || now_record != *bound_record
                        {
                            tracing::info!("继续推进期间目标/路由/会话变化，停止旧目标自动推进");
                            final_text = Some(goal_append_stage_bodies(
                                "（目标或会话设置已变化或无法核实，已停止自动推进。）",
                                &goal_progress.stage_bodies,
                            ));
                            break 'react;
                        }
                    }
                    let apply_initial_instruction = intent_snapshot.is_err();
                    match request_snapshot_read {
                        Err(()) => {
                            // codex R10 #48：已有请求快照时读失败同样标记未解决——
                            // 保留最后绑定供恢复，但在重验证成功前阻塞所有推进/完成决策。
                            run.mark_goal_state_unresolved();
                        }
                        Ok(latest) if intent_snapshot.as_ref().is_ok_and(|s| s != &latest) => {
                            // 只有明确的 /goal 插话才能改绑本轮。目标栏和同步操作
                            // 停止旧目标推进，当前工具回执仍属于发起请求的目标。
                            run.clear_goal_state_unresolved();
                            goal_snapshot_for_request = None;
                            latest_user_instruction.clear();
                        }
                        Ok(latest_snapshot) => {
                            run.clear_goal_state_unresolved();
                            goal_snapshot_for_request = latest_snapshot;
                            let first_binding_was_uncertain =
                                initial_goal_binding_uncertain && goal_pending_snapshot.is_none();
                            if apply_initial_instruction {
                                intent_snapshot = Ok(goal_snapshot_for_request.clone());
                            }
                            initial_goal_binding_uncertain = false;
                            // codex R8 #32：请求期刷新到不同目标快照（首轮读取瞬时失败后恢复、
                            // 或轮内插队/设定了新目标）时，待办跟踪与阶段进度一起重绑：
                            // 丢弃旧目标的内存待办、加载新目标既有账本，后续启动的后台执行
                            // 才能按当前快照持久化（否则首次观察到的目标下启动的工作永不落账）。
                            if goal_pending_snapshot != goal_snapshot_for_request {
                                // Never carry a private checklist to a different goal generation.
                                state.plan = None;
                                let rebound_from_previous_goal = goal_pending_snapshot.is_some();
                                goal_pending_snapshot = goal_snapshot_for_request.clone();
                                ledger_goal_generation =
                                    goal_pending_snapshot.as_ref().map(|s| s.generation);
                                if first_binding_was_uncertain {
                                    // codex R10 #47：初始读取失败期间的绑定不确定——保留
                                    // 已观察的后台生命周期事件/内存待办，合并新代次账本时
                                    // 按事件顺序重放对账（restore_pending_work 内完成），
                                    // 只按已核验代次重播种子回执（不保留 None 下播的旧
                                    // 代次回执；本 turn 已产生的实证回执保留）。
                                    run.replace_seeded_effect_receipts(self.ledger_seed(
                                        &msg.channel,
                                        &msg.chat_id,
                                        ledger_goal_generation,
                                    ));
                                } else {
                                    run.reset_pending_work();
                                    // codex R9 #47：换绑到新目标代次时分区/重置全部 goal
                                    // 专属 effects（种子回执/本轮回执/产物效果/未解决副作用
                                    // 错误）——旧 goal 的 effects 不得在新 generation 下导出
                                    // 或行使否决；随后按新 generation 重新播种。
                                    if rebound_from_previous_goal {
                                        run.reset_goal_effects();
                                        run.seed_effect_receipts(self.ledger_seed(
                                            &msg.channel,
                                            &msg.chat_id,
                                            ledger_goal_generation,
                                        ));
                                    } else {
                                        // 从权威「无目标」首次绑定：仍按已核验代次重播
                                        // 种子回执，清除 None 代次播种的旧回执（R10 #47）。
                                        run.replace_seeded_effect_receipts(self.ledger_seed(
                                            &msg.channel,
                                            &msg.chat_id,
                                            ledger_goal_generation,
                                        ));
                                    }
                                }
                                if let Some(snapshot) = goal_pending_snapshot.as_ref() {
                                    match Self::load_goal_pending_work(
                                        &self.session.journal(),
                                        &msg.channel,
                                        &msg.chat_id,
                                        snapshot,
                                        false,
                                    ) {
                                        GoalPendingLedger::Data(pending, failures) => {
                                            run.restore_pending_work(pending, failures);
                                        }
                                        GoalPendingLedger::Unreadable => {
                                            run.mark_pending_ledger_unresolved();
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // 暂停只保留回执和待办的绑定，不向模型注入目标或启动阶段审计。
                    if paused {
                        goal_snapshot_for_request = None;
                    }
                    if let Some(snapshot) = goal_snapshot_for_request.as_ref() {
                        let changed = goal_progress.bound_snapshot.as_ref() != Some(snapshot)
                            || goal_progress.bound_record_id != turn_record_id;
                        goal_progress.bind(snapshot, turn_record_id);
                        if changed && !is_cron && msg.source() == MessageSource::User {
                            goal_progress.previous_stage = goal_checkpoint::load(
                                &self.session.journal(),
                                snapshot,
                                &msg.channel,
                                &msg.chat_id,
                                turn_record_id,
                            );
                        }
                        if !is_cron && msg.source() == MessageSource::User {
                            let input = if apply_initial_instruction {
                                latest_user_instruction.as_str()
                            } else {
                                ""
                            };
                            self.sync_goal_confirmation(
                                snapshot,
                                &msg.channel,
                                &msg.chat_id,
                                input,
                                turn_record_id,
                            );
                        }
                        // 发送进度、等待重试或插话期间，用户可能收紧授权或要求逐阶段确认。
                        if continuation_witness.is_some() || goal_progress.next_step.is_some() {
                            let authorized =
                                goal_progress.next_step.as_deref().is_some_and(|next| {
                                    goal_next_step_authorized(
                                        &snapshot.objective,
                                        &effective_user_content,
                                        next,
                                    )
                                });
                            let block = if authorized {
                                self.goal_confirmation_continuation_block(
                                    snapshot,
                                    &msg.channel,
                                    &msg.chat_id,
                                )
                            } else {
                                Some("最新指令不再授权原定下一步，已停止自动推进")
                            };
                            if let Some(reason) = block {
                                goal_progress.pause_reason = Some(reason.to_string());
                                let note = compose_goal_pause_note(&goal_progress, None, reason);
                                final_text = Some(goal_append_stage_bodies(
                                    &note,
                                    &goal_progress.stage_bodies,
                                ));
                                break 'react;
                            }
                        }
                    }
                    let goal_relevant_request =
                        goal_snapshot_for_request.as_ref().is_some_and(|snapshot| {
                            goal_message_relevant(snapshot, &latest_user_instruction)
                        });
                    if goal_relevant_request {
                        if goal_progress.stage_row_ids.is_empty() {
                            if let Some(previous) = &goal_progress.previous_stage {
                                tail_message
                                    .content
                                    .push(ContentBlock::text(previous.hint(state.plan.is_none())));
                            }
                        }
                        if let Some(block) = Self::goal_reminder_block(
                            goal_snapshot_for_request.as_ref(),
                            Some(&goal_progress),
                            self.opts.goal_audit_enabled,
                        ) {
                            tail_message.content.push(ContentBlock::text(block));
                        }
                    }
                    if let Some(plan) = state.plan_hint() {
                        tail_message.content.push(ContentBlock::text(plan));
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
                    let mut req = ChatRequest {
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
                    let tighter_limit = request_budget::fit(&mut req, &self.opts, retry_limit);
                    let input = usage::InputEstimate::request(&req, true);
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
                            turn_usage.add(input.record(
                                &self.session,
                                turn_provider.as_ref(),
                                &oc,
                            ));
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
                                retry_limit = tighter_limit;
                                if compressed || retry_limit.is_some() {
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
                        let can_continue = iter + 1 < iteration_limit;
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
                            continuation_witness = None;
                            latest_user_instruction = match self.absorb_goal_interjections(
                                &msg,
                                &mut intent_snapshot,
                                &mut effective_user_content,
                                &interjections,
                                &mut run,
                                &mut goal_progress,
                                turn_record_id,
                            ) {
                                Ok(latest) => latest,
                                Err(note) => {
                                    state.validated_media_markers.clear();
                                    final_text = Some(goal_append_stage_bodies(
                                        &note,
                                        &goal_progress.stage_bodies,
                                    ));
                                    break 'react;
                                }
                            };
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
                        disclosed_delivery = run.has_unresolved_effect_errors();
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
                                    "仍有操作未确认成功，已保留目标并暂停自动推进。",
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
                            if self.goal_snapshot_verified_for_decision(
                                &snapshot,
                                &msg.channel,
                                &msg.chat_id,
                                turn_record_id,
                                &mut run,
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
                                let audit_input = usage::InputEstimate::request(&request, false);
                                let audit_timeout = self.opts.goal_audit_timeout;
                                let audit_outcome = tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => GoalAuditOutcome::Cancelled,
                                    _ = tokio::time::sleep(audit_timeout) => GoalAuditOutcome::TimedOut,
                                    result = provider.chat(request) => match result {
                                        Ok(outcome) => {
                                            turn_usage.add(audit_input.record(&self.session, provider.as_ref(), &outcome));
                                            match Self::parse_goal_audit_decision(&outcome.text) {
                                                Some(decision) => GoalAuditOutcome::Decision(decision),
                                                None => GoalAuditOutcome::Unparseable,
                                            }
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
                                    let can_continue = iter + 1 < iteration_limit;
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
                                        continuation_witness = None;
                                        latest_user_instruction = match self
                                            .absorb_goal_interjections(
                                                &msg,
                                                &mut intent_snapshot,
                                                &mut effective_user_content,
                                                &interjections,
                                                &mut run,
                                                &mut goal_progress,
                                                turn_record_id,
                                            ) {
                                            Ok(latest) => latest,
                                            Err(note) => {
                                                state.validated_media_markers.clear();
                                                final_text = Some(goal_append_stage_bodies(
                                                    &note,
                                                    &goal_progress.stage_bodies,
                                                ));
                                                break 'react;
                                            }
                                        };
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
                                let mut session_revalidation_unknown = false;
                                let session_record_ok = match turn_record_id {
                                    Some(expected) => match self
                                        .session
                                        .session_row_id(&msg.channel, &msg.chat_id)
                                    {
                                        Ok(Some(actual)) => actual == expected,
                                        Ok(None) => false,
                                        Err(error) => {
                                            // codex R10 #48：复核读取失败不再接受前态——
                                            // 标记目标状态未解决并阻塞阶段决策（仍交付既有
                                            // 回复，不丢弃），直到重验证恢复成功。
                                            tracing::warn!(
                                                "目标审计后复核会话记录失败（阻塞阶段决策）: {error}"
                                            );
                                            run.mark_goal_state_unresolved();
                                            session_revalidation_unknown = true;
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
                                if session_revalidation_unknown
                                    || route_changed
                                    || !self.goal_snapshot_verified_for_decision(
                                        &snapshot,
                                        &msg.channel,
                                        &msg.chat_id,
                                        turn_record_id,
                                        &mut run,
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
                                            goal_text_artifacts_verified(item, &self.layout, &run)
                                                && goal_evidence_grounded(
                                                    &snapshot.objective,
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
                                                    &snapshot.objective,
                                                ) || goal_text_has_unfinished_marker(
                                                    &decision.reason,
                                                    &snapshot.objective,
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
                                                let confirmation_block = self
                                                    .goal_confirmation_continuation_block(
                                                        &snapshot,
                                                        &msg.channel,
                                                        &msg.chat_id,
                                                    );
                                                let budget_ok = iter + 1 < goal_ceiling;
                                                let has_new = goal_progress.has_new_progress(
                                                    &decision,
                                                    &self.layout,
                                                    &run,
                                                );
                                                let repeated = goal_progress.is_repeated(&decision);
                                                let validation_failure = if let Some(reason) =
                                                    confirmation_block
                                                {
                                                    Some(reason)
                                                } else if let Some(reason) =
                                                    pending_receipts.as_deref()
                                                {
                                                    Some(reason)
                                                } else if repeated {
                                                    Some("下一步与证据和之前重复，停止自动推进")
                                                } else if decision.next_step.as_deref().is_some_and(
                                                    |next| run.next_step_already_completed(next),
                                                ) {
                                                    Some("审计提出的下一步已由本轮成功回执完成，拒绝重复执行同一副作用")
                                                } else if !has_new {
                                                    Some("审计未给出新的已验证进展，暂停自动推进")
                                                } else if !grounded {
                                                    Some("审计证据缺少本轮交付或工具回执中的可核对出处")
                                                } else if decision.remaining.is_empty() {
                                                    Some("审计输出缺少剩余事项（continue 必须给出 remaining），暂停自动推进")
                                                } else if goal_text_has_unfinished_marker(
                                                    &audit_candidate,
                                                    &snapshot.objective,
                                                ) || goal_text_has_unfinished_marker(
                                                    &decision.reason,
                                                    &snapshot.objective,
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
                                                            .append_conditioned_with_meta_model_and_stage_rows(
                                                                &msg.channel,
                                                                &msg.chat_id,
                                                                record_id,
                                                                &stage_msg,
                                                                // codex R10 #55：暂存即带 goal_stage 出处
                                                                // （message_meta source=internal /
                                                                // turn_kind=tool / summary_provenance=
                                                                // goal_stage，goal_stage_of 暂空），
                                                                // 聚合落库时再绑定聚合行 id；避免同步到
                                                                // 其它设备后被当成普通旧回复拒绝反向关联。
                                                                Some("goal_stage"),
                                                                model_meta.as_ref(),
                                                                &[],
                                                                false,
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
                                                // At the total ceiling, preserve the same validated handoff
                                                // for an explicit user continuation, without starting new work.
                                                if let Err(error) = goal_checkpoint::save(
                                                    &self.session.journal(),
                                                    &msg.channel,
                                                    &msg.chat_id,
                                                    &goal_progress,
                                                    &decision,
                                                    state.plan.as_deref(),
                                                ) {
                                                    tracing::warn!("阶段检查点未能保存: {error}");
                                                }
                                                if !budget_ok {
                                                    let reason = "已达到本次目标迭代上限，目标保留。请核对进度后再继续";
                                                    goal_progress.pause_reason =
                                                        Some(reason.to_string());
                                                    let note = compose_goal_pause_note(
                                                        &goal_progress,
                                                        Some(&decision),
                                                        reason,
                                                    );
                                                    final_text = Some(goal_append_stage_bodies(
                                                        &note,
                                                        &goal_progress.stage_bodies,
                                                    ));
                                                    break 'react;
                                                }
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
                                                    &run,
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
                                                            // codex R10 #48：读失败不得接受
                                                            // 前态继续推进；标记未解决并停止续跑。
                                                            tracing::warn!(
                                                                "阶段推进发送后复核会话记录失败（停止推进）: {error}"
                                                            );
                                                            run.mark_goal_state_unresolved();
                                                            false
                                                        }
                                                    },
                                                    None => false,
                                                };
                                                if route_after
                                                    || !record_after
                                                    || !self.goal_snapshot_verified_for_decision(
                                                        &snapshot,
                                                        &msg.channel,
                                                        &msg.chat_id,
                                                        turn_record_id,
                                                        &mut run,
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
                                                // A verified transition earns a full stage, never a reset of
                                                // receipts, repeated-call checks, cancellation or the total cap.
                                                iteration_limit = (iter + 1)
                                                    .saturating_add(self.opts.max_tool_iter)
                                                    .min(goal_ceiling);
                                                run.set_iteration_limit(iteration_limit);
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
                        && iter + 1 < iteration_limit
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
                    let can_continue = iter + 1 < iteration_limit;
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
                        continuation_witness = None;
                        latest_user_instruction = match self.absorb_goal_interjections(
                            &msg,
                            &mut intent_snapshot,
                            &mut effective_user_content,
                            &interjections,
                            &mut run,
                            &mut goal_progress,
                            turn_record_id,
                        ) {
                            Ok(latest) => latest,
                            Err(note) => {
                                state.validated_media_markers.clear();
                                final_text = Some(goal_append_stage_bodies(
                                    &note,
                                    &goal_progress.stage_bodies,
                                ));
                                break 'react;
                            }
                        };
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
                // codex R7 #32：批次元数据同步下沉到共享快照——future 被 drop 时，本批
                // 已成功完成调用（含后台启动身份）的元数据已经落槽，取消/部分批次出口
                // 照常登记，已启动的后台执行不因取消而从待办账本里消失。
                let metadata_sink: ToolMetadataSink = std::sync::Arc::new(std::sync::Mutex::new(
                    (0..outcome.tool_calls.len()).map(|_| None).collect(),
                ));
                run.clear_metadata_receipt_ids();
                let ask_goal = goal_pending_snapshot.as_ref().map(|goal| {
                    crate::agent_tools::ask_user::AskGoalScope {
                        objective: goal.objective.clone(),
                        created_at: goal.created_at,
                        generation: goal.generation,
                    }
                });
                let mut tool_exec = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        {
                            let snapshot = metadata_sink.lock().unwrap_or_else(|e| e.into_inner());
                            run.record_tool_metadata(&snapshot);
                        }
                        // codex R10 #53：取消时 ask_user 的 future 被丢弃——工具自身的
                        // Drop 守卫已把未获应答提问连同终态写入 durable 状态；这里按
                        // 当前目标代次恢复其 question 生命周期元数据并入账，确保取消后
                        // 的 pending 账本保留未解决问答（不因缺 metadata 而消失）。
                        let cancel_question_scope = goal_pending_snapshot
                            .as_ref()
                            .or(goal_snapshot_for_request.as_ref())
                            .cloned();
                        if let Some(goal_snapshot) = cancel_question_scope {
                            let unresolved =
                                crate::agent_tools::ask_user::unresolved_question_ids_for_goal(
                                    &self.session.journal(),
                                    &msg.channel,
                                    &msg.chat_id,
                                    &goal_snapshot.objective,
                                    goal_snapshot.created_at,
                                    goal_snapshot.generation,
                                );
                            if !unresolved.is_empty() {
                                let metadata: Vec<Option<Value>> = unresolved
                                    .into_iter()
                                    .map(|question_id| {
                                        Some(serde_json::json!({
                                            "pending_work": {
                                                "namespace": "question",
                                                "tool": "ask_user",
                                                "existing_only": false,
                                                "payload": {
                                                    "question_id": question_id,
                                                    "answered": false,
                                                    "status": "cancelled",
                                                },
                                            }
                                        }))
                                    })
                                    .collect();
                                run.record_tool_metadata(&metadata);
                            }
                        }
                        interrupted_chain = Some((iter_no, assistant_msg));
                        cancelled = true;
                        break 'react;
                    }
                    e = crate::agent_tools::TURN_PROVIDER.scope(
                        Some(turn_provider.clone()),
                        crate::agent_tools::TURN_SEARCH_DISABLED.scope(
                            search_disabled,
                            crate::agent_tools::ask_user::ASK_TURN_GOAL.scope(
                                ask_goal,
                                self.execute_tools_with_witness(
                                    &outcome,
                                    &msg,
                                    &mut state,
                                    &catalog,
                                    continuation_witness.as_ref(),
                                    Some(metadata_sink.clone()),
                                ),
                            ),
                        ),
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
                run.record_tool_batch(&outcome, &tool_exec.tool_result, &tool_exec.tool_metadata);
                // codex R7 #31：持久化只绑定轮开始时捕获的【原始】目标快照——
                // 目标在慢工具调用期间被替换时，本执行的账本既不挂到新目标上、
                // 也不清掉新目标自己的账本。
                if let Some(snapshot) = goal_pending_snapshot.as_ref() {
                    if self.goal_snapshot_still_valid(
                        snapshot,
                        &msg.channel,
                        &msg.chat_id,
                        turn_record_id,
                    ) {
                        self.persist_goal_pending_work(
                            snapshot,
                            &msg.channel,
                            &msg.chat_id,
                            turn_record_id,
                            &mut run,
                            ledger_goal_generation,
                        );
                    }
                }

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

        // codex R10 #53：取消路径收尾再补一次未决问答生命周期元数据——工具 future
        // 在 select 分支后（随循环退出）才被 drop，ask_user 的 Drop 守卫此刻已将
        // 取消收口的未获应答提问连同终态写入 durable 状态；按当前目标代次恢复入账，
        // 确保取消后的 pending 账本保留未解决问答。
        if cancelled {
            let cancel_question_scope = goal_pending_snapshot
                .as_ref()
                .or(goal_snapshot_for_request.as_ref())
                .cloned();
            if let Some(goal_snapshot) = cancel_question_scope {
                let unresolved = crate::agent_tools::ask_user::unresolved_question_ids_for_goal(
                    &self.session.journal(),
                    &msg.channel,
                    &msg.chat_id,
                    &goal_snapshot.objective,
                    goal_snapshot.created_at,
                    goal_snapshot.generation,
                );
                if !unresolved.is_empty() {
                    let metadata: Vec<Option<Value>> = unresolved
                        .into_iter()
                        .map(|question_id| {
                            Some(serde_json::json!({
                                "pending_work": {
                                    "namespace": "question",
                                    "tool": "ask_user",
                                    "existing_only": false,
                                    "payload": {
                                        "question_id": question_id,
                                        "answered": false,
                                        "status": "cancelled",
                                    },
                                }
                            }))
                        })
                        .collect();
                    run.record_tool_metadata(&metadata);
                }
            }
        }
        // turn 收尾：本 turn 的成功副作用回执归档进会话账本。成功 / 拒绝 / 取消都
        // 归档——副作用已真实发生，下一 turn 的完成闸门核对历史动作声明要用。
        self.ledger_extend(
            &msg.channel,
            &msg.chat_id,
            ledger_goal_generation,
            run.effect_receipt_ledger(),
        );
        // 持久化目标范围内的未完成后台执行身份；即使本 turn 以暂停/阻塞收尾，
        // 下一 turn（例如用户说“继续”）恢复后仍知道还有哪些执行未终结。
        // codex R7 #31：绑定当前目标快照——快照仍有效（目标未被中途替换）才持久化，
        // 绝不把旧执行的账本 adopt/erase 到替换后的新目标上（事务内再复核，R8 #31）。
        if let Some(snapshot) = goal_pending_snapshot.as_ref() {
            if self.goal_snapshot_still_valid(snapshot, &msg.channel, &msg.chat_id, turn_record_id)
            {
                self.persist_goal_pending_work(
                    snapshot,
                    &msg.channel,
                    &msg.chat_id,
                    turn_record_id,
                    &mut run,
                    ledger_goal_generation,
                );
            } else {
                tracing::info!(
                    "目标在轮内被替换（{}:{}），旧执行的待办账本不再持久化",
                    msg.channel,
                    msg.chat_id
                );
            }
        }

        if !cancelled && !deferred_takeover && final_text.is_none() && llm_error.is_none() {
            llm_error = Some(format!(
                "达到 ReAct 迭代上限 {}，任务未通过完成验证。",
                iteration_limit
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
                )
                .map(|mut meta| {
                    meta.usage = (turn_usage.calls > 0).then_some(turn_usage);
                    meta
                });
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
            let mut saved_reply = None;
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
                )
                .map(|mut meta| {
                    meta.usage = (turn_usage.calls > 0).then_some(turn_usage);
                    meta
                });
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
                            matches!(msg.source(), MessageSource::User | MessageSource::Workflow),
                        ),
                    None => Err(rclaw_store::StoreError::Other(
                        "缺少会话记录身份，最终回复不写入".to_string(),
                    )),
                };
                match appended {
                    Ok(id) => {
                        final_msg.id = id;
                        own_writes.record(id);
                        saved_reply = turn_record_id.map(|record| (record, id));
                        // 聚合交付与阶段行隐藏标记在同一事务提交完成。
                        goal_progress.stage_row_ids.clear();
                        // codex R8 #13：最终回复落库成功后补落「最终消息→交付文档」来源
                        // 关联（最终卡按最终消息 id 解析新代次；后台交付补录可能尚未
                        // 完成或只登记了工具调用消息 id）。放阻塞线程并等其结束，确保
                        // 最终消息出站前来源已落库；失败只告警不阻断交付。
                        let turn_base_for_docs = match rclaw_tools::access::current_turn_workspace()
                        {
                            rclaw_tools::access::TurnWorkspace::Project(cwd) => Some(cwd),
                            rclaw_tools::access::TurnWorkspace::Storage => {
                                Some(self.layout.base.clone())
                            }
                            rclaw_tools::access::TurnWorkspace::Unavailable(_) => None,
                        };
                        let session_bg = self.session.clone();
                        let layout_bg = self.layout.clone();
                        let channel_bg = msg.channel.clone();
                        let chat_bg = msg.chat_id.clone();
                        let text_bg = text.clone();
                        let bind_result = tokio::task::spawn_blocking(move || {
                            bind_final_message_document_origins(
                                &session_bg,
                                &layout_bg,
                                turn_base_for_docs,
                                &channel_bg,
                                &chat_bg,
                                turn_record_id,
                                &text_bg,
                                id,
                            );
                        })
                        .await;
                        if let Err(error) = bind_result {
                            tracing::warn!("最终回复文档来源补录任务未完成: {error}");
                        }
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
                            // codex R9 #19：同时捕获本轮已验证的生产者事实随载荷持久化
                            // （rel_path/sha256/chat_id）——重试侧的来源绑定只认与事实
                            // 匹配的投递，不再以「重算的项目 + 任意生产者证据」背书。
                            let producer_facts = {
                                let turn_base_for_facts =
                                    match rclaw_tools::access::current_turn_workspace() {
                                        rclaw_tools::access::TurnWorkspace::Project(cwd) => {
                                            Some(cwd)
                                        }
                                        rclaw_tools::access::TurnWorkspace::Storage => {
                                            Some(self.layout.base.clone())
                                        }
                                        rclaw_tools::access::TurnWorkspace::Unavailable(_) => None,
                                    };
                                let session_bg = self.session.clone();
                                let layout_bg = self.layout.clone();
                                let channel_bg = msg.channel.clone();
                                let chat_bg = msg.chat_id.clone();
                                let text_bg = text.clone();
                                let record_bg = turn_record_id;
                                // 事实捕获含文件锁与 checkpoint 查询（同步 IO）：放阻塞
                                // 线程，避免卡住跑 turn 的 async 线程（与上方来源绑定同型）。
                                tokio::task::spawn_blocking(move || {
                                    verified_document_producer_facts(
                                        &session_bg,
                                        &layout_bg,
                                        turn_base_for_facts,
                                        &channel_bg,
                                        &chat_bg,
                                        record_bg,
                                        &text_bg,
                                    )
                                })
                                .await
                                .unwrap_or_default()
                            };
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
                                Some(producer_facts),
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
                    && saved_reply.is_some()
                    // 审计通过后收尾仍会提交账本，不能清掉刚写入的失败标记。
                    && run.pending_goal_work().is_none()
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
                            goal_checkpoint::remove_stale(
                                &self.session.journal(),
                                &msg.channel,
                                &msg.chat_id,
                            );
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
                        persisted = saved_reply.is_some(),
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
                self.observe_result(
                    &msg,
                    &reply_text,
                    terminal_kind == TerminalKind::Supported && !disclosed_delivery,
                    saved_reply.or_else(|| turn_record_id.map(|record| (record, 0))),
                );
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
                self.observe_result(&msg, &body, false, turn_record_id.map(|record| (record, 0)));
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
        if persona.is_none() {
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
            // 评审可路由到另一模型。主消息和插队消息里的采集媒体都只供前台使用。
            for message in messages
                .iter_mut()
                .filter(|m| m.role == Role::User && m.id > 0)
            {
                for block in &mut message.content {
                    if let Some(marker) = capture_marker(block) {
                        *block = marker;
                    }
                }
            }
            self.reviews.post_turn(
                msg.with_attachment_refs(Vec::new()),
                messages,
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
        self.execute_tools_with_witness(outcome, msg, state, catalog, None, None)
            .await
    }

    async fn execute_tools_with_witness(
        &self,
        outcome: &rclaw_core::ChatOutcome,
        msg: &BusMessage,
        state: &mut TurnState,
        catalog: &SkillCatalog,
        continuation_witness: Option<&(GoalSnapshot, Option<u64>, Option<i64>)>,
        metadata_sink: Option<ToolMetadataSink>,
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
                    metadata_sink,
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
                metadata_sink: None,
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
