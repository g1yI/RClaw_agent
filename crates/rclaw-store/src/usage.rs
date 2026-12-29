//! 只保存用量计数，不保存请求正文或密钥。按本机账户指纹、实际模型汇总。
use crate::{Result, SessionStore};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TurnUsage {
    pub web: bool,
    pub calls: u64,
    pub estimated_calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cached_tokens: u64,
    pub cache_reported_calls: u64,
    pub reasoning_tokens: u64,
    pub reasoning_estimated_calls: u64,
    pub history_tokens: u64,
    pub system_tokens: u64,
    pub tool_tokens: u64,
    pub tool_output_tokens: u64,
}

impl TurnUsage {
    pub fn add(&mut self, other: Self) {
        self.web |= other.web;
        self.calls = self.calls.saturating_add(other.calls);
        self.estimated_calls = self.estimated_calls.saturating_add(other.estimated_calls);
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
        self.cache_reported_calls = self
            .cache_reported_calls
            .saturating_add(other.cache_reported_calls);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
        self.reasoning_estimated_calls = self
            .reasoning_estimated_calls
            .saturating_add(other.reasoning_estimated_calls);
        self.history_tokens = self.history_tokens.saturating_add(other.history_tokens);
        self.system_tokens = self.system_tokens.saturating_add(other.system_tokens);
        self.tool_tokens = self.tool_tokens.saturating_add(other.tool_tokens);
        self.tool_output_tokens = self
            .tool_output_tokens
            .saturating_add(other.tool_output_tokens);
    }
}

#[derive(Serialize)]
pub struct ProviderUsage {
    pub model: String,
    pub usage: TurnUsage,
}

impl SessionStore {
    pub fn add_provider_usage(&self, provider: &str, model: &str, usage: TurnUsage) -> Result<()> {
        self.db().transaction(|tx| {
            let previous: Option<String> = tx
                .query_row(
                    "SELECT usage FROM provider_usage WHERE provider = ?1 AND model = ?2",
                    params![provider, model],
                    |row| row.get(0),
                )
                .optional()?;
            let mut total: TurnUsage = previous
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default();
            total.add(usage);
            tx.execute(
                "INSERT OR REPLACE INTO provider_usage(provider, model, usage) VALUES (?1, ?2, ?3)",
                params![provider, model, serde_json::to_string(&total)?],
            )?;
            Ok(())
        })
    }

    pub fn provider_usage(&self, account: &str) -> Result<Vec<ProviderUsage>> {
        self.db().with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT model, usage FROM provider_usage WHERE provider = ?1 ORDER BY model",
            )?;
            let mut rows = stmt.query([account])?;
            let mut result = Vec::new();
            while let Some(row) = rows.next()? {
                result.push(ProviderUsage {
                    model: row.get(0)?,
                    usage: serde_json::from_str(&row.get::<_, String>(1)?)?,
                });
            }
            Ok(result)
        })
    }
}
