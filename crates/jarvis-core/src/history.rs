use crate::config::JarvisConfig;
use crate::state::RunRecord;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_SAVED_SESSIONS: usize = 50;

/// One persisted conversation session stored in `%LOCALAPPDATA%\YourJarvis\history.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    pub id: String,
    pub started_at: String,
    pub updated_at: String,
    pub title: String,
    pub runs: Vec<RunRecord>,
}

/// Persistent session archive backed by a lightweight JSON file in `%LOCALAPPDATA%\YourJarvis`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionArchive {
    #[serde(default)]
    pub sessions: Vec<SavedSession>,
}

impl SessionArchive {
    pub fn archive_path() -> PathBuf {
        JarvisConfig::data_dir().join("history.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::archive_path())
    }

    pub fn load_from(path: &PathBuf) -> Self {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(parsed) = serde_json::from_str::<Self>(&raw)
        {
            return parsed;
        }
        Self::default()
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::archive_path())
    }

    pub fn save_to(&self, path: &PathBuf) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)?;
        std::fs::write(path, body)?;
        Ok(())
    }

    /// Generates a lightweight unique session ID using current wall-clock millis.
    pub fn new_session_id() -> String {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        format!("sess-{ms}")
    }

    /// Formats a clean human-readable local timestamp (`YYYY-MM-DD HH:MM`) using system time.
    pub fn timestamp_now() -> String {
        chrono_free_local_timestamp()
    }

    /// Appends `run` to session `session_id` (creating the session if needed), moves it to the
    /// front (newest first), caps to `MAX_SAVED_SESSIONS`, and persists to disk.
    pub fn record_run(&mut self, session_id: &str, run: RunRecord) {
        let now = Self::timestamp_now();
        if let Some(pos) = self.sessions.iter().position(|s| s.id == session_id) {
            let mut existing = self.sessions.remove(pos);
            if existing.title.is_empty() {
                existing.title = truncate_title(&run.goal, 64);
            }
            existing.updated_at = now;
            existing.runs.push(run);
            if existing.runs.len() > 40 {
                let excess = existing.runs.len() - 40;
                existing.runs.drain(..excess);
            }
            self.sessions.insert(0, existing);
        } else {
            let title = truncate_title(&run.goal, 64);
            self.sessions.insert(
                0,
                SavedSession {
                    id: session_id.to_string(),
                    started_at: now.clone(),
                    updated_at: now,
                    title,
                    runs: vec![run],
                },
            );
        }
        if self.sessions.len() > MAX_SAVED_SESSIONS {
            self.sessions.truncate(MAX_SAVED_SESSIONS);
        }
    }

    pub fn delete_session(&mut self, session_id: &str) -> bool {
        let before = self.sessions.len();
        self.sessions.retain(|s| s.id != session_id);
        self.sessions.len() != before
    }

    pub fn clear_all(&mut self) {
        self.sessions.clear();
    }

    pub fn find_session(&self, session_id: &str) -> Option<&SavedSession> {
        self.sessions.iter().find(|s| s.id == session_id)
    }
}

fn truncate_title(s: &str, max_chars: usize) -> String {
    let single_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = single_line.chars().take(max_chars).collect();
    if single_line.chars().count() > max_chars {
        out.push('…');
    }
    if out.is_empty() {
        "Untitled session".into()
    } else {
        out
    }
}

fn chrono_free_local_timestamp() -> String {
    // Pure-Rust civil date/time (UTC) from SystemTime — zero OS/external crate dependencies.
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;

    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TimelineStep;

    #[test]
    fn session_archive_round_trip_upsert_and_delete() {
        let tmp = std::env::temp_dir().join(format!(
            "yourjarvis-history-test-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);

        let mut arc = SessionArchive::default();
        let run1 = RunRecord {
            goal: "Open Notepad and write hello".into(),
            status_line: "Done · 4.2s".into(),
            answer_text: "Wrote hello in Notepad.".into(),
            duration_ms: 4200,
            provider_label: "Antigravity · gemini-helium".into(),
            steps: vec![TimelineStep {
                kind: "OpenApp".into(),
                detail: "Launched Notepad".into(),
                duration_ms: 12,
            }],
        };
        arc.record_run("sess-1", run1.clone());
        arc.record_run("sess-2", run1);
        assert_eq!(arc.sessions.len(), 2);
        assert_eq!(arc.sessions[0].id, "sess-2");

        arc.save_to(&tmp).expect("save history");
        let loaded = SessionArchive::load_from(&tmp);
        assert_eq!(loaded.sessions.len(), 2);
        assert_eq!(loaded.sessions[0].id, "sess-2");

        let mut loaded = loaded;
        assert!(loaded.delete_session("sess-2"));
        assert_eq!(loaded.sessions.len(), 1);
        loaded.clear_all();
        assert!(loaded.sessions.is_empty());

        let _ = std::fs::remove_file(&tmp);
    }
}
