use std::collections::VecDeque;
use std::time::{Duration, Instant};

const MAX_RECENT_ACTIONS: usize = 6;
const DEFAULT_MAX_LOOP_STEPS: u32 = 40;
const STUCK_FRAME_LIMIT: u8 = 3;
const ANIMATION_CLEAR_GUARD_SECS: u64 = 7;

/// Tracks Live Mode's active overarching goal, recent action ledger, continuous visual loop
/// state (Skydive-style see->act->see loops for 2048/Monkeytype/multi-step UI), and accidental
/// animation-clear protection — preventing `slidingWindow` video frames from making Live 1
/// forget what the user originally asked 30–60 seconds ago!
#[derive(Debug)]
pub struct LiveWorkingMemory {
    active_goal: Option<String>,
    last_correction: Option<String>,
    recent_actions: VecDeque<String>,
    last_typed_tail: String,
    continuous_loop: bool,
    loop_goal: String,
    loop_steps: u32,
    max_loop_steps: u32,
    stuck_frames: u8,
    last_animation_started_at: Option<Instant>,
    user_asked_clear_animation: bool,
}

impl Default for LiveWorkingMemory {
    fn default() -> Self {
        Self {
            active_goal: None,
            last_correction: None,
            recent_actions: VecDeque::with_capacity(MAX_RECENT_ACTIONS + 1),
            last_typed_tail: String::new(),
            continuous_loop: false,
            loop_goal: String::new(),
            loop_steps: 0,
            max_loop_steps: DEFAULT_MAX_LOOP_STEPS,
            stuck_frames: 0,
            last_animation_started_at: None,
            user_asked_clear_animation: false,
        }
    }
}

impl LiveWorkingMemory {
    /// Updates working memory when a user voice/text utterance arrives.
    /// Automatically pauses any continuous visual loop on barge-in/stop cues, tracks explicit
    /// animation-clear intent, and keeps the overarching `active_goal` intact across short
    /// corrective follow-ups (e.g. "Edge yox, Operaya qayıt" or "Yeni not açsaydın").
    pub fn on_user_speech(&mut self, raw: &str) {
        let text = raw.trim();
        if text.is_empty() {
            return;
        }
        let low = text.to_ascii_lowercase();

        // Any user voice/text mentioning stop/pause/wait immediately halts autonomous looping.
        if is_stop_cue(&low) {
            self.stop_loop();
        }

        // Detect explicit user request to clear/close an on-screen animation.
        if is_clear_cue(&low) {
            self.user_asked_clear_animation = true;
        }

        // Tiny 1-word directional or acknowledgement utterances should NOT overwrite active_goal!
        if is_micro_utterance(&low) {
            return;
        }

        if is_corrective_followup(&low) && self.active_goal.is_some() {
            // Preserve the overarching goal (e.g. "Operada 2048 aç") while recording the latest
            // steering/correction (e.g. "Edge yox, Operaya qayıt") so the model chains BOTH!
            self.last_correction = Some(truncate_str(text, 90));
        } else if text.chars().count() >= 14 {
            self.active_goal = Some(truncate_str(text, 140));
            self.last_correction = None;
        }
    }

    /// Immediately pauses continuous looping on voice barge-in (`interrupted`).
    pub fn on_user_interrupt(&mut self) {
        self.stop_loop();
    }

    /// Enables Skydive-style continuous visual loop (`set_live_loop(active=true, goal)`).
    pub fn start_loop(&mut self, goal: &str) {
        let g = goal.trim();
        self.continuous_loop = true;
        self.loop_goal = if g.is_empty() {
            self.active_goal
                .clone()
                .unwrap_or_else(|| "Continue current task".into())
        } else {
            truncate_str(g, 120)
        };
        if !g.is_empty() {
            self.active_goal = Some(self.loop_goal.clone());
            self.last_correction = None;
        }
        self.loop_steps = 0;
        self.stuck_frames = 0;
    }

    /// Stops the continuous visual loop cleanly.
    pub fn stop_loop(&mut self) {
        self.continuous_loop = false;
        self.loop_steps = 0;
        self.stuck_frames = 0;
    }

    pub fn is_loop_active(&self) -> bool {
        self.continuous_loop
    }

    pub fn active_goal(&self) -> Option<&str> {
        self.active_goal.as_deref()
    }

