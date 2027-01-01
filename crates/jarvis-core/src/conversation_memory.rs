use crate::config::JarvisConfig;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Persistent cross-restart conversation journal (stores last 200 compact user/assistant exchanges
/// with zero screenshots and secret-redacted text so restarting Novcept never wipes context).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConversationMemory {
    #[serde(default)]
    pub entries: Vec<ConversationEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationEntry {
    pub user: String,
    pub assistant: String,
    pub timestamp_ms: u64,
}

impl ConversationMemory {
    const MAX_ENTRIES: usize = 200;

    pub fn file_path() -> PathBuf {
        JarvisConfig::data_dir().join("conversation_memory.json")
    }

    pub fn load() -> Self {
        let path = Self::file_path();
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::file_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("json.tmp");
        if let Ok(body) = serde_json::to_string_pretty(self)
            && std::fs::write(&tmp, body).is_ok()
        {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    pub fn record(&mut self, user: &str, assistant: &str) {
        let u = redact_inline_secrets(user.trim());
        let a = redact_inline_secrets(assistant.trim());
        if u.is_empty() && a.is_empty() {
            return;
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.entries.push(ConversationEntry {
            user: truncate_chars(&u, 180),
            assistant: truncate_chars(&a, 220),
            timestamp_ms: now_ms,
        });
        if self.entries.len() > Self::MAX_ENTRIES {
            let excess = self.entries.len() - Self::MAX_ENTRIES;
            self.entries.drain(..excess);
        }
        self.save();
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        let _ = std::fs::remove_file(Self::file_path());
    }

    /// Formats the most recent `limit` exchanges as a compact context block for Turn-1 prompts.
    pub fn format_recent_block(&self, limit: usize) -> String {
        if self.entries.is_empty() || limit == 0 {
            return String::new();
        }
        let mut out = String::from("PERSISTENT CONVERSATION MEMORY (across restarts):\n");
        let start = self.entries.len().saturating_sub(limit);
        for e in &self.entries[start..] {
            out.push_str(&format!("- User: \"{}\" -> Novcept: \"{}\"\n", e.user, e.assistant));
        }
        out
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

fn redact_inline_secrets(s: &str) -> String {
    let mut out = Vec::new();
    for tok in s.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        let is_secret = (lower.starts_with("sk-")
            || lower.starts_with("sk-or-")
            || lower.starts_with("apikey_")
            || lower.starts_with("aiza")
            || lower.starts_with("ghp_")
            || lower.starts_with("aq."))
            && tok.len() >= 18;
        if is_secret {
            out.push("[REDACTED_KEY]");
        } else {
            out.push(tok);
        }
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets_and_formats_compact_memory() {
        let mut mem = ConversationMemory::default();
        mem.entries.push(ConversationEntry {
            user: redact_inline_secrets("save key sk-or-v1-1234567890abcdef123456"),
            assistant: "Saved.".into(),
            timestamp_ms: 1,
        });
        assert!(!mem.entries[0].user.contains("1234567890"));
        assert!(mem.entries[0].user.contains("[REDACTED_KEY]"));
        let block = mem.format_recent_block(5);
        assert!(block.contains("PERSISTENT CONVERSATION MEMORY"));
    }
}
