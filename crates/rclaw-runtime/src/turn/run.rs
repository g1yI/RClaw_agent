//! agent-run 内核：循环策略的唯一所有者。
//!
//! 主 turn 循环与子 Agent 循环共用同一套策略机器——工具循环熔断、效果回执验证、
//! 完成闸门（拒绝预算）、媒体认领闸门——此前以复制粘贴的形式分居两处且文案已漂移。
//! 内核把它们收编为 [`Run`] 的意图方法；两个循环只保留结构差异（插话、会话持久化、
//! 执行状态迁移、请求错峰），不再触碰策略内部状态。
//!
//! [`RunAdapter`] 是循环差异的接缝：目前唯一的钩子是完成闸门接受后的附加检查
//! （子 Agent 的团队任务闸门）；主 turn 无附加闸门，用默认实现。
//!
//! 注意：主循环的信号量（每 turn 一次、覆盖历史加载）与子循环的推理错峰（每请求一次）
//! 粒度不对称，强行收编进内核会造出接口与实现同宽的浅模块——保留为循环结构差异，
//! 不视为内核策略。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use rclaw_core::{ContentBlock, Message, ToolCall};
use rclaw_llm::{LlmError, LlmErrorClass};

use super::effect::{
    classify_tool_error, is_blocking_mailbox_wait, short_fingerprint, tool_call_fingerprint,
    tool_call_is_effectful, tool_effect_key, truncate_status_text,
};
use super::external_action::{
    cited_receipt_ids, claimed_external_actions, contains_generic_completion_claim,
    requested_external_actions, tool_receipt_matches_action, ExternalAction,
};
use super::media::{
    finalize_media_reply, is_media_control_line, media_channel_available,
    required_media_markers_for_claim, revalidated_pending_media_markers, strip_media_control_lines,
};

pub(crate) const REPEATED_TOOL_CALL_LIMIT: u32 = 3;
pub(crate) const MAX_COMPLETION_GATE_REJECTIONS: u32 = 2;

/// 运行时披露块的固定首行（见 [`AgentStatus::render_unresolved_error_disclosure`]）。
/// spill 预览据此识别并保留披露块（codex 第 7 轮 P1）。
///
/// 账本里只有「未确认完成/未成功」的工具调用（中间态查询已由技能侧 exit 0 表达，
/// 不会进入账本）；文案不再把全部条目称为「未解决的工具错误」。旧版标题不保留
/// 别名——用户确认这是新程序、没有旧数据（2026-11-06）。
pub(crate) const RUNTIME_DISCLOSURE_HEADER: &str =
    "⚠️ 尚未确认完成的工具调用（运行时记录，请核对；核实前不要描述为已完成）：";

/// 披露条目里的工具名净化：工具名来自模型侧 ToolCall（兼容接口只校验非空，未知
/// 工具失败也会进入账本），原样输出可注入换行把媒体控制行（`[:weixin-media …]`）
/// 夹带进交付文本。只保留安全字符集（不含 `:`，杜绝 `[:media` 序列），其余折叠为
/// `_`（codex 第 9 轮 P1）。
fn sanitize_disclosure_tool_name(tool: &str) -> String {
    tool.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// 披露条目里的回执号形态：去掉 `r` 前缀（`r0-1-027e4bd5` → `0-1-027e4bd5`）。
///
/// 披露块会随交付正文进入父代理的工具结果与下一 turn 的会话历史，而
/// [`super::external_action::cited_receipt_ids`] 按 `r<迭代>-<序>-<8 位指纹>` 扫描整段
/// 回复：原样渲染时，模型复述它（「memory 保存被拦截（回执 r0-1-…）」）会被当成
/// 「回执引用」，把完成门的回执匹配收窄到一个永远对不上的外部 / 过期回执号，误拒
/// 本 turn 真实完成的动作。失败回执不为任何声明背书，去前缀不损失可追溯性（指纹
/// 段仍可在日志中检索）。
fn disclosure_receipt_label(id: &str) -> &str {
    id.strip_prefix('r').unwrap_or(id)
}

#[derive(Debug, Clone)]
struct StatusError {
    category: &'static str,
    message: String,
}

#[derive(Debug, Clone)]
struct ToolFingerprintState {
    tool: String,
    effectful: bool,
    count: u32,
    short_id: String,
}

/// 完整产物 token 边界匹配：按宿主大小写规则（Windows 不区分大小写、其它平台精确）
/// 与 Unicode 感知边界比较，拒绝 `a.md` 命中 `data.md`/`旧a.md`，也拒绝跨目录后缀。
pub(crate) fn artifact_token_mentioned(haystack: &str, token: &str) -> bool {
    let token = token.trim();
    if token.is_empty() {
        return false;
    }
    #[cfg(windows)]
    let (haystack, token) = (
        haystack.to_lowercase().replace('\\', "/"),
        token.to_lowercase().replace('\\', "/"),
    );
    #[cfg(not(windows))]
    let token = token.to_string();
    let boundary = |ch: char| !(ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '\\'));
    let haystack = haystack.as_str();
    let token = token.as_str();
    let mut from = 0usize;
    while let Some(pos) = haystack[from..].find(token) {
        let abs = from + pos;
        let before = haystack[..abs].chars().next_back();
        let after = haystack[abs + token.len()..].chars().next();
        if before.map_or(true, boundary) && after.map_or(true, boundary) {
            return true;
        }
        let step = haystack[abs + token.len()..]
            .chars()
            .next()
            .map(|ch| ch.len_utf8())
            .unwrap_or(1);
        from = abs + token.len() + step;
        if from >= haystack.len() {
            break;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub(crate) struct ToolReceipt {
    pub(crate) id: String,
    pub(crate) tool: String,
    pub(crate) input: String,
    pub(crate) succeeded: bool,
    pub(crate) effectful: bool,
    pub(crate) error_category: Option<&'static str>,
    pub(crate) summary: String,
    /// 结构化判定：该回执表示仍有后台任务/等待中动作（不是靠文本子串猜）。
    pub(crate) pending_work: bool,
}

/// 跨 turn 账本条目：成功副作用回执 + 归档时按【完整输入】判定的动作类别集合。
///
/// 类别必须在入账时冻结：账本里的 input 是缩减后的（防内存膨胀），截断可能丢掉
/// `--dry-run` 这类安全限定词或动作本身，用缩减值重新判定会改变回执能证明什么
/// （codex r3：`git commit … --dry-run && mkdir` 截断后被误当成提交凭据）。
#[derive(Debug, Clone)]
pub(crate) struct ArchivedEffect {
    pub(crate) receipt: ToolReceipt,
    pub(crate) actions: HashSet<ExternalAction>,
}

#[derive(Debug, Clone)]
pub(crate) struct CompletionGateReport {
    pub(crate) result_ok: bool,
    pub(crate) process_ok: bool,
    pub(crate) quality_ok: bool,
    pub(crate) receipt_ids: Vec<String>,
    pub(crate) reasons: Vec<String>,
}

impl CompletionGateReport {
    pub(crate) fn accepted(&self) -> bool {
        self.result_ok && self.process_ok && self.quality_ok
    }

    pub(crate) fn reason_text(&self) -> String {
        self.reasons.join(" ")
    }
}

#[derive(Debug, Clone)]
pub(crate) enum LoopDecision {
    Continue,
    Trip {
        fingerprints: Vec<String>,
        hard_stop: bool,
    },
}

/// 从文本粗提取「名字.后缀」形文件名 token（小写化，ASCII 范围）。
///
/// 跨 turn 对账的守卫信号：目标文本点名了文件（「写入 new.csv」「Append another
/// row to report.md」）时，本 turn 很可能被要求对该文件做新动作，历史回执不得
/// 代为作证。后缀要求纯字母且 ≤10 字符（「report.markdown」也要命中，codex r5；
/// 纯数字后缀是版本号「v2.8.12」不是文件名），尾部句点剥掉（「report.md.」，r5）。
/// URL 先整段摘除——主机名（example.com）不是文件点名，否则「总结发到 example.com
/// 的部署」会误禁历史对账（codex r6）。已知边界：纯中文文件名（无 ASCII「名字.
/// 后缀」形态）提取不到——守卫 fail-open（codex r4 #3），此时退化为类别级对账。
pub(super) fn filename_tokens(text: &str) -> Vec<String> {
    fn push_if_filename(tokens: &mut Vec<String>, token: &str) {
        let trimmed = token.trim_matches('-').trim_end_matches('.');
        if let Some((name, ext)) = trimmed.rsplit_once('.') {
            let ext_len = ext.len();
            // dotfile（.env/.gitignore）：点前名字为空也算文件点名（codex r20）。
            let is_dotfile = name.is_empty() && trimmed.len() > 1;
            if (!name.is_empty() || is_dotfile)
                && (1..=10).contains(&ext_len)
                && ext.chars().all(|c| c.is_ascii_alphabetic())
            {
                tokens.push(trimmed.to_string());
            }
        }
    }
    /// 摘掉 http(s):// 起、到空白 / 引号 / 括号 / 非 ASCII 为止的 URL 跨度。
    fn strip_urls(lower: &str) -> String {
        fn url_start(rest: &str) -> Option<usize> {
            match (rest.find("http://"), rest.find("https://")) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        }
        let mut out = String::with_capacity(lower.len());
        let mut rest = lower;
        while let Some(start) = url_start(rest) {
            out.push_str(&rest[..start]);
            let after = &rest[start..];
            let end = after
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '(' | ')' | '<' | '>' | '"' | '\'')
                        || !c.is_ascii()
                })
                .unwrap_or(after.len());
            rest = &after[end..];
        }
        out.push_str(rest);
        out
    }
    let stripped = strip_urls(&text.to_ascii_lowercase());
    let mut tokens = Vec::new();
    let mut current = String::new();
    for c in stripped.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
            current.push(c);
        } else {
            push_if_filename(&mut tokens, &current);
            current.clear();
        }
    }
    push_if_filename(&mut tokens, &current);
    tokens
}

