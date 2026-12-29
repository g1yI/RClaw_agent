//! 以每次实际发出的请求为准。按本地估算的权重拆分上报输入，缓存和思考不重复计费。
use super::compression::{
    estimate_message_tokens, estimate_text_tokens, estimate_tool_schema_tokens,
};
use rclaw_core::{ChatOutcome, ChatRequest, Role};
use rclaw_llm::Provider;
use rclaw_store::{usage::TurnUsage, SessionStore};

#[derive(Default)]
pub struct InputEstimate {
    history: u64,
    system: u64,
    tools: u64,
    current: u64,
}

fn tokens(s: &str) -> u64 {
    estimate_text_tokens(s) as u64
}

fn portion(total: u64, part: u64, sum: u64) -> u64 {
    (u128::from(total) * u128::from(part) / u128::from(sum.max(1))) as u64
}

impl InputEstimate {
    /// 主对话和子代理请求把动态上下文放在末尾的 user 行。
    pub fn request(req: &ChatRequest, dynamic_tail: bool) -> Self {
        let mut input = Self {
            system: req.system.as_deref().map_or(0, tokens),
            tools: req
                .tools
                .iter()
                .map(estimate_tool_schema_tokens)
                .sum::<usize>() as u64,
            ..Self::default()
        };
        let mut after_tool = false;
        for (i, msg) in req.messages.iter().enumerate() {
            let n = estimate_message_tokens(msg) as u64;
            // 工具结果后可能紧跟未入库的包级 Skill 和图片，两者都用 user 角色。
            let attachment = after_tool && msg.id == 0 && msg.role == Role::User;
            after_tool = msg.is_tool_result_carrier() || attachment;
            if msg.role == Role::System || (dynamic_tail && i + 1 == req.messages.len()) {
                input.system += n;
            } else if after_tool || msg.has_tool_calls() {
                input.tools += n;
            } else if msg.role == Role::User {
                input.history += input.current;
                input.current = n;
            } else {
                input.history += n;
            }
        }
        input
    }

    pub(super) fn web(prompt: &rclaw_llm::web::projection::WebPrompt) -> Self {
        Self {
            history: prompt.history.iter().map(|m| tokens(&m.content)).sum(),
            current: tokens(&prompt.question)
                + (prompt.media.len() * rclaw_llm::web::projection::MEDIA_TOKEN_COST) as u64,
            system: prompt.reference.iter().map(|s| tokens(s)).sum(),
            ..Self::default()
        }
    }

    pub fn record(
        self,
        session: &SessionStore,
        provider: &dyn Provider,
        out: &ChatOutcome,
    ) -> TurnUsage {
        let usage = self.finish(out);
        if let Some(cfg) = provider.config_snapshot() {
            if let Err(e) =
                session.add_provider_usage(&cfg.usage_account_key(), &cfg.default_model, usage)
            {
                tracing::warn!("记录模型用量失败: {e}");
            }
        }
        usage
    }

