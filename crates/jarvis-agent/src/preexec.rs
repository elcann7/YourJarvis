//! Multi-Clause Mid-Speech Streaming Pre-Executor.
//!
//! Runs incrementally on live `interim` transcripts WHILE the user is still speaking so reversible
//! navigation steps (focusing/opening an app, switching to a known website/tab, snapping the active
//! window left/right/maximize) execute immediately without waiting for the entire sentence to end!
//!
//! Safety guarantees:
//! - Per-clause negation & destructive-verb rejection (`açma`, `bağla`, `sil`, `don't`, `close`, etc.)
//! - Non-Latin script guard (never triggers Latin heuristics on Cyrillic/Arabic/CJK)
//! - Deduplicated `fired_keys` per utterance so successive interim chunks never double-execute
//! - Emits a structured summary for the main Brain (`[ALREADY EXECUTED MID-SPEECH — DO NOT REPEAT]`)

use crate::tools::{
    current_non_self_foreground_hwnd, open_app, switch_to_tab_or_window,
    try_safe_mid_speech_preexec,
};
use jarvis_uia::fold_bilingual;
use std::collections::HashSet;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN, SW_MAXIMIZE, SW_RESTORE, SWP_NOZORDER,
    SetWindowPos, ShowWindow,
};

/// Reversible action parsed from a completed mid-speech clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafePreExecAction {
    /// Focus an already-open app or launch a known installed app (e.g. `"Opera"`, `"Paint"`).
    OpenOrFocusApp { key: String, app: String },
    /// Switch to an existing browser tab or open a verified well-known site URL.
    SwitchSite {
        key: String,
        target: String,
        url: &'static str,
    },
    /// Snap the active target window (`"left"`, `"right"`, or `"maximize"`).
    ArrangeWindow { key: String, layout: &'static str },
}

impl SafePreExecAction {
    pub fn dedup_key(&self) -> &str {
        match self {
            Self::OpenOrFocusApp { key, .. } => key,
            Self::SwitchSite { key, .. } => key,
            Self::ArrangeWindow { key, .. } => key,
        }
    }
}

/// Stateful per-utterance tracker so multiple safe clauses can fire sequentially mid-speech
/// without repeating any action.
#[derive(Debug, Default)]
pub struct MidSpeechPreExecSession {
    fired_keys: HashSet<String>,
    completed_descs: Vec<String>,
    last_hwnd: isize,
}

impl MidSpeechPreExecSession {
    pub fn reset(&mut self) {
        self.fired_keys.clear();
        self.completed_descs.clear();
        self.last_hwnd = 0;
    }

    pub fn last_target_hwnd(&self) -> isize {
        self.last_hwnd
    }

    /// Consumes the completed mid-speech summary to pass as a hint to the main Brain so it
    /// skips already-performed steps and only finishes the rest of the user's request.
    pub fn take_brain_hint(&mut self) -> Option<String> {
        let out = if self.completed_descs.is_empty() {
            None
        } else {
            Some(format!(
                "[ALREADY EXECUTED MID-SPEECH — DO NOT REPEAT THESE STEPS: {}]",
                self.completed_descs.join("; ")
            ))
        };
        self.reset();
        out
    }

    /// Evaluates the latest `interim` transcript string, executing any newly completed safe
    /// reversible clause(s) immediately and returning `(descriptions, updated_hwnd)`.
    pub fn process_interim(&mut self, interim: &str) -> Vec<(String, isize)> {
        let actions = parse_safe_clauses(interim);
        let mut results = Vec::new();

        for action in actions {
            let key = action.dedup_key().to_string();
            if !self.fired_keys.insert(key) {
                continue;
            }
            if let Some((desc, hwnd)) = execute_safe_action(&action, interim) {
                if hwnd != 0 {
                    self.last_hwnd = hwnd;
                }
                self.completed_descs.push(desc.clone());
                results.push((desc, hwnd));
            }
        }
        results
    }
}

const KNOWN_APPS: &[(&str, &[&str])] = &[
    ("Opera", &["opera", "operani", "operada", "operaya", "opera gx"]),
    ("Antigravity", &["antigravity", "antigravityni", "antigravityye"]),
    ("Notepad", &["notepad", "notepadi", "notepadda", "bloknot"]),
    ("Paint", &["paint", "painti", "paintde", "mspaint"]),
    ("Calculator", &["calculator", "kalkulyator", "hesab makinesi"]),
    ("WhatsApp", &["whatsapp", "whatsap", "vatsap", "watsap"]),
    ("Telegram", &["telegram", "telegrami"]),
    ("Discord", &["discord", "diskord"]),
    ("Spotify", &["spotify", "spotifay"]),
    ("Terminal", &["terminal", "terminali", "powershell", "cmd"]),
    ("Chrome", &["chrome", "xrom"]),
    ("VS Code", &["vscode", "vs code"]),
];