/// 仅存在于当前 turn 内、每次推理前重新渲染的 Harness 状态。
///
/// 它不写入 canonical session；上下文压缩与后续会话都不会把旧状态栏当成用户消息。
/// 内核私有：循环只能经 [`Run`] 的意图方法读写。
#[derive(Debug, Clone)]
struct AgentStatus {
    /// 完整目标原文（含 turn 中插队补充）。目标要求的动作判定以此为源——截断版会
    /// 漏掉靠后的动作请求（codex r2：600 字符外的「写入 new.csv」逃过守卫）。
    goal_source: String,
    /// 状态栏渲染用的截断目标。
    goal: String,
    /// 目标点名要求的外部动作（随 [`Self::extend_goal`] 重算）。
    requested_actions: HashSet<ExternalAction>,
    effect_base: PathBuf,
    iteration: usize,
    max_iterations: usize,
    total_tool_calls: u32,
    fingerprints: HashMap<String, ToolFingerprintState>,
    receipts: Vec<ToolReceipt>,
    /// 上一批 turn 末尾归档的成功副作用回执（见 [`Run::seed_effect_receipts`]）。
    seeded_receipts: Vec<ArchivedEffect>,
    unresolved_effect_errors: HashMap<String, ToolReceipt>,
    /// 结构化待办：后台任务 run_id / 等待确认动作 -> 说明（由工具 JSON 状态维护）。
    pending_work: std::collections::BTreeMap<String, String>,
    /// 后台子 Agent 的未解决失败（与等待中任务分开保存；恢复/显式处置前持续阻塞）。
    unresolved_execution_failures: std::collections::BTreeMap<String, String>,
    last_error: Option<StatusError>,
    circuit_trips: u32,
    completion_rejections: u32,
    last_gate: Option<CompletionGateReport>,
    active_manifest_tools: Vec<String>,
}

/// 终态状态名（结构化工具 / 子任务执行返回）。
fn pending_status_is_terminal(status: &str) -> bool {
    matches!(
        status,
        "answered"
            | "already_answered"
            | "timeout"
            | "expired"
            | "unavailable"
            | "ok"
            | "error"
            | "failed"
            | "completed"
            | "complete"
            | "done"
            | "success"
            | "succeeded"
            | "cancelled"
            | "canceled"
            | "unknown"
            | "no_slot"
            | "resolved"
            | "approved"
            | "rejected"
            | "exited"
            | "terminated_by_signal"
            | "unknown_untracked"
    ) || (!status.is_empty() && status.chars().all(|c| c.is_ascii_digit()))
}

/// 仍在进行/等待的显式状态名。
fn pending_status_is_waiting(status: &str) -> bool {
    matches!(
        status,
        "backgrounded"
            | "pending"
            | "awaiting"
            | "awaiting_escalation"
            | "awaiting_user"
            | "running"
            | "waiting"
            | "in_progress"
            | "pending_user"
            | "submitted"
            | "queued"
            | "escalated"
            | "needs_input"
            | "started"
    )
}

/// 安全的待办摘要：只保留工具名、白名单状态与清洗后的标识符；标识符内部
/// 保留完整 Unicode 身份（见 pending key），展示层仅清洗控制/分隔字符。
fn safe_pending_summary(tool: &str, status: Option<&str>, id: Option<&str>) -> String {
    let status = status
        .map(str::trim)
        .filter(|value| {
            !value.is_empty()
                && value.chars().count() <= 32
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        })
        .unwrap_or("pending");
    let display_id = id.map(|raw| {
        let mut out = String::new();
        for ch in raw.trim().chars() {
            if out.chars().count() >= 80 {
                break;
            }
            if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':') {
                out.push(ch);
            } else if ch.is_whitespace() {
                out.push('_');
            } else {
                out.push('?');
            }
        }
        if out.is_empty() {
            "pending".to_string()
        } else {
            out
        }
    });
    match display_id {
        Some(id) => format!("{tool}: {status} ({id})"),
        None => format!("{tool}: {status}"),
    }
}

fn record_string_field(
    record: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<String> {
    for key in keys {
        if let Some(value) = record.get(*key) {
            if let Some(text) = value.as_str() {
                if !text.trim().is_empty() {
                    return Some(text.trim().to_string());
                }
            } else if let Some(number) = value.as_i64() {
                return Some(number.to_string());
            }
        }
    }
    None
}

/// 结构化待办工具白名单 + 内部命名空间：只有明确返回任务/提问状态协议的工具
/// 输出才允许写 pending 账本；普通文件/网页/搜索输出中的 JSON 一律不解析。
fn pending_tool_namespace(tool: &str) -> Option<&'static str> {
    match tool {
        "shell" | "shell_poll" => Some("shell"),
        "ask_user" => Some("question"),
        "Agent" | "Task" | "AgentStatus" | "AgentWait" | "AgentCancel" | "AgentResume" => {
            Some("agent")
        }
        "CreateWorkflow"
        | "WorkflowRun"
        | "AmendWorkflow"
        | "ResumeWorkflowRun"
        | "CancelWorkflowRun"
        | "GetWorkflowRun"
        | "ListWorkflowRuns"
        | "escalate"
        | "ResolveWorkflowQuestion" => Some("workflow"),
        _ => None,
    }
}

fn pending_raw_id(
    record: &serde_json::Map<String, serde_json::Value>,
    execution: Option<&serde_json::Map<String, serde_json::Value>>,
    namespace: &str,
) -> Option<String> {
    let keys: &[&str] = if namespace == "question" {
        &["question_id", "id"]
    } else if namespace == "workflow" {
        &["run_id", "question_id", "task_id", "job_id", "id"]
    } else {
        &["run_id", "task_id", "job_id", "agentId", "agent_id", "id"]
    };
    let raw = record_string_field(record, keys)
        .or_else(|| execution.and_then(|value| record_string_field(value, keys)))?;
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().count() > 256 || raw.chars().any(|ch| ch.is_control()) {
        return None;
    }
    Some(raw.to_string())
}