    pub(super) fn finish(self, out: &ChatOutcome) -> TurnUsage {
        let raw = out.usage.unwrap_or_default();
        let input = self.history + self.system + self.tools + self.current;
        // 模型可能只上报思考 token，不返回思考正文。估算缺失的总数时保留已知子项。
        let reasoning = raw
            .reasoning_tokens
            .unwrap_or_else(|| out.reasoning.as_deref().map_or(0, tokens));
        let cached = raw.cached_tokens.unwrap_or_default();
        let tools: u64 = out
            .tool_calls
            .iter()
            .map(|t| tokens(&t.name) + tokens(&t.input))
            .sum();
        let text = tokens(&out.text);
        let output = reasoning.saturating_add(tools + text);
        // 有的服务只返回总数，或只返回输入/输出其中之一。总数优先，缺失的细分标估算。
        let reported = raw.total_tokens;
        let (prompt, completion) = match (raw.prompt_tokens, raw.completion_tokens) {
            (0, 0) if reported > 0 => {
                let p = portion(reported, input, input.saturating_add(output))
                    .max(cached)
                    .min(reported.saturating_sub(raw.reasoning_tokens.unwrap_or_default()));
                (p, reported - p)
            }
            (0, 0) => (input.max(cached), output),
            (0, c) => (
                if reported > c {
                    reported - c
                } else {
                    input.max(cached)
                },
                c,
            ),
            (p, 0) => (p, if reported > p { reported - p } else { output }),
            (p, c) => (p, c),
        };
        // 网页端有时把已知的单侧计数也写入 total，补全后总量必须与明细一致。
        let total_tokens = prompt.saturating_add(completion);
        let estimated = raw.prompt_tokens == 0
            || (raw.completion_tokens == 0 && output > 0)
            || (reported > 0 && reported != total_tokens);
        let thought = raw
            .reasoning_tokens
            .unwrap_or_else(|| portion(completion, reasoning, output))
            .min(completion);
        TurnUsage {
            web: false,
            calls: 1,
            estimated_calls: u64::from(estimated),
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens,
            cached_tokens: cached.min(prompt),
            cache_reported_calls: u64::from(raw.cached_tokens.is_some()),
            reasoning_tokens: thought,
            reasoning_estimated_calls: u64::from(raw.reasoning_tokens.is_none()),
            history_tokens: portion(prompt, self.history, input),
            system_tokens: portion(prompt, self.system, input),
            tool_tokens: portion(prompt, self.tools, input),
            tool_output_tokens: portion(completion - thought, tools, tools + text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rclaw_core::{Message, TokenUsage, ToolCall};

    #[test]
    fn tool_skill_and_image_are_not_the_current_question() {
        use rclaw_core::{ContentBlock, MediaKind};
        let mut media = Message::plain(Role::User, "附件");
        media
            .content
            .push(ContentBlock::media_url(MediaKind::Image, "image"));
        let media_tokens = estimate_message_tokens(&media) as u64;
        let req = ChatRequest::new(
            None,
            vec![
                Message::plain(Role::User, "历史"),
                Message::plain(Role::User, "新问题"),
                Message::plain(Role::Tool, "结果"),
                Message::plain(Role::User, "技能"),
                media,
                Message::plain(Role::User, "注入"),
            ],
        );
        let input = InputEstimate::request(&req, true);
        assert_eq!((input.history, input.current, input.system), (2, 3, 2));
        assert_eq!(input.tools, media_tokens + 4);
    }

    #[test]
    fn turn_usage_partial_reports_match_the_breakdown() {
        for (p, c, total, expected) in [
            (0, 144, 144, 154),
            (12, 0, 12, 14),
            (0, 4, 20, 20),
            (0, 0, 120, 120),
        ] {
            let usage = InputEstimate {
                current: 10,
                ..Default::default()
            }
            .finish(&ChatOutcome {
                text: "回答".into(),
                usage: Some(TokenUsage {
                    prompt_tokens: p,
                    completion_tokens: c,
                    total_tokens: total,
                    ..Default::default()
                }),
                ..Default::default()
            });
            assert_eq!(usage.total_tokens, expected);
            assert_eq!(
                usage.total_tokens,
                usage.prompt_tokens + usage.completion_tokens
            );
            assert_eq!(usage.estimated_calls, 1);
        }
    }

    #[test]
    fn partial_reports_keep_hidden_reasoning_and_cache_counts() {
        let estimate = |raw| {
            InputEstimate {
                current: 10,
                ..Default::default()
            }
            .finish(&ChatOutcome {
                text: "答".into(),
                usage: Some(raw),
                ..Default::default()
            })
        };
        let usage = estimate(TokenUsage {
            prompt_tokens: 16,
            reasoning_tokens: Some(100),
            ..Default::default()
        });
        assert_eq!(
            (usage.completion_tokens, usage.reasoning_tokens),
            (101, 100)
        );
        let usage = estimate(TokenUsage {
            total_tokens: 150,
            reasoning_tokens: Some(100),
            cached_tokens: Some(40),
            ..Default::default()
        });
        assert_eq!((usage.cached_tokens, usage.reasoning_tokens), (40, 100));
        assert_eq!(usage.total_tokens, 150);
    }

    #[test]
    fn turn_usage_scales_categories_and_counts_cached_and_reasoning_once() {
        let req = ChatRequest::new(
            Some("系统".into()),
            vec![
                Message::plain(Role::Assistant, "历史"),
                Message::plain(Role::User, "新问"),
                Message::plain(Role::Tool, "结果"),
                Message::plain(Role::User, "注入"),
            ],
        );
        let mut out = ChatOutcome {
            usage: Some(TokenUsage {
                prompt_tokens: 100,
                completion_tokens: 40,
                cached_tokens: Some(70),
                reasoning_tokens: Some(30),
                ..Default::default()
            }),
            tool_calls: vec![ToolCall {
                id: "t".into(),
                name: "read".into(),
                input: "{}".into(),
            }],
            ..Default::default()
        };
        let mut total = InputEstimate::request(&req, true).finish(&out);
        assert_eq!(
            (
                total.total_tokens,
                total.history_tokens,
                total.system_tokens,
                total.tool_tokens
            ),
            (140, 20, 40, 20)
        );
        assert_eq!((total.reasoning_tokens, total.tool_output_tokens), (30, 10));
        out.usage = None;
        total.add(InputEstimate::request(&req, true).finish(&out));
        assert_eq!(
            (
                total.calls,
                total.estimated_calls,
                total.cache_reported_calls
            ),
            (2, 1, 1)
        );
        assert_eq!(total.cached_tokens, 70);
        assert_eq!(
            total.total_tokens,
            total.prompt_tokens + total.completion_tokens
        );
    }
}
