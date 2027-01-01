use serde::Deserialize;
use std::collections::HashSet;

const EMBEDDED_COMMANDS_TOML: &str = include_str!("../../../locales/commands.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflexIntent {
    Stop,
    Hold,
    ConfirmYes,
    ConfirmNo,
}

#[derive(Debug, Deserialize)]
struct PhraseBucket {
    phrases: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct CommandsFile {
    stop: PhraseBucket,
    hold: PhraseBucket,
    confirm_yes: PhraseBucket,
    confirm_no: PhraseBucket,
}

/// Table-driven zero-latency multilingual reflex recognizer.
#[derive(Debug, Clone)]
pub struct ReflexMatcher {
    stop: HashSet<String>,
    hold: HashSet<String>,
    confirm_yes: HashSet<String>,
    confirm_no: HashSet<String>,
}

impl Default for ReflexMatcher {
    fn default() -> Self {
        Self::from_embedded()
    }
}

impl ReflexMatcher {
    pub fn from_embedded() -> Self {
        let parsed: CommandsFile =
            toml::from_str(EMBEDDED_COMMANDS_TOML).expect("valid embedded locales/commands.toml");
        Self::from_file(parsed)
    }

    fn from_file(f: CommandsFile) -> Self {
        let norm = |list: Vec<String>| -> HashSet<String> {
            list.into_iter().map(|s| normalize(&s)).collect()
        };
        Self {
            stop: norm(f.stop.phrases),
            hold: norm(f.hold.phrases),
            confirm_yes: norm(f.confirm_yes.phrases),
            confirm_no: norm(f.confirm_no.phrases),
        }
    }

    pub fn classify(&self, utterance: &str) -> Option<ReflexIntent> {
        let clean = normalize(utterance);
        if clean.is_empty() {
            return None;
        }
        if self.stop.contains(&clean) {
            return Some(ReflexIntent::Stop);
        }
        if self.hold.contains(&clean) {
            return Some(ReflexIntent::Hold);
        }
        if self.confirm_yes.contains(&clean) {
            return Some(ReflexIntent::ConfirmYes);
        }
        if self.confirm_no.contains(&clean) {
            return Some(ReflexIntent::ConfirmNo);
        }
        None
    }
}

fn normalize(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_multilingual_reflexes() {
        let m = ReflexMatcher::from_embedded();
        assert_eq!(m.classify("Dayan!"), Some(ReflexIntent::Stop));
        assert_eq!(m.classify("saxla."), Some(ReflexIntent::Stop));
        assert_eq!(m.classify("Stop now"), Some(ReflexIntent::Stop));
        assert_eq!(m.classify("Gözlə,"), Some(ReflexIntent::Hold));
        assert_eq!(m.classify("Bəli!"), Some(ReflexIntent::ConfirmYes));
        assert_eq!(m.classify("Xeyr"), Some(ReflexIntent::ConfirmNo));
        assert_eq!(m.classify("Spotify aç və musiqi qoş"), None);
    }
}
