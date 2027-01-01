use jarvis_core::JarvisConfig;
use serde_json::{Value, json};
use std::fs::{OpenOptions, metadata, rename};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MB auto-rotation cap

/// Structured JSONL logger for Novcept Live Mode (`%LOCALAPPDATA%\YourJarvis\live_log.jsonl`).
/// Records every user utterance, model reply, tool call, grounding method, duration, and error
/// so post-mortem debugging always has complete ground-truth visibility.
#[derive(Clone)]
pub struct LiveLogger {
    path: PathBuf,
    session_tag: String,
}

impl LiveLogger {
    pub fn new_session() -> Self {
        let path = JarvisConfig::data_dir().join("live_log.jsonl");
        let ts = unix_now_ms();
        Self {
            path,
            session_tag: format!("live-{ts}"),
        }
    }

    pub fn log_event(&self, event: &str, data: Value) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(meta) = metadata(&self.path)
            && meta.len() >= MAX_LOG_BYTES
        {
            let backup = self.path.with_extension("jsonl.prev");
            let _ = rename(&self.path, backup);
        }
        let line = json!({
            "ts_ms": unix_now_ms(),
            "session": self.session_tag,
            "event": event,
            "data": data,
        });
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = writeln!(f, "{line}");
        }
    }

    pub fn log_tool(&self, name: &str, args: &Value, result: &str, duration_ms: u64) {
        self.log_event(
            "tool",
            json!({
                "name": name,
                "args": args,
                "result": result,
                "duration_ms": duration_ms,
            }),
        );
    }

    pub fn log_text(&self, event: &str, text: &str) {
        let clean = text.trim();
        if clean.is_empty() {
            return;
        }
        self.log_event(event, json!({ "text": clean }));
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