/// 处理一条结构化状态记录（单个 execution 对象 / executions[] 数组元素 /
/// 工具协议载荷）：终态只清除它自己的命名空间+ID，未终态只维护它自己的条目；
/// 内部 key 保留完整 Unicode 执行身份，绝不让两个中文名塌缩成同一个 pending。
fn pending_key_for(namespace: &str, raw_id: Option<&str>) -> String {
    raw_id
        .map(|id| format!("{namespace}:{id}"))
        .unwrap_or_else(|| format!("{namespace}:pending"))
}

fn execution_status_is_failure(status: &str) -> bool {
    matches!(
        status,
        "failed" | "error" | "terminated_by_signal" | "crashed" | "aborted" | "timed_out"
    )
}

/// 处理一条结构化状态记录（单个 execution 对象 / executions[] 数组元素 /
/// 工具协议载荷）：终态只清除它自己的命名空间+ID，未终态只维护它自己的条目；
/// 内部 key 保留完整 Unicode 执行身份，绝不让两个中文名塌缩成同一个 pending。
/// `existing_only` 用于列表型查询（AgentStatus 无 id）：只对账本轮已登记的执行，
/// 绝不把同会话里其它旧任务的执行导入 pending 账本。
fn apply_pending_work_record(
    pending: &mut std::collections::BTreeMap<String, String>,
    failures: &mut std::collections::BTreeMap<String, String>,
    tool: &str,
    namespace: &str,
    record: &serde_json::Map<String, serde_json::Value>,
    existing_only: bool,
) -> bool {
    let execution = record
        .get("execution")
        .and_then(serde_json::Value::as_object);
    let status = record
        .get("status")
        .and_then(serde_json::Value::as_str)
        .or_else(|| record.get("state").and_then(serde_json::Value::as_str))
        .or_else(|| {
            execution
                .and_then(|value| value.get("state"))
                .and_then(serde_json::Value::as_str)
        })
        .map(|value| value.trim().to_ascii_lowercase());
    let raw_id = pending_raw_id(record, execution, namespace);
    let key = pending_key_for(namespace, raw_id.as_deref());
    if existing_only && !pending.contains_key(&key) && !failures.contains_key(&key) {
        return false;
    }
    let mut changed = false;
    if namespace == "agent" {
        // AgentCancel 对已终态执行同样返回原快照（state=failed）：这是调用方的
        // 显式处置，清掉等待与失败标记而不是再次登记失败。
        if tool == "AgentCancel" {
            if pending.remove(&key).is_some() {
                changed = true;
            }
            if failures.remove(&key).is_some() {
                changed = true;
            }
            return changed;
        }
        if status.as_deref().is_some_and(execution_status_is_failure) {
            if pending.remove(&key).is_some() {
                changed = true;
            }
            let summary = safe_pending_summary(tool, status.as_deref(), raw_id.as_deref());
            if failures.get(&key) != Some(&summary) {
                failures.insert(key, summary);
                changed = true;
            }
            return changed;
        }
        // 恢复运行 / 成功终态 / 显式取消都清掉该执行的未解决失败标记。
        if status.as_deref().is_some_and(|status| {
            pending_status_is_waiting(status) || pending_status_is_terminal(status)
        }) && failures.remove(&key).is_some()
        {
            changed = true;
        }
    }
    let answered = record.get("answered").and_then(serde_json::Value::as_bool);
    let mut terminal = status.as_deref().is_some_and(pending_status_is_terminal);
    let mut waiting = status.as_deref().is_some_and(pending_status_is_waiting)
        || record
            .get("backgrounded")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    if namespace == "question" {
        // 提问的“超时/取消”只是执行终态，不是用户已作答： unanswered 必须继续
        // 作为未解决决策阻塞自动推进，直到 answered=true 或后续显式替代。
        if answered == Some(false) {
            terminal = false;
            waiting = true;
        } else if answered == Some(true) {
            terminal = true;
            waiting = false;
        }
    }
    if waiting && terminal {
        terminal = false;
    }
    if terminal && pending.remove(&key).is_some() {
        changed = true;
    }
    if waiting {
        let summary = safe_pending_summary(tool, status.as_deref(), raw_id.as_deref());
        if pending.get(&key) != Some(&summary) {
            pending.insert(key, summary);
            changed = true;
        }
    }
    changed
}

fn pending_header_fields(content: &str) -> (Option<String>, Option<String>) {
    let mut status_line = None;
    let mut job_id = None;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line == "[output]" || line.starts_with("[output") {
            break;
        }
        // 只信头部每个受信任字段的第一次出现：命令/路径正文即使被错误地
        // 带入换行，也不能用后续伪造的 status/job_id 覆盖真实启动状态。
        if status_line.is_none() {
            if let Some(value) = line.strip_prefix("status:") {
                status_line = Some(value.trim().to_ascii_lowercase());
                continue;
            }
        }
        if job_id.is_none() {
            if let Some(value) = line.strip_prefix("job_id:") {
                job_id = Some(value.trim().to_string());
            }
        }
    }
    (status_line, job_id)
}

/// 只取文本开头第一个完整 JSON 对象（工具渲染可能在 JSON 后追加媒体控制行/披露块；
/// 仍必须是从第一个字节开始的合法对象，不扫描进程输出）。
fn parse_leading_json_object(content: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let trimmed = content.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Some(map);
    }
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escape = false;
    for (index, ch) in trimmed.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let end = index + ch.len_utf8();
                    return serde_json::from_str::<serde_json::Value>(&trimmed[..end])
                        .ok()
                        .and_then(|value| value.as_object().cloned());
                }
            }
            _ => {}
        }
    }
    None
}

fn apply_pending_work_payload(
    pending: &mut std::collections::BTreeMap<String, String>,
    failures: &mut std::collections::BTreeMap<String, String>,
    tool: &str,
    namespace: &str,
    map: &serde_json::Map<String, serde_json::Value>,
    existing_only: bool,
) -> bool {
    if namespace == "shell" {
        if map
            .get("job_id")
            .and_then(serde_json::Value::as_str)
            .is_none()
        {
            return false;
        }
        return apply_pending_work_record(pending, failures, tool, namespace, map, false);
    }
    if namespace == "question" {
        if map
            .get("answered")
            .and_then(serde_json::Value::as_bool)
            .is_none()
            && map
                .get("question_id")
                .and_then(serde_json::Value::as_str)
                .is_none()
        {
            return false;
        }
        return apply_pending_work_record(pending, failures, tool, namespace, map, false);
    }
    if namespace == "agent" {
        if let Some(executions) = map.get("executions").and_then(serde_json::Value::as_array) {
            let mut any = false;
            let mut changed = false;
            for item in executions {
                if let Some(record) = item.as_object() {
                    if record.get("agent_id").is_none() && record.get("state").is_none() {
                        continue;
                    }
                    any = true;
                    // 列表型输出永不为账本新增条目：只对账本轮已登记的执行。
                    changed |=
                        apply_pending_work_record(pending, failures, tool, namespace, record, true);
                }
            }
            return any && changed;
        }
        if let Some(execution) = map.get("execution").and_then(serde_json::Value::as_object) {
            return apply_pending_work_record(
                pending,
                failures,
                tool,
                namespace,
                execution,
                existing_only,
            );
        }
        if map
            .get("status")
            .and_then(serde_json::Value::as_str)
            .is_none()
            && map
                .get("state")
                .and_then(serde_json::Value::as_str)
                .is_none()
        {
            return false;
        }
        return apply_pending_work_record(pending, failures, tool, namespace, map, existing_only);
    }
    let has_status = map
        .get("status")
        .and_then(serde_json::Value::as_str)
        .is_some()
        || map
            .get("state")
            .and_then(serde_json::Value::as_str)
            .is_some()
        || map
            .get("execution")
            .and_then(serde_json::Value::as_object)
            .is_some();
    let has_id = map.get("run_id").is_some()
        || map.get("question_id").is_some()
        || map.get("id").is_some()
        || map
            .get("status")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|status| status == "resolved");
    if !has_status || !has_id {
        return false;
    }
    if let Some(execution) = map.get("execution").and_then(serde_json::Value::as_object) {
        return apply_pending_work_record(pending, failures, tool, namespace, execution, false);
    }
    apply_pending_work_record(pending, failures, tool, namespace, map, false)
}