    /// Marks that a 60 FPS animation has just started playing on screen, arming the 7-second
    /// anti-accidental-clear guard so Live 1 doesn't erase it before the user even sees it.
    pub fn on_animation_ready(&mut self) {
        self.last_animation_started_at = Some(Instant::now());
        self.user_asked_clear_animation = false;
    }

    /// Returns `true` if clearing screen annotations is allowed right now.
    pub fn can_clear_animation(&self) -> bool {
        if self.user_asked_clear_animation {
            return true;
        }
        match self.last_animation_started_at {
            Some(started) => started.elapsed() >= Duration::from_secs(ANIMATION_CLEAR_GUARD_SECS),
            None => true,
        }
    }

    pub fn clear_animation_guard(&mut self) {
        self.last_animation_started_at = None;
        self.user_asked_clear_animation = false;
    }

    /// Records the tail of recently typed text (prevents re-typing identical lines on Monkeytype).
    pub fn record_typed_text(&mut self, typed: &str) {
        let trimmed = typed.trim();
        if trimmed.is_empty() {
            return;
        }
        let chars: Vec<char> = trimmed.chars().collect();
        let start = chars.len().saturating_sub(60);
        self.last_typed_tail = chars[start..].iter().collect();
    }

    /// Records a completed tool step and evaluates continuous-loop safety brakes.
    /// Returns `Some(pause_warning)` if the loop hit a safety brake (3 unchanged frames or max cap).
    pub fn record_tool_step(
        &mut self,
        tool_name: &str,
        brief_detail: &str,
        screen_changed: Option<bool>,
    ) -> Option<String> {
        let entry = format!("{tool_name}({})", truncate_str(brief_detail, 36));
        if self.recent_actions.len() >= MAX_RECENT_ACTIONS {
            self.recent_actions.pop_front();
        }
        self.recent_actions.push_back(entry);

        if !self.continuous_loop || tool_name == "set_live_loop" {
            return None;
        }

        self.loop_steps = self.loop_steps.saturating_add(1);
        match screen_changed {
            Some(false) => {
                self.stuck_frames = self.stuck_frames.saturating_add(1);
            }
            Some(true) => {
                self.stuck_frames = 0;
            }
            None => {}
        }

        if self.stuck_frames >= STUCK_FRAME_LIMIT {
            self.stop_loop();
            return Some(
                "LOOP AUTO-PAUSED: screen did not change for 3 consecutive moves (possible Game Over or blocked direction). Inspect the screen and inform the user or try a different direction."
                    .into(),
            );
        }
        if self.loop_steps >= self.max_loop_steps {
            self.stop_loop();
            return Some(format!(
                "LOOP AUTO-PAUSED: reached {} autonomous steps. Give a brief 1-sentence progress update and ask if the user wants to continue.",
                self.max_loop_steps
            ));
        }
        None
    }

    /// Formats a super-compact working-memory footer appended to every `toolResponse`, ensuring
    /// Live 1 never forgets the overarching goal or stops after a partial 1st step.
    pub fn format_tool_state_suffix(
        &self,
        active_window: &str,
        auto_pause_note: Option<&str>,
    ) -> String {
        let mut parts = Vec::with_capacity(4);
        if let Some(goal) = &self.active_goal {
            if let Some(corr) = &self.last_correction {
                parts.push(format!("goal=\"{goal}\" + latest=\"{corr}\""));
            } else {
                parts.push(format!("goal=\"{goal}\""));
            }
        }
        if !active_window.trim().is_empty() {
            parts.push(format!("active_win=\"{}\"", truncate_str(active_window, 44)));
        }
        if !self.last_typed_tail.is_empty() {
            parts.push(format!("last_typed_tail=\"...{}\"", self.last_typed_tail));
        }
        if let Some(note) = auto_pause_note {
            parts.push(note.to_string());
        } else if self.continuous_loop {
            parts.push(format!(
                "LOOP ACTIVE ({}/{}) — fresh screen frame was JUST sent above; IMMEDIATELY call the NEXT move/tool without stopping or speaking!",
                self.loop_steps, self.max_loop_steps
            ));
        } else if self.active_goal.is_some() {
            parts.push(
                "Fresh screen frame sent above — if the full goal still has remaining steps, chain the next tool now; speak only when complete."
                    .into(),
            );
        }

        if parts.is_empty() {
            String::new()
        } else {
            format!("\n[LiveState: {}]", parts.join(" | "))
        }
    }
}