const KNOWN_SITES: &[(&str, &str, &[&str])] = &[
    ("YouTube", "https://www.youtube.com", &["youtube", "yutub", "youtubeda", "youtubea"]),
    ("X", "https://x.com", &["twitter", "x com", "xcom"]),
    ("ChatGPT", "https://chatgpt.com", &["chatgpt", "chat gpt"]),
    ("Monkeytype", "https://monkeytype.com", &["monkeytype", "monkey type"]),
    ("GitHub", "https://github.com", &["github", "githab"]),
    ("Gmail", "https://mail.google.com", &["gmail"]),
    ("Instagram", "https://www.instagram.com", &["instagram", "insta"]),
    ("Google", "https://www.google.com", &["google"]),
];

const BLOCKED_NEGATIONS: &[&str] = &[
    "acma", "etme", "eleme", "bagla", "baglama", "sil", "silme", "yox", "deyil", "dont", "not",
    "never", "close", "delete", "remove", "stop", "dayan", "saxla", "cancel", "kill", "quit",
    "gonder", "send", "paylas", "publish",
];

const OPEN_VERBS: &[&str] = &[
    "ac", "acin", "acaq", "acda", "acir", "kec", "kecek", "gir", "girek", "baslat", "open",
    "launch", "focus", "switch", "go",
];

/// Splits an interim utterance into safe clauses and extracts all reversible actions whose verb +
/// target are both complete. Pure function (100% unit-testable without Win32).
pub fn parse_safe_clauses(interim: &str) -> Vec<SafePreExecAction> {
    if interim.trim().is_empty() {
        return Vec::new();
    }
    // Reject non-Latin scripts cleanly.
    if interim
        .chars()
        .any(|c| c.is_alphabetic() && !is_latin_extended_char(c))
    {
        return Vec::new();
    }

    let folded = fold_bilingual(interim);
    // Split on punctuation or clause connectors (`sonra`, `ordan`, `ardinca`, `ve`, `then`, `and`).
    let normalized = folded
        .replace([',', '.', ';', '!', '?'], " | ")
        .replace(" sonra ", " | ")
        .replace(" ordan ", " | ")
        .replace(" oradan ", " | ")
        .replace(" ardinca ", " | ")
        .replace(" then ", " | ")
        .replace(" and ", " | ");

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for raw_clause in normalized.split('|') {
        let clause = raw_clause
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect::<String>();
        let words: Vec<&str> = clause.split_whitespace().collect();
        if words.len() < 2 {
            continue;
        }
        // Per-clause negation/destructive guard
        if words.iter().any(|w| BLOCKED_NEGATIONS.contains(w)) {
            continue;
        }

        let joined = format!(" {} ", words.join(" "));

        // 1) Window snap actions (`sağa qoy`, `sola qoy`, `tam ekran`, `to the right/left`)
        if words.iter().any(|w| matches!(*w, "qoy" | "cek" | "at" | "ver" | "snap" | "move" | "et" | "ele" | "right" | "left" | "maximize" | "fullscreen")) {
            if (joined.contains(" saga ") || joined.contains(" to the right ") || joined.contains(" snap right "))
                && seen.insert("arrange:right".to_string())
            {
                out.push(SafePreExecAction::ArrangeWindow {
                    key: "arrange:right".into(),
                    layout: "right",
                });
            } else if (joined.contains(" sola ") || joined.contains(" to the left ") || joined.contains(" snap left "))
                && seen.insert("arrange:left".to_string())
            {
                out.push(SafePreExecAction::ArrangeWindow {
                    key: "arrange:left".into(),
                    layout: "left",
                });
            } else if (joined.contains(" tam ekran ") || joined.contains(" full screen ") || joined.contains(" fullscreen "))
                && seen.insert("arrange:maximize".to_string())
            {
                out.push(SafePreExecAction::ArrangeWindow {
                    key: "arrange:maximize".into(),
                    layout: "maximize",
                });
            }
        }

        // 2) Open / focus / switch actions (require explicit open/switch verb in this clause!)
        let has_open_verb = words.iter().any(|w| OPEN_VERBS.contains(w));
        if !has_open_verb {
            continue;
        }

        // Check known apps first
        for &(canonical, aliases) in KNOWN_APPS {
            let matched = aliases.iter().any(|a| {
                if a.contains(' ') {
                    joined.contains(&format!(" {a} "))
                } else {
                    words.iter().any(|w| *w == *a || (a.len() >= 5 && w.starts_with(a)))
                }
            });
            if matched {
                let key = format!("app:{}", canonical.to_ascii_lowercase());
                if seen.insert(key.clone()) {
                    out.push(SafePreExecAction::OpenOrFocusApp {
                        key,
                        app: canonical.to_string(),
                    });
                }
            }
        }

        // Check known websites/tabs
        for &(target, url, aliases) in KNOWN_SITES {
            let matched = aliases.iter().any(|a| {
                if a.contains(' ') {
                    joined.contains(&format!(" {a} "))
                } else {
                    words.iter().any(|w| *w == *a || (a.len() >= 5 && w.starts_with(a)))
                }
            });
            if matched {
                let key = format!("site:{}", target.to_ascii_lowercase());
                if seen.insert(key.clone()) {
                    out.push(SafePreExecAction::SwitchSite {
                        key,
                        target: target.to_string(),
                        url,
                    });
                }
            }
        }
    }

    out
}

