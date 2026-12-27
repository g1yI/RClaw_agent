//! Local, bounded recall. Read the authoritative files directly so edits,
//! persona switches and deletions do not leave a stale secondary index.
use std::io::Read;

use super::*;

#[derive(Debug, serde::Serialize)]
pub struct MemoryMatch {
    pub source: String,
    pub text: String,
    pub days_seen: u32,
}

impl MemoryStore {
    /// Match all whitespace-separated terms. Durable entries precede daily
    /// matches, which are newest first. An explicit target excludes other files.
    pub fn search_notes(
        &self,
        query: &str,
        target: Option<MemoryTarget>,
        days: u32,
        limit: usize,
    ) -> Result<Vec<MemoryMatch>> {
        let query = query.trim().to_lowercase();
        if query.is_empty() || query.chars().count() > 128 {
            return Err(StoreError::Other("query 需要 1 到 128 个字符".into()));
        }
        self.collect_matches(&query, target, days.min(365), limit.min(20), false)
    }

    /// Candidates only. Repetition on one day does not create a durable fact.
    pub fn recurring_daily_notes(&self) -> Result<Vec<MemoryMatch>> {
        self.collect_matches("", None, 14, 5, true)
    }

    fn collect_matches(
        &self,
        query: &str,
        target: Option<MemoryTarget>,
        days: u32,
        limit: usize,
        recurring: bool,
    ) -> Result<Vec<MemoryMatch>> {
        let terms: Vec<_> = query.split_whitespace().collect();
        let mut hits = Vec::<MemoryMatch>::new();
        let mut index = HashMap::<String, usize>::new();
        let mut remaining = 4 * 1024 * 1024;
        let mut visit = |source: &str, path: &Path, daily: bool| -> Result<bool> {
            if remaining == 0 || hits.len() >= 8192 {
                return Ok(false);
            }
            check_memory_path_kind(path, false)?;
            let file = match fs::File::open(path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(e) => return Err(e.into()),
            };
            let cap = remaining.min(256 * 1024);
            let mut bytes = Vec::new();
            file.take(cap + 1).read_to_end(&mut bytes)?;
            remaining = remaining.saturating_sub(bytes.len() as u64);
            if bytes.len() as u64 > cap {
                bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').unwrap_or(0));
            }
            let mut seen = std::collections::HashSet::new();
            let sanitized = crate::redact_sensitive_text(&String::from_utf8_lossy(&bytes));
            for raw in sanitized.lines() {
                let line = raw.trim().trim_start_matches("- ").trim();
                if line.is_empty()
                    || line.starts_with('#')
                    || line.len() > 4800
                    || first_memory_threat(line).is_some()
                {
                    continue;
                }
                let normalized = line.to_lowercase();
                if !terms.iter().all(|term| normalized.contains(term))
                    || !seen.insert(normalized.clone())
                {
                    continue;
                }
                if let Some(i) = index.get(&normalized) {
                    if daily {
                        hits[*i].days_seen += 1;
                    }
                    continue;
                }
                index.insert(normalized, hits.len());
                hits.push(MemoryMatch {
                    source: source.to_owned(),
                    text: line.to_owned(),
                    days_seen: u32::from(daily),
                });
                if hits.len() >= 8192 {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        for (kind, name) in [
            (MemoryTarget::Memory, "MEMORY.md"),
            (MemoryTarget::User, "USER.md"),
        ] {
            if target.is_none_or(|t| t == kind) {
                self.check_target_path(kind)?;
                visit(name, self.file_for(kind), false)?;
            }
        }
        if target.is_none() && days > 0 {
            check_memory_path_kind(&self.layout.memory_daily_dir, true)?;
            for i in 0..days {
                let date = offset_date_str(-i64::from(i));
                if !visit(&format!("daily/{date}.md"), &self.daily_path(&date), true)? {
                    break;
                }
            }
        }
        if recurring {
            hits.retain(|hit| {
                hit.source.starts_with("daily/")
                    && hit.days_seen >= 2
                    && hit.text.chars().count() <= 240
            });
            hits.sort_by_key(|hit| std::cmp::Reverse(hit.days_seen));
        }
        hits.truncate(limit);
        Ok(hits)
    }
}