fn is_stop_cue(low: &str) -> bool {
    [
        "dayan", "dur", "stop", "saxla", "bəsdir", "besdir", "kifayət", "kifayet", "ləğv", "legv",
        "cancel", "bağla", "bagla",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

fn is_clear_cue(low: &str) -> bool {
    [
        "təmizlə", "temizle", "bağla", "bagla", "sil", "yığışdır", "yigisdir", "clear", "close",
        "hide", "gizlət", "gizlet",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

fn is_micro_utterance(low: &str) -> bool {
    let words: Vec<&str> = low.split_whitespace().collect();
    if words.is_empty() {
        return true;
    }
    if words.len() <= 2
        && words.iter().all(|w| {
            matches!(
                w.trim_matches(|c: char| !c.is_alphanumeric()),
                "hə" | "he"
                    | "bəli"
                    | "beli"
                    | "yox"
                    | "oldu"
                    | "yaxşı"
                    | "yaxsi"
                    | "ok"
                    | "okay"
                    | "sol"
                    | "sağ"
                    | "sag"
                    | "yuxarı"
                    | "yuxari"
                    | "aşağı"
                    | "asagi"
                    | "left"
                    | "right"
                    | "up"
                    | "down"
                    | "salam"
                    | "super"
                    | "əla"
                    | "ela"
                    | "gözlə"
                    | "gozle"
            )
        })
    {
        return true;
    }
    false
}

fn is_corrective_followup(low: &str) -> bool {
    [
        "yox,",
        "yox ",
        "deyil",
        "niyə",
        "niye",
        "qayıt",
        "qayit",
        "keç",
        "kec",
        "açsaydın",
        "acsaydin",
        "yazmalısan",
        "yazmalisan",
        "boşluq",
        "bosluq",
        "davam",
        "səhv",
        "sehv",
        "bunu bağla",
        "bunu bagla",
        "edge yox",
        "opera-da",
        "operada",
        "not edge",
        "instead",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_overarching_goal_across_short_corrections() {
        let mut mem = LiveWorkingMemory::default();
        mem.on_user_speech("Opera-da 2048 oyununu aç və oyna");
        assert_eq!(mem.active_goal(), Some("Opera-da 2048 oyununu aç və oyna"));

        // Short corrective follow-up should NOT erase the original 2048 goal!
        mem.on_user_speech("Edge yox, Opera-ya qayıt");
        assert_eq!(mem.active_goal(), Some("Opera-da 2048 oyununu aç və oyna"));
        let suffix = mem.format_tool_state_suffix("X - Opera", None);
        assert!(suffix.contains("Opera-da 2048"));
        assert!(suffix.contains("Edge yox, Opera-ya qayıt"));
    }

    #[test]
    fn continuous_loop_auto_pauses_after_three_unchanged_frames() {
        let mut mem = LiveWorkingMemory::default();
        mem.start_loop("Play 2048");
        assert!(mem.is_loop_active());
        assert!(mem.record_tool_step("hotkey", "left", Some(false)).is_none());
        assert!(mem.record_tool_step("hotkey", "left", Some(false)).is_none());
        let pause = mem.record_tool_step("hotkey", "left", Some(false));
        assert!(pause.is_some());
        assert!(!mem.is_loop_active());
    }

    #[test]
    fn continuous_loop_stops_on_user_interrupt_or_stop_cue() {
        let mut mem = LiveWorkingMemory::default();
        mem.start_loop("Play 2048");
        mem.on_user_speech("Dayan!");
        assert!(!mem.is_loop_active());

        mem.start_loop("Type Monkeytype");
        mem.on_user_interrupt();
        assert!(!mem.is_loop_active());
    }

    #[test]
    fn animation_clear_guard_blocks_premature_clear_until_user_asks() {
        let mut mem = LiveWorkingMemory::default();
        mem.on_animation_ready();
        assert!(!mem.can_clear_animation());

        mem.on_user_speech("Bağla ekranı təmizlə");
        assert!(mem.can_clear_animation());
    }
}
