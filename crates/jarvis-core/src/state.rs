use crate::brain::BrainSummary;
use crate::config::{ActionMode, ProviderInfo, ProviderKind, VoiceLanguage};
use crate::history::SavedSession;
use crate::ink_motion::InkMotion;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IslandPhase {
    #[default]
    Ambient,
    Listening,
    Working,
    Yielded,
    Drawer,
    Answer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineStep {
    pub kind: String,
    pub detail: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub goal: String,
    pub status_line: String,
    pub answer_text: String,
    pub duration_ms: u64,
    pub provider_label: String,
    pub steps: Vec<TimelineStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingConfirmation {
    pub goal: String,
    pub risk_prob: f32,
    pub reason: String,
}

/// Dynamic on-screen vector/text annotation drawn on the click-through overlay (`annotate_screen`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenAnnotation {
    #[serde(default)]
    pub id: String,
    /// `circle | box | arrow | underline | text`
    pub kind: String,
    pub x: i32,
    pub y: i32,
    #[serde(default)]
    pub x2: i32,
    #[serde(default)]
    pub y2: i32,
    #[serde(default)]
    pub w: i32,
    #[serde(default)]
    pub h: i32,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub font_size: f32,
    #[serde(default)]
    pub bg_color: String,
    #[serde(default)]
    pub border_radius: f32,
    #[serde(default)]
    pub padding: f32,
    #[serde(default)]
    pub anchor: String,
    #[serde(default)]
    pub duration_ms: u64,
    /// Optional declarative 60 FPS `InkMotion` animation rendered inside a floating chalkboard card.
    #[serde(default)]
    pub motion: Option<InkMotion>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IslandSnapshot {
    pub phase: IslandPhase,
    pub action_mode: ActionMode,
    pub voice_language: VoiceLanguage,
    pub privacy_shield: bool,
    pub user_yield: bool,
    pub floating_notch: bool,
    #[serde(default)]
    pub voice_active: bool,
    #[serde(default)]
    pub live_mode_active: bool,
    /// True when Live Mode stays connected but microphone input is muted (Toggle or Push-to-Talk).
    #[serde(default)]
    pub live_mic_muted: bool,
    /// True when Antigravity / InkMotion is actively executing a background task during Live Mode.
    #[serde(default)]
    pub live_bg_active: bool,
    /// Real-time caption of the active background Antigravity task shown in Notch during Live Mode.
    #[serde(default)]
    pub live_bg_status: String,
    #[serde(default)]
    pub current_session_id: String,
    pub live_transcript: String,
    pub status_line: String,
    pub active_goal: String,
    pub answer_text: String,
    pub tier_badge: String,
    pub provider: ProviderKind,
    pub provider_status: String,
    /// Live remaining Direct Gemini API quota summary across all configured keys.
    #[serde(default)]
    pub api_quota_summary: String,
    pub providers: Vec<ProviderInfo>,
    pub waveform: [f32; 16],
    pub rms: f32,
    pub elapsed_secs: f32,
    pub input_draft: String,
    pub last_error: Option<String>,
    #[serde(default)]
    pub pending_confirmation: Option<PendingConfirmation>,
    pub timeline: Vec<TimelineStep>,
    #[serde(default)]
    pub history: Vec<RunRecord>,
    #[serde(default)]
    pub saved_sessions: Vec<SavedSession>,
    #[serde(default)]
    pub brain: BrainSummary,
    /// `"Off"` | `"Standby"` | `"Awake"` for Ambient Screen Watch.
    #[serde(default)]
    pub ambient_status: String,
    /// Whether YourJarvis is currently running with Administrator privileges.
    #[serde(default)]
    pub is_admin: bool,
    /// Last non-YourJarvis foreground window captured before opening Drawer/Studio.
    pub target_hwnd: isize,
}

impl Default for IslandSnapshot {
    fn default() -> Self {
        Self {
            phase: IslandPhase::Ambient,
            action_mode: ActionMode::Act,
            voice_language: VoiceLanguage::AzEn,
            privacy_shield: true,
            user_yield: true,
            floating_notch: false,
            voice_active: false,
            live_mode_active: false,
            live_mic_muted: false,
            live_bg_active: false,
            live_bg_status: String::new(),
            current_session_id: String::new(),
            live_transcript: String::new(),
            status_line: "Ready".into(),
            active_goal: String::new(),
            answer_text: String::new(),
            tier_badge: "DEC-2".into(),
            provider: ProviderKind::Antigravity,
            provider_status: "Checking providers…".into(),
            api_quota_summary: String::new(),
            providers: Vec::new(),
            waveform: [0.08; 16],
            rms: 0.0,
            elapsed_secs: 0.0,
            input_draft: String::new(),
            last_error: None,
            pending_confirmation: None,
            timeline: Vec::new(),
            history: Vec::new(),
            saved_sessions: Vec::new(),
            brain: BrainSummary::default(),
            ambient_status: "Off".into(),
            is_admin: false,
            target_hwnd: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub enum IslandCommand {
    ToggleVoice,
    ToggleLiveMode,
    ToggleLiveMicMute,
    StartPtt,
    ReleasePtt,
    OpenDrawer,
    OpenStudio,
    CloseToAmbient,
    SubmitText { text: String, target_hwnd: isize },
    ApprovePending,
    CancelPending,
    StopTask,
    NewSession,
    CycleActionMode,
    CycleLanguage,
    TogglePrivacyShield,
    ToggleFloatingNotch,
    UpdateConfig(crate::config::JarvisConfig),
    RefreshProviders,
    DeleteSavedSession(String),
    ClearAllHistory,
    LoadSavedSession(String),
    AddBrainFact(String),
    DeleteBrainFact(String),
    DeletePlaybookLesson { app: String, lesson: String },
    DeleteDirective(String),
    ClearBrainEpisodes,
    ClearAnnotations,
    RestartAsAdmin,
    Quit,
}

#[derive(Clone, Default)]
pub struct SharedIslandState {
    inner: Arc<RwLock<IslandSnapshot>>,
}

impl SharedIslandState {
    pub fn new(initial: IslandSnapshot) -> Self {
        Self {
            inner: Arc::new(RwLock::new(initial)),
        }
    }

    pub fn read(&self) -> IslandSnapshot {
        self.inner.read().clone()
    }

    pub fn update<F: FnOnce(&mut IslandSnapshot)>(&self, f: F) {
        f(&mut self.inner.write());
    }

    pub fn push_step(&self, kind: impl Into<String>, detail: impl Into<String>, duration_ms: u64) {
        self.update(|s| {
            s.timeline.push(TimelineStep {
                kind: kind.into(),
                detail: detail.into(),
                duration_ms,
            });
            if s.timeline.len() > 80 {
                let excess = s.timeline.len() - 80;
                s.timeline.drain(..excess);
            }
        });
    }
}
