//! Bound aggregate tool traffic on the request clone, including the first turn
//! where the durable history compressor has no prefix it can safely summarize.
use std::cmp::Reverse;

use rclaw_core::{ChatRequest, ContentBlock, Role};
use rclaw_tools::truncate::head_tail_truncate;

use super::compression::{estimate_request_tokens, estimate_text_tokens, shrink_string_leaves};
use crate::options::AgentOptions;

pub(super) fn preserve_recovery_info(original: &str, preview: &mut String) {
    if original.starts_with("[工具输出超出预算已落盘") {
        if let Some(path) = original
            .lines()
            .nth(1)
            .filter(|s| s.starts_with("完整内容已存至: "))
        {
            if !preview.contains(path) {
                preview.push('\n');
                preview.push_str(path);
            }
        }
    }
    for block in super::artifact::extract_runtime_disclosure_blocks(original) {
        if !preview.contains(&block) {
            preview.push('\n');
            preview.push_str(&block);
        }
    }
}

/// Return a tighter limit only if a provider overflow can be retried with a
/// smaller tool view. The user prompt, interjections, tail, ids and flags stay intact.
pub(crate) fn fit(
    request: &mut ChatRequest,
    opts: &AgentOptions,
    retry_limit: Option<usize>,
) -> Option<usize> {
    if !super::in_turn::in_turn_compression_allowed(opts) {
        return None;
    }
    // 复盘总预算为 0 仅表示累计输入不限，单次请求仍受上下文阈值约束。
    let limit = retry_limit
        .filter(|&n| n > 0)
        .unwrap_or(opts.compression_threshold_tokens);
    let last_call = request.messages.iter().rposition(|m| {
        m.role == Role::Assistant
            && m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
    });
    let mut candidates = Vec::new();
    for (i, message) in request.messages.iter().enumerate() {
        for (j, block) in message.content.iter().enumerate() {
            let (input, bytes) = match block {
                ContentBlock::ToolResult { content, .. } => (false, content.len()),
                ContentBlock::Text { text } if message.role == Role::Tool => (false, text.len()),
                ContentBlock::ToolUse { input, .. } => (true, input.to_string().len()),
                _ => continue,
            };
            if bytes > 1536 {
                candidates.push((
                    last_call.is_some_and(|last| i >= last),
                    input,
                    Reverse(bytes),
                    i,
                    j,
                ));
            }
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let mut size =
        estimate_request_tokens(request.system.as_deref(), &request.messages, &request.tools);
    // Prefer old output over arguments, keep the newest batch as long as possible.
    candidates.sort_unstable();
    for (_, _, _, i, j) in candidates {
        // Verify that at least one remaining candidate can actually shrink
        // before retrying. A large array of short arguments may not shrink at all.
        let fits = limit == 0 || size <= limit;
        let block = &mut request.messages[i].content[j];
        let savings = match block {
            ContentBlock::ToolResult { content, .. } | ContentBlock::Text { text: content } => {
                let mut preview = head_tail_truncate(content, 1024).into_text();
                preserve_recovery_info(content, &mut preview);
                let saved =
                    estimate_text_tokens(content).saturating_sub(estimate_text_tokens(&preview));
                if saved > 0 && fits {
                    return Some((size / 2).max(1));
                }
                if saved > 0 {
                    *content = preview;
                }
                saved
            }
            ContentBlock::ToolUse { input, .. } => {
                let smaller = shrink_string_leaves(input.clone(), 192);
                let saved = estimate_text_tokens(&input.to_string())
                    .saturating_sub(estimate_text_tokens(&smaller.to_string()));
                if saved > 0 && fits {
                    return Some((size / 2).max(1));
                }
                if saved > 0 {
                    *input = smaller;
                }
                saved
            }
            _ => unreachable!(),
        };
        size = size.saturating_sub(savings);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rclaw_core::Message;
    use serde_json::json;

    fn request() -> ChatRequest {
        let mut messages = vec![Message::plain(Role::User, "检查日志，不要删除文件")];
        for n in 0..10 {
            let id = format!("call-{n}");
            let mut call = Message::plain(Role::Assistant, "");
            call.content = vec![ContentBlock::ToolUse {
                name: "read".into(),
                id: id.clone(),
                input: json!({"path":format!("log-{n}")}),
            }];
            let mut result = Message::plain(Role::User, "");
            result.content = vec![ContentBlock::ToolResult {
                tool_use_id: id,
                content: format!("{n} {} END", "字".repeat(10_000)),
                is_error: n == 0,
            }];
            messages.extend([call, result]);
        }
        messages.push(Message::plain(Role::User, "保持目标与最新指令"));
        ChatRequest {
            system: Some("规则".repeat(2000)),
            messages,
            tools: vec![],
            max_tokens: 1000,
            stream: false,
        }
    }

    #[test]
    fn unlimited_review_budget_keeps_per_request_threshold() {
        let mut req = request();
        let opts = AgentOptions {
            compression_threshold_tokens: 64_000,
            ..AgentOptions::default()
        };
        fit(&mut req, &opts, Some(0));
        assert!(
            estimate_request_tokens(req.system.as_deref(), &req.messages, &req.tools) <= 64_000
        );
    }

    #[test]
    fn first_turn_fits_without_dropping_pairs_or_mutating_original() {
        let original = request();
        let mut req = original.clone();
        let opts = AgentOptions {
            compression_threshold_tokens: 64_000,
            ..AgentOptions::default()
        };
        let retry = fit(&mut req, &opts, None);
        let size =
            |r: &ChatRequest| estimate_request_tokens(r.system.as_deref(), &r.messages, &r.tools);
        assert!(size(&original) > 100_000);
        assert!(size(&req) <= 64_000);
        assert_eq!(req.messages.len(), original.messages.len());
        for i in [0, 19, 20, 21] {
            assert_eq!(req.messages[i].content, original.messages[i].content);
        }
        assert!(
            matches!(&req.messages[2].content[0], ContentBlock::ToolResult { tool_use_id, content, is_error:true }
            if tool_use_id=="call-0" && content.contains("omitted") && content.ends_with("END"))
        );
        let before = size(&req);
        fit(&mut req, &opts, retry);
        assert!(size(&req) < before);
    }

    #[test]
    fn large_tool_arguments_and_legacy_outputs_are_reduced_without_losing_ids() {
        let mut req = request();
        req.messages.truncate(3);
        if let ContentBlock::ToolUse { input, .. } = &mut req.messages[1].content[0] {
            *input = json!({"path":"a.txt","content":"x".repeat(60_000)});
        }
        req.messages[2] = Message::plain(Role::Tool, "y".repeat(60_000));
        req.messages[2].tool_call_id = Some("call-0".into());
        req.messages.push(Message::plain(Role::User, "保留插话"));
        fit(&mut req, &AgentOptions::default(), Some(6000));
        assert!(estimate_request_tokens(req.system.as_deref(), &req.messages, &[]) <= 6000);
        assert_eq!(req.messages[2].tool_call_id.as_deref(), Some("call-0"));
        assert_eq!(req.messages[3].content[0].as_text(), Some("保留插话"));
        assert!(
            matches!(&req.messages[1].content[0], ContentBlock::ToolUse { id, input, .. }
            if id=="call-0" && input["path"]=="a.txt" && input["content"].as_str().unwrap().contains("truncated"))
        );
    }

    #[test]
    fn no_retry_for_a_large_array_that_cannot_shrink() {
        let mut req = request();
        req.messages.truncate(2);
        if let ContentBlock::ToolUse { input, .. } = &mut req.messages[1].content[0] {
            *input = json!({"numbers":vec![42; 1000]});
        }
        assert_eq!(fit(&mut req, &AgentOptions::default(), None), None);
    }

    #[test]
    fn respects_switches_and_preserves_long_artifact_paths() {
        let mut req = request();
        let opts = AgentOptions {
            in_turn_compression_enabled: false,
            ..AgentOptions::default()
        };
        assert!(fit(&mut req, &opts, Some(1)).is_none());
        assert_eq!(req.messages[2].content, request().messages[2].content);
        let path = format!("完整内容已存至: logs/{}.txt", "x".repeat(600));
        let mut preview = String::new();
        preserve_recovery_info(
            &format!("[工具输出超出预算已落盘]\n{path}\n..."),
            &mut preview,
        );
        assert!(preview.contains(&path));
    }
}