fn execute_safe_action(action: &SafePreExecAction, raw_interim: &str) -> Option<(String, isize)> {
    match action {
        SafePreExecAction::OpenOrFocusApp { app, .. } => {
            // Try fast open-window focus first, then full installed-app launch if not open!
            if let Some(hit) = try_safe_mid_speech_preexec(raw_interim) {
                return Some(hit);
            }
            if let Ok(desc) = open_app(app) {
                let hwnd = current_non_self_foreground_hwnd().unwrap_or(0);
                return Some((format!("Mid-speech opened {app} ({desc})"), hwnd));
            }
            None
        }
        SafePreExecAction::SwitchSite { target, url, .. } => {
            if let Ok((desc, hwnd_opt)) = switch_to_tab_or_window(target, Some(url)) {
                let hwnd = hwnd_opt
                    .or_else(current_non_self_foreground_hwnd)
                    .unwrap_or(0);
                return Some((format!("Mid-speech switched to {target} ({desc})"), hwnd));
            }
            None
        }
        SafePreExecAction::ArrangeWindow { layout, .. } => {
            let hwnd_raw = current_non_self_foreground_hwnd()?;
            let hwnd = HWND(hwnd_raw as *mut _);
            unsafe {
                let sw = GetSystemMetrics(SM_CXSCREEN).max(1280);
                let sh = GetSystemMetrics(SM_CYSCREEN).max(720);
                let work_h = sh - 48;
                match *layout {
                    "left" => {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetWindowPos(hwnd, None, 0, 0, sw / 2, work_h, SWP_NOZORDER);
                    }
                    "right" => {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetWindowPos(hwnd, None, sw / 2, 0, sw / 2, work_h, SWP_NOZORDER);
                    }
                    "maximize" => {
                        let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                    }
                    _ => return None,
                }
            }
            Some((format!("Mid-speech arranged window ({layout})"), hwnd_raw))
        }
    }
}

fn is_latin_extended_char(c: char) -> bool {
    matches!(
        c as u32,
        0x0041..=0x005A
            | 0x0061..=0x007A
            | 0x00C0..=0x024F
            | 0x1E00..=0x1EFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_clause_azerbaijani_sentence_incrementally() {
        // Step 1: user is halfway through speaking!
        let a1 = parse_safe_clauses("Operanı açaq");
        assert_eq!(a1.len(), 1);
        assert_eq!(a1[0].dedup_key(), "app:opera");

        // Step 2: user continues speaking without stopping!
        let a2 = parse_safe_clauses("Operanı açaq, ordan YouTube-a gir, sağa qoy");
        let keys: Vec<&str> = a2.iter().map(|a| a.dedup_key()).collect();
        assert_eq!(keys, vec!["app:opera", "site:youtube", "arrange:right"]);
    }

    #[test]
    fn blocks_negations_and_destructive_clauses() {
        assert!(parse_safe_clauses("Operanı açma").is_empty());
        assert!(parse_safe_clauses("YouTube-u bağla").is_empty());
        assert!(parse_safe_clauses("WhatsApp-da mesaj göndər").is_empty());
        assert!(parse_safe_clauses("faylı sil").is_empty());
    }

    #[test]
    fn multi_clause_allows_safe_clause_while_ignoring_blocked_second_clause() {
        let acts = parse_safe_clauses("Operanı aç, sonra Notepad-i bağla");
        let keys: Vec<&str> = acts.iter().map(|a| a.dedup_key()).collect();
        assert_eq!(keys, vec!["app:opera"]);
    }
}