/// 从工具调用与其结果维护待办：只认显式工具协议与已知 JSON schema。
/// shell 只解析受信任头部（[output] 之前）并核对本轮请求的 job_id，绝不解析
/// 进程输出；JSON 结果取开头完整对象（容忍其后追加的媒体标记/披露块）。
fn update_pending_work_from_call(
    pending: &mut std::collections::BTreeMap<String, String>,
    failures: &mut std::collections::BTreeMap<String, String>,
    call: &ToolCall,
    content: &str,
) -> bool {
    let Some(namespace) = pending_tool_namespace(&call.name) else {
        return false;
    };
    let input = serde_json::from_str::<serde_json::Value>(&call.input).ok();
    if namespace == "shell" {
        let expected_job_id = match call.name.as_str() {
            "shell" => {
                let background = input
                    .as_ref()
                    .and_then(|value| value.get("background"))
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if !background {
                    // 前台 shell 的 stdout/stderr 是进程输出，不能改写待办状态。
                    return false;
                }
                None
            }
            "shell_poll" => {
                let Some(job_id) = input
                    .as_ref()
                    .and_then(|value| value.get("job_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    return false;
                };
                Some(job_id.to_string())
            }
            _ => return false,
        };
        let trimmed = content.trim();
        if trimmed.starts_with('{') {
            let Some(map) = parse_leading_json_object(trimmed) else {
                return false;
            };
            if let Some(expected) = expected_job_id.as_deref() {
                if map.get("job_id").and_then(serde_json::Value::as_str) != Some(expected) {
                    return false;
                }
            }
            return apply_pending_work_payload(
                pending, failures, &call.name, namespace, &map, false,
            );
        }
        let (status, job_id) = pending_header_fields(trimmed);
        let (Some(status), Some(job_id)) = (status, job_id) else {
            return false;
        };
        if job_id.is_empty()
            || job_id.chars().count() > 256
            || job_id.chars().any(|ch| ch.is_control())
        {
            return false;
        }
        if let Some(expected) = expected_job_id.as_deref() {
            if job_id != expected {
                return false;
            }
        }
        let record = serde_json::json!({ "status": status, "job_id": job_id });
        if let Some(map) = record.as_object() {
            return apply_pending_work_payload(
                pending, failures, &call.name, namespace, map, false,
            );
        }
        return false;
    }
    let trimmed = content.trim();
    let Some(map) = parse_leading_json_object(trimmed) else {
        return false;
    };
    let existing_only = call.name == "AgentStatus"
        && map
            .get("executions")
            .and_then(serde_json::Value::as_array)
            .is_some();
    apply_pending_work_payload(
        pending,
        failures,
        &call.name,
        namespace,
        &map,
        existing_only,
    )
}

impl AgentStatus {
    fn new_with_base(goal: &str, max_iterations: usize, effect_base: &Path) -> Self {
        AgentStatus {
            goal_source: goal.to_string(),
            goal: truncate_status_text(goal, 600),
            requested_actions: requested_external_actions(goal),
            effect_base: effect_base.to_path_buf(),
            iteration: 0,
            max_iterations,
            total_tool_calls: 0,
            fingerprints: HashMap::new(),
            receipts: Vec::new(),
            seeded_receipts: Vec::new(),
            unresolved_effect_errors: HashMap::new(),
            pending_work: std::collections::BTreeMap::new(),
            unresolved_execution_failures: std::collections::BTreeMap::new(),
            last_error: None,
            circuit_trips: 0,
            completion_rejections: 0,
            last_gate: None,
            active_manifest_tools: Vec::new(),
        }
    }

    fn set_active_manifest_tools<'a>(&mut self, tools: impl IntoIterator<Item = &'a String>) {
        self.active_manifest_tools = tools.into_iter().cloned().collect();
        self.active_manifest_tools.sort();
    }

    fn begin_iteration(&mut self, iteration: usize) {
        self.iteration = iteration;
    }

    /// 并入 turn 中到达的用户补充（插队消息），目标要求的动作集合随之重算——
    /// 否则补充里点名的动作（「写入 new.csv」）逃过完成闸门的目标约束（codex r2）。
    fn extend_goal(&mut self, extras: &[String]) {
        for extra in extras {
            self.goal_source.push('\n');
            self.goal_source.push_str(extra);
        }
        self.requested_actions = requested_external_actions(&self.goal_source);
        self.goal = truncate_status_text(&self.goal_source, 600);
    }

    fn record_llm_error(&mut self, error: &LlmError) {
        let category = match error.class() {
            LlmErrorClass::Retryable => "retryable",
            LlmErrorClass::NonRetryable => "non_retryable",
            LlmErrorClass::Protocol => "protocol",
        };
        self.last_error = Some(StatusError {
            category,
            message: truncate_status_text(&error.to_string(), 320),
        });
    }

    fn record_tool_calls(&mut self, calls: &[ToolCall]) -> LoopDecision {
        self.total_tool_calls = self
            .total_tool_calls
            .saturating_add(calls.len().min(u32::MAX as usize) as u32);
        let mut tripped = Vec::new();
        let mut hard_stop = false;
        for call in calls {
            if is_blocking_mailbox_wait(call) {
                continue;
            }
            let key = tool_call_fingerprint(call);
            let short_id = short_fingerprint(&key);
            let state = self
                .fingerprints
                .entry(key)
                .or_insert_with(|| ToolFingerprintState {
                    tool: call.name.clone(),
                    effectful: tool_call_is_effectful(call),
                    count: 0,
                    short_id,
                });
            state.count = state.count.saturating_add(1);
            if state.count >= REPEATED_TOOL_CALL_LIMIT {
                tripped.push(format!("{}:{}", state.tool, state.short_id));
                hard_stop |= state.count > REPEATED_TOOL_CALL_LIMIT;
            }
        }
        if tripped.is_empty() {
            LoopDecision::Continue
        } else {
            self.circuit_trips = self.circuit_trips.saturating_add(1);
            self.last_error = Some(StatusError {
                category: "loop_repetition",
                message: format!(
                    "重复工具调用达到阈值 {}：{}",
                    REPEATED_TOOL_CALL_LIMIT,
                    tripped.join(", ")
                ),
            });
            LoopDecision::Trip {
                fingerprints: tripped,
                hard_stop,
            }
        }
    }

    fn record_tool_results(&mut self, outcome: &rclaw_core::ChatOutcome, message: &Message) {
        let blocks = message.content.iter().filter_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => Some((content.as_str(), *is_error)),
            _ => None,
        });
        for (index, (call, (content, is_error))) in
            outcome.tool_calls.iter().zip(blocks).enumerate()
        {
            let effectful = tool_call_is_effectful(call);
            let pending_work = update_pending_work_from_call(
                &mut self.pending_work,
                &mut self.unresolved_execution_failures,
                call,
                content,
            );
            let receipt = ToolReceipt {
                id: format!(
                    "r{}-{}-{}",
                    self.iteration,
                    index + 1,
                    short_fingerprint(&tool_call_fingerprint(call))
                ),
                tool: call.name.clone(),
                input: call.input.clone(),
                succeeded: !is_error,
                effectful,
                error_category: is_error.then(|| classify_tool_error(content)),
                summary: truncate_status_text(content, 240),
                pending_work,
            };
            if receipt.succeeded {
                if effectful {
                    let effect_key = tool_effect_key(call, &self.effect_base);
                    self.unresolved_effect_errors.remove(&effect_key);
                    // A successful state change can make an earlier identical read/check
                    // meaningful again (for example: edit report -> rerun audit extract).
                    // Preserve all effectful fingerprints so alternating writes/actions
                    // cannot evade the repetition circuit, but forget read/check calls
                    // that observed the previous state.
                    self.fingerprints.retain(|_, state| state.effectful);
                    self.circuit_trips = 0;
                    if self
                        .last_error
                        .as_ref()
                        .is_some_and(|error| error.category == "loop_repetition")
                    {
                        self.last_error = None;
                    }
                }
            } else {
                if effectful {
                    let effect_key = tool_effect_key(call, &self.effect_base);
                    self.unresolved_effect_errors
                        .insert(effect_key, receipt.clone());
                }
                self.last_error = Some(StatusError {
                    category: receipt.error_category.unwrap_or("tool_execution"),
                    message: receipt.summary.clone(),
                });
            }
            self.receipts.push(receipt);
        }
    }

    fn evaluate_completion(&mut self, text: &str) -> CompletionGateReport {
        self.evaluate_completion_impl(text, None, false, true)
    }

    fn reject_completion(&mut self, reason: String) -> CompletionGateReport {
        let report = CompletionGateReport {
            result_ok: false,
            process_ok: true,
            quality_ok: true,
            receipt_ids: Vec::new(),
            reasons: vec![reason],
        };
        self.completion_rejections = self.completion_rejections.saturating_add(1);
        self.last_error = Some(StatusError {
            category: "completion_verification",
            message: truncate_status_text(&report.reasons.join(" "), 420),
        });
        self.last_gate = Some(report.clone());
        report
    }

    fn evaluate_completion_impl(
        &mut self,
        final_text: &str,
        reasoning: Option<&str>,
        unresolved_auto_disclosed: bool,
        quality_requires_nonempty_body: bool,
    ) -> CompletionGateReport {
        let verification_text = match reasoning.filter(|value| !value.trim().is_empty()) {
            Some(reasoning) => format!("{final_text}\n{reasoning}"),
            None => final_text.to_string(),
        };
        // 方案 A：声明只认【交付文本】。reasoning 不作为正式回复出站，其中的历史
        // 复述（错误复盘轮引用「CSV 已写入」「异常记录已更新」）不构成对用户的
        // 声明——真机实测误拒正是被思考文本引爆的。质量检查（内部帧泄漏）仍看
        // reasoning：它会以 💭 过程视图流到桌面端。
        let explicitly_claimed_actions = claimed_external_actions(final_text);
        let generic_completion_claimed = contains_generic_completion_claim(final_text);
        let requested_actions = self.requested_actions.clone();
        let goal_names_file = !filename_tokens(&self.goal_source).is_empty();
        let mut claimed_actions = explicitly_claimed_actions;
        if generic_completion_claimed {
            claimed_actions.extend(requested_actions.iter().copied());
        }
        let claims_external_completion = !claimed_actions.is_empty();
        // 结构化 Evidence 试点（write/edit 先行）：回复中显式引用回执号 =
        // ReportedFact——按 id 精确绑定到真实回执，不经关键词类别猜测。引用只
        // 加宽「回执匹配」通道（见下方过滤器与目标文件守卫的豁免口），不放宽
        // requested 守卫、也不产生新的声明；长期方向是 Evidence 协议替代整个
        // 关键词匹配器（codex 设计评审 Fix6/7）。
        let cited_ids = cited_receipt_ids(final_text);
        let mut successful_effects = HashSet::new();
        let mut unverified_actions = Vec::new();
        for action in &claimed_actions {
            let matching = self
                .receipts
                .iter()
                .filter(|receipt| {
                    // 引用通道不放宽类别核对：write 回执不得为 已部署 类声明背书
                    // （codex r30）。回复中出现回执号引用时，只有被引用的回执参与
                    // 对账——伪造/张冠李戴的引用号不通宽匹配（codex r36，与归档
                    // 回退的引用契约一致）。
                    receipt.succeeded
                        && receipt.effectful
                        && tool_receipt_matches_action(receipt, *action)
                        && (cited_ids.is_empty()
                            || cited_ids.iter().any(|cited| cited == &receipt.id))
                })
                .map(|receipt| receipt.id.clone())
                .collect::<Vec<_>>();
            if matching.is_empty() {
                // 本 turn 目标点名要求的动作不得回退：历史回执不能替新活买单（上一 turn
                // 写过 report.md 不证明这一 turn「new.csv 已写入」）。
                if requested_actions.contains(action) {
                    unverified_actions.push(action.label());
                    continue;
                }
                // 目标点名了任何文件时也不回退：点名对象 ⇒ 本 turn 很可能被要求对它
                // 做新动作（写 / 改 / 追加），声明必须由本 turn 回执证明——目标措辞
                // 千变万化，requested 关键词判定有漏网，点名文件是更硬的信号
                // （codex r3/r4：「Write a report to new.csv」「Append another row
                // to report.md」都无需走历史账本）。纯讨论型目标（真机误拒现场
                // 「请将你遇到的错误信息详细发给我」）不含文件名，回退照常生效。
                if goal_names_file {
                    // 目标点名文件时账本回退整体关闭（codex r32：引用豁免可被
                    // 「参考 report.md，回执 old-id」式措辞绕过——path 出现在回复
                    // 任何位置都算命中，故引用通道不豁免本守卫；引用只在当前
                    // turn 的回执匹配中生效，见上方 filter）。
                    unverified_actions.push(action.label());
                    continue;
                }
                // 本 turn 没有对应回执时回退上一批归档：纯报告型回复（零工具调用）如实
                // 引用先前 turn 完成的动作（「报告已写入」「代码已提交」）同样成立——
                // 回执表每 turn 清空，没有这道回退它们会被误判为无凭据声明。
                // 已知边界：按归档时冻结的动作【类别】对账，不核对声明里的对象——
                // 「A.md 已写入，B.csv 已写入」在目标未点名文件时，B.csv 会借 A.md
                // 的历史写入通过对账（codex r4 #2）；自由文本里区分「提交对象」与
                // 「顺带提及」不可判定，按误拒成本选择放行。
                let archived = self
                    .seeded_receipts
                    .iter()
                    .filter(|archived| {
                        archived.receipt.succeeded
                            && archived.receipt.effectful
                            && archived.actions.contains(action)
                            // 引用通道（结构化 Evidence 试点）：回复中出现回执号
                            // 引用时只认被引用的那条——按 id 精确绑定，类别宽匹配
                            // 的 r4-#2 残余在引用场景下被消除；未引用任何回执号 →
                            // 维持类别宽匹配（既有语义，codex 设计评审 Fix6/7）。
                            && (cited_ids.is_empty()
                                || cited_ids
                                    .iter()
                                    .any(|cited| cited == &archived.receipt.id))
                    })
                    .map(|archived| format!("prev-{}", archived.receipt.id))
                    .collect::<Vec<_>>();
                if archived.is_empty() {
                    unverified_actions.push(action.label());
                } else {
                    successful_effects.extend(archived);
                }
            } else {
                successful_effects.extend(matching);
            }
        }
        let mut successful_effects = successful_effects.into_iter().collect::<Vec<_>>();
        successful_effects.sort();
        unverified_actions.sort_unstable();

        let mut reasons = Vec::new();
        let result_ok = !claims_external_completion || unverified_actions.is_empty();
        if !result_ok {
            reasons.push(format!(
                "结果验证失败：以下外部动作声明没有对应的成功工具回执：{}。",
                unverified_actions.join(", ")
            ));
        }
        // 过程验证：声明完成时，未解决的副作用工具错误必须已被后续成功调用清除，
        // 或由运行时披露块随交付正文公开（unresolved_auto_disclosed 只能由
        // evaluate_final_gate 在确实附加披露后置真，见 render_unresolved_error_disclosure）。
        // 披露由运行时生成而非解析模型正文（codex 方案评审）：回执号引用通道不区分
        // 报告与掩饰语境——「提示已写入 MEMORY.md（失败回执 E）；配置已保存（成功
        // 回执 S）」两句都归 write_or_update，S 满足 result、引用 E 又满足 process，
        // 谎言放行；且引用错误编号会令 cited_ids 非空、result 通道收窄为只认被引用
        // 回执，「报告已写入；memory 保存失败（E）」反而制造新误拒。无完成声明时
        // 未解决错误本就不阻塞（!claims_external_completion 旁路）；本缺陷的真实范围
        // 是「成功声明与未解决错误混合报告」缺少合法出口——安全拦截等确定性错误无法
        // 靠重试清除，模型如实说明后仍被逐次拒绝，整份报告顶着「验证未通过」出站
        // （真机海澜之家会话实证）。
        let process_ok = !claims_external_completion
            || self.unresolved_effect_errors.is_empty()
            || unresolved_auto_disclosed;
        if !process_ok {
            reasons.push(format!(
                "过程验证失败：仍有尚未确认完成的副作用工具调用：{}。修正可恢复的问题；被安全策略拦截时不要重复或绕过，交付时运行时会列明未确认项。",
                self.unresolved_effect_errors
                    .values()
                    .map(|receipt| format!("{}:{}", receipt.tool, receipt.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let verification_lower = verification_text.to_ascii_lowercase();
        // 交付路径（quality_requires_nonempty_body=false）的空正文已在
        // evaluate_final_gate 第 3 步对最终交付物（含回填 marker）核过——这里不再用
        // 模型正文否决「纯媒体交付」（正文只有控制行、媒体由 marker 承载的合法形态）。
        let quality_ok = (!quality_requires_nonempty_body || !final_text.trim().is_empty())
            && !verification_lower.contains("<agent-status>")
            && !verification_lower.contains("<rclaw-runtime-context");
        if !quality_ok {
            reasons.push("质量验证失败：最终回复为空或泄露了内部状态帧。".to_string());
        }

        let report = CompletionGateReport {
            result_ok,
            process_ok,
            quality_ok,
            receipt_ids: successful_effects,
            reasons,
        };
        if !report.accepted() {
            self.completion_rejections = self.completion_rejections.saturating_add(1);
            self.last_error = Some(StatusError {
                category: "completion_verification",
                message: truncate_status_text(&report.reasons.join(" "), 420),
            });
        }
        self.last_gate = Some(report.clone());
        report
    }

    /// 运行时自动披露块：仍未解决的副作用工具错误的固定说明，由
    /// [`Run::evaluate_final_gate`] 附加到实际交付正文末尾。只含工具名、回执号与
    /// 错误类别，不含工具结果原文——错误摘要可能带敏感内容，不投递到用户通道。
    /// 「已披露」不等于「已解决」：条目保留在 [`Self::unresolved_effect_errors`]
    /// 中，后续成功调用仍按原语义清除。无未解决错误时返回空串（交付正文原样）。
    fn render_unresolved_error_disclosure(&self) -> String {
        if self.unresolved_effect_errors.is_empty() {
            return String::new();
        }
        let mut entries: Vec<&ToolReceipt> = self.unresolved_effect_errors.values().collect();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let items = entries
            .iter()
            .map(|receipt| {
                format!(
                    "- {}（回执 {}，类别 {}）",
                    sanitize_disclosure_tool_name(&receipt.tool),
                    disclosure_receipt_label(&receipt.id),
                    receipt.error_category.unwrap_or("tool_execution")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("{RUNTIME_DISCLOSURE_HEADER}\n{items}")
    }

    fn render(&self, environment_version: &str) -> String {
        let remaining = self.max_iterations.saturating_sub(self.iteration);
        let mut todo = vec!["完成当前用户目标，并只在验证通过后结束".to_string()];
        if !self.unresolved_effect_errors.is_empty() {
            todo.push(
                "处理尚未确认完成的工具调用；被安全策略等拦截时不要重复或绕过，如实说明即可（交付时运行时会列明未确认项）"
                    .to_string(),
            );
        }
        if self.circuit_trips > 0 {
            todo.push("停止重复调用，改用不同策略或请求必要信息".to_string());
        }
        if self.completion_rejections > 0 {
            todo.push("修复上一次完成验证指出的问题".to_string());
        }

        let mut fingerprints = self
            .fingerprints
            .values()
            .filter(|state| state.count > 1)
            .map(|state| format!("{}:{}×{}", state.tool, state.short_id, state.count))
            .collect::<Vec<_>>();
        fingerprints.sort();
        let receipts = self
            .receipts
            .iter()
            .rev()
            .take(8)
            .map(|receipt| {
                format!(
                    "{} {} {}{}{} — {}",
                    receipt.id,
                    receipt.tool,
                    if receipt.succeeded { "ok" } else { "error" },
                    if receipt.pending_work {
                        " [pending]"
                    } else {
                        ""
                    },
                    receipt
                        .error_category
                        .map(|category| format!("({category})"))
                        .unwrap_or_default(),
                    receipt.summary
                )
            })
            .collect::<Vec<_>>();
        let last_error = self
            .last_error
            .as_ref()
            .map(|error| format!("{}: {}", error.category, error.message))
            .unwrap_or_else(|| "none".to_string());
        let gate = self
            .last_gate
            .as_ref()
            .map(|gate| {
                format!(
                    "result={} process={} quality={} receipts=[{}]",
                    gate.result_ok,
                    gate.process_ok,
                    gate.quality_ok,
                    gate.receipt_ids.join(",")
                )
            })
            .unwrap_or_else(|| "not_run".to_string());

        format!(
            "goal: {}\n\
             todo:\n- {}\n\
             budget: iteration={}/{} remaining={} tool_calls={} completion_rejections={}/{}\n\
             repeated_fingerprints: {}\n\
             last_error: {}\n\
             environment_version: {}\n\
             active_manifest_tools: {}\n\
             skill_loading_rule: Manifest tools are current-turn state. Every new turn starts with none; read SKILL.md again before use. skill_manage only edits the library and never activates a Skill.\n\
             completion_gate: {}\n\
             recent_tool_receipts:\n{}",
            self.goal,
            todo.join("\n- "),
            self.iteration,
            self.max_iterations,
            remaining,
            self.total_tool_calls,
            self.completion_rejections,
            MAX_COMPLETION_GATE_REJECTIONS,
            if fingerprints.is_empty() {
                "none".to_string()
            } else {
                fingerprints.join(", ")
            },
            last_error,
            environment_version,
            if self.active_manifest_tools.is_empty() {
                "none".to_string()
            } else {
                self.active_manifest_tools.join(", ")
            },
            gate,
            if receipts.is_empty() {
                "- none".to_string()
            } else {
                // 结构化 Evidence 试点（write/edit 先行）：模型可在最终回复中引用
                // 回执号，完成闸门据此精确核对声明（回执存在且成功 = 事实受支持）。
                format!(
                    "- {}\n- 可在最终回复中引用回执号（如 r2-1-1a2b3c4d）核实对应声明",
                    receipts.join("\n- ")
                )
            }
        )
    }
}

/// 循环差异的接缝：适配器只贡献循环结构差异，默认实现全部直通。
#[async_trait]
pub(crate) trait RunAdapter: Send + Sync {
    /// 完成闸门接受后的附加检查；返回 `Some(reason)` 表示拒绝完成。
    /// 主 turn 无附加闸门；子 Agent 用它实现团队任务闸门。
    async fn extra_completion_gates(&self) -> Option<String> {
        None
    }
}

/// 无附加闸门的默认适配器（主 turn 循环）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct NoopAdapter;

#[async_trait]
impl RunAdapter for NoopAdapter {}

/// agent-run 内核门面：循环经它消费全部共享策略，适配器差异经钩子注入。
#[derive(Debug, Clone)]
pub(crate) struct Run<A: RunAdapter = NoopAdapter> {
    status: AgentStatus,
    adapter: A,
}

impl Run<NoopAdapter> {
    /// 以给定目标、迭代上限与效果判定基准目录构造内核（默认适配器，主 turn 用）。
    pub(crate) fn new_with_base(goal: &str, max_iterations: usize, effect_base: &Path) -> Self {
        Run {
            status: AgentStatus::new_with_base(goal, max_iterations, effect_base),
            adapter: NoopAdapter,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(goal: &str, max_iterations: usize) -> Self {
        Self::new_with_base(goal, max_iterations, Path::new("agent"))
    }
}

impl<A: RunAdapter> Run<A> {
    /// 携带循环适配器构造内核。
    pub(crate) fn with_adapter(
        goal: &str,
        max_iterations: usize,
        effect_base: &Path,
        adapter: A,
    ) -> Self {
        Run {
            status: AgentStatus::new_with_base(goal, max_iterations, effect_base),
            adapter,
        }
    }

    pub(crate) fn set_active_manifest_tools<'a>(
        &mut self,
        tools: impl IntoIterator<Item = &'a String>,
    ) {
        self.status.set_active_manifest_tools(tools);
    }

    pub(crate) fn begin_iteration(&mut self, iteration: usize) {
        self.status.begin_iteration(iteration);
    }

    pub(crate) fn record_llm_error(&mut self, error: &LlmError) {
        self.status.record_llm_error(error);
    }

    pub(crate) fn record_tool_calls(&mut self, calls: &[ToolCall]) -> LoopDecision {
        self.status.record_tool_calls(calls)
    }

    pub(crate) fn record_tool_results(
        &mut self,
        outcome: &rclaw_core::ChatOutcome,
        message: &Message,
    ) {
        self.status.record_tool_results(outcome, message);
    }

    /// 注入上一批 turn 归档的成功副作用回执，供完成闸门在本 turn 无对应回执时
    /// 核对历史动作声明（跨 turn 对账）。只影响验证，不影响重复熔断等本 turn 状态。
    pub(crate) fn seed_effect_receipts(&mut self, receipts: Vec<ArchivedEffect>) {
        self.status.seeded_receipts = receipts;
    }

    /// 并入 turn 中到达的用户补充消息（插队）：目标要求的动作集合随之重算，
    /// 完成闸门对「目标点名的动作必须本 turn 回执证明」的约束覆盖补充内容。
    pub(crate) fn extend_goal(&mut self, extras: &[String]) {
        self.status.extend_goal(extras);
    }

    /// 最近工具回执的紧凑摘要（目标阶段审计输入用：id / 工具 / 成败 / 错误类别 / 摘要）。
    pub(crate) fn recent_receipt_summary(&self) -> String {
        let receipts = self
            .status
            .receipts
            .iter()
            .rev()
            .take(12)
            .map(|receipt| {
                format!(
                    "{} {} {}{} — {}",
                    receipt.id,
                    receipt.tool,
                    if receipt.succeeded { "ok" } else { "error" },
                    receipt
                        .error_category
                        .map(|category| format!("({category})"))
                        .unwrap_or_default(),
                    receipt.summary
                )
            })
            .collect::<Vec<_>>();
        if receipts.is_empty() {
            "（本轮无工具回执）".to_string()
        } else {
            receipts.join("\n")
        }
    }

    /// 只含成功回执的摘要（目标审计运行时核对证据用；失败/列举类输出不得为
    /// 产物存在性背书）。
    pub(crate) fn successful_receipt_summary(&self) -> String {
        let receipts = self
            .status
            .receipts
            .iter()
            .filter(|receipt| receipt.succeeded)
            .rev()
            .take(12)
            .map(|receipt| format!("{} {} ok — {}", receipt.id, receipt.tool, receipt.summary))
            .collect::<Vec<_>>();
        if receipts.is_empty() {
            "（本轮无成功工具回执）".to_string()
        } else {
            receipts.join("\n")
        }
    }

    /// 某产物是否由本 turn 的成功 write/edit 回执明确写出（回执摘要按完整路径
    /// 边界匹配；只读/列举/失败回执不算）。
    pub(crate) fn successful_write_receipt_mentions(&self, token: &str) -> bool {
        let needle = token.trim();
        if needle.is_empty() {
            return false;
        }
        self.status.receipts.iter().any(|receipt| {
            receipt.succeeded
                && matches!(receipt.tool.as_str(), "write" | "edit")
                && artifact_token_mentioned(&receipt.summary, needle)
        })
    }

    /// 本 turn 已记录的成功副作用回执的语义身份（工具名+规范入参指纹，不含迭代/序号）：
    /// 相同操作跨迭代重复执行不会因回执 id 变化被当成新进展。
    pub(crate) fn successful_effect_receipt_ids(&self) -> Vec<String> {
        self.status
            .receipts
            .iter()
            .filter(|receipt| receipt.succeeded && receipt.effectful)
            .map(|receipt| {
                let call = ToolCall {
                    id: String::new(),
                    name: receipt.tool.clone(),
                    input: receipt.input.clone(),
                };
                format!("{}\u{0}{}", receipt.tool, tool_call_fingerprint(&call))
            })
            .collect()
    }

    /// 本 turn 已记录的成功副作用回执（turn 末尾归档进跨 turn 账本的原料）。
    /// 动作类别按【完整输入】逐一判定后随条目冻结——账本入账会缩减 input，用
    /// 缩减值重新判定会改变回执能证明什么（见 [`ArchivedEffect`]）。
    pub(crate) fn effect_receipt_ledger(&self) -> Vec<ArchivedEffect> {
        self.status
            .receipts
            .iter()
            .filter(|receipt| receipt.succeeded && receipt.effectful)
            .map(|receipt| ArchivedEffect {
                actions: ExternalAction::ALL
                    .iter()
                    .copied()
                    .filter(|action| tool_receipt_matches_action(receipt, *action))
                    .collect(),
                receipt: receipt.clone(),
            })
            .collect()
    }

    /// 三层完成验证（不带媒体认领闸门；review / 压缩等非交付路径直接使用）。
    pub(crate) fn evaluate_completion(&mut self, text: &str) -> CompletionGateReport {
        self.status.evaluate_completion(text)
    }

    /// 带 reasoning 的完成验证（严格模式：无运行时披露、空正文拒绝；测试直用）。
    #[cfg(test)]
    pub(crate) fn evaluate_completion_with_reasoning(
        &mut self,
        text: &str,
        reasoning: &str,
    ) -> CompletionGateReport {
        self.status
            .evaluate_completion_impl(text, Some(reasoning), false, true)
    }

    pub(crate) fn render(&self, environment_version: &str) -> String {
        self.status.render(environment_version)
    }

    /// 当前完成闸门拒绝次数（循环用它决定「继续改」还是「耗尽预算出局」）。
    pub(crate) fn completion_rejections(&self) -> u32 {
        self.status.completion_rejections
    }

    /// 是否存在尚未解决的副作用工具错误（过程验证的输入之一）。
    /// 是否仍有结构化待办（后台任务/等待确认），以及其说明。
    pub(crate) fn pending_goal_work(&self) -> Option<String> {
        if let Some((key, summary)) = self.status.pending_work.iter().next() {
            return Some(format!("仍有等待中/后台任务（{key}）：{summary}"));
        }
        if let Some((key, summary)) = self.status.unresolved_execution_failures.iter().next() {
            return Some(format!("仍有未解决的子任务执行失败（{key}）：{summary}"));
        }
        if self.has_unresolved_effect_errors() {
            return Some("仍有未解决的工具副作用错误".to_string());
        }
        None
    }

    /// 消费工具返回的结构化生命周期元数据（渲染/脱敏/截断之前捕获的事实）。
    pub(crate) fn record_tool_metadata(&mut self, metadata: &[Option<serde_json::Value>]) {
        for value in metadata.iter().flatten() {
            let Some(pending) = value
                .get("pending_work")
                .and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            let Some(namespace) = pending.get("namespace").and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            let tool = pending
                .get("tool")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("AgentStatus");
            let existing_only = pending
                .get("existing_only")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let Some(payload) = pending
                .get("payload")
                .and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            apply_pending_work_payload(
                &mut self.status.pending_work,
                &mut self.status.unresolved_execution_failures,
                tool,
                namespace,
                payload,
                existing_only,
            );
        }
    }

    pub(crate) fn has_unresolved_effect_errors(&self) -> bool {
        !self.status.unresolved_effect_errors.is_empty()
    }

    /// 仍未解决的副作用工具错误的运行时披露块（空串 = 无未解决错误）。子代理
    /// 交付路径把它作为独立状态带回父代理：handoff 的结构化渲染与截断都可能丢掉
    /// 交付正文尾部的披露，渲染层在两者之后重新附加保证可达（codex 第 2 轮 #1）。
    pub(crate) fn unresolved_error_disclosure(&self) -> String {
        self.status.render_unresolved_error_disclosure()
    }

    /// 完成闸门接受后的附加检查（委托适配器）。
    pub(crate) async fn extra_completion_gates(&self) -> Option<String> {
        self.adapter.extra_completion_gates().await
    }

    /// 媒体认领闸门 + 完成闸门的统一策略：两循环共用的最终候选判定。
    ///
    /// 顺序（与拆分前两循环一致）：
    /// 1. 复核 pending 媒体 marker（丢弃失效项，原地回写存活项）；
    /// 2. 从文本剥离已验证 marker 得到最终回复；
    /// 3. 若剥离后为空 → 拒绝（媒体交付验证失败）；
    /// 4. 若回复声称交付数 > 已验证数，且通道支持媒体 / 本 turn 发起过发布 / 文本含
    ///    媒体控制行 → 拒绝（不得夸大发送数量）；
    /// 5. 否则走完成闸门三层验证。
    ///
    /// 返回（最终回复，闸门报告）。
    pub(crate) fn evaluate_final_gate(
        &mut self,
        text: &str,
        reasoning: Option<&str>,
        pending_markers: &mut Vec<String>,
        channel: &str,
        info: &rclaw_core::RuntimeChannelInfo,
        media_attempted: bool,
    ) -> (String, CompletionGateReport) {
        // 1) 复核 pending 媒体 marker（丢弃失效项，原地回写存活项）。
        let current_markers = revalidated_pending_media_markers(pending_markers, channel, info);
        if current_markers.len() != pending_markers.len() {
            tracing::warn!(
                "媒体 marker 首次验证后已失效；最终出站前已丢弃 {} 个",
                pending_markers.len() - current_markers.len()
            );
        }
        *pending_markers = current_markers;
        // 2) 剥离媒体控制行得到【模型正文】；已验证 marker 由 finalize 回填到交付文本。
        let model_body = strip_media_control_lines(text);
        let finalized_reply = finalize_media_reply(text, pending_markers);
        // 3) 剥离后为空 → 拒绝：marker 之外没有任何真实内容可交付。
        if finalized_reply.trim().is_empty() {
            return (
                finalized_reply,
                self.status.reject_completion(
                    "媒体交付验证失败：移除未验证的媒体标记后，最终回复为空；请报告实际结果，不要手写或复用媒体标记。"
                        .to_string(),
                ),
            );
        }
        // 运行时块是唯一事实源：模型照抄上一轮披露块（回执号指向别的轮、条目可能早已
        // 解决）一律先从交付正文剥掉——账本非空时否则用户看到两份互相矛盾的「请勿视为已
        // 完成」，账本已清空时照抄块更是运行时并不主张的过时警告。第 4 / 5 步两条交付
        // 路径同一处理（第 4 步的候选在预算耗尽时同样会投递）。
        let body = super::artifact::strip_runtime_disclosure_blocks(&finalized_reply);
        // 4) 声称交付数 > 已验证数，且媒体参与可判定（通道支持 / 本 turn 发起过发布 /
        //    文本含媒体控制行）→ 拒绝：不得夸大发送数量。预算耗尽时该候选会随警告
        //    交付（turn.rs 方案 B），未解决错误披露必须随行——媒体失败不得掩盖过程
        //    错误（codex 第 2 轮 #3）。第 3 步的空正文早退不带披露：其耗尽终局是纯
        //    错误路径，不投递正文。
        let required_media_markers = required_media_markers_for_claim(text);
        let unverified_media_claim = required_media_markers > pending_markers.len()
            && (media_channel_available(channel, info)
                || media_attempted
                || text.lines().any(is_media_control_line));
        if unverified_media_claim {
            let disclosure = self.status.render_unresolved_error_disclosure();
            let deliver_text = compose_delivery_text(finalized_reply, body, disclosure);
            return (
                deliver_text,
                self.status.reject_completion(format!(
                    "媒体交付验证失败：回复声称已交付至少 {required_media_markers} 个媒体文件，\
但发布工具只返回 {} 个当前通道可用、且指向共享媒体沙箱非空真实文件的 MEDIA_MARKER；\
不得夸大发送数量。请报告实际发布结果和本地路径。",
                    pending_markers.len()
                )),
            );
        }
        // 5) 三层完成验证。运行时自动披露：仍未解决的副作用错误由运行时生成固定
        //    脱敏说明并附加到【实际交付正文】，过程验证据此放行——「不静默撒谎」
        //    由运行时保证，不依赖模型复述（codex 方案评审定案，替代「模型引用错误
        //    回执号」方案）。声明、回执号引用与泄露帧检查只看【模型正文】：
        //    finalized_reply 回填的已验证 marker 是运行时交付物，其内容（如文件名
        //    r9-1-….md）不得参与回执号解析——cited_ids 非空会收窄 result 通道为只认
        //    被引用回执，制造误拒（codex 第 2 轮 #2）；空正文不因披露块变「非空」，
        //    纯媒体交付（正文只有控制行）的空检查已由第 3 步对交付物核过。
        let disclosure = self.status.render_unresolved_error_disclosure();
        let auto_disclosed = !disclosure.is_empty();
        let gate = match reasoning {
            Some(reasoning) if !reasoning.trim().is_empty() => self
                .status
                .evaluate_completion_impl(&model_body, Some(reasoning), auto_disclosed, false),
            _ => self
                .status
                .evaluate_completion_impl(&model_body, None, auto_disclosed, false),
        };
        let deliver_text = compose_delivery_text(finalized_reply, body, disclosure);
        (deliver_text, gate)
    }
}

/// 交付文本组装：`body` 是剥掉照抄披露块后的交付正文，`disclosure` 是运行时自动披露
/// （可为空）。有披露时附在正文之后，正文剥空则只交付披露；无披露而正文剥空（整段只有
/// 照抄块）时原样交付 `finalized_reply`——胜过空回复。
fn compose_delivery_text(finalized_reply: String, body: String, disclosure: String) -> String {
    let body_empty = body.trim().is_empty();
    if disclosure.is_empty() {
        if body_empty {
            finalized_reply
        } else {
            body
        }
    } else if body_empty {
        disclosure
    } else {
        format!("{body}\n\n{disclosure}")
    }
}

#[cfg(test)]
mod tests;
