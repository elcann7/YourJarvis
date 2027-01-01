pub mod dsp;
pub mod gemini_ws;
pub mod mic;
pub mod speaker;

pub use speaker::LiveSpeaker;

use anyhow::Result;
use jarvis_core::{
    IslandPhase, JarvisConfig, SharedIslandState, VoiceLanguage, VoiceMode,
    discover_gemini_credentials,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    Interim(String),
    Final(String),
    Error(String),
}

/// Manages microphone streaming and global Gemini Live Transcribe sessions across all 3 modes:
/// `PushToTalk` (0 ms commit on key release), `Toggle` (single shot with generous pause + 2nd F8
/// instant commit), and `Continuous` (hands-free VAD loop).
#[derive(Clone)]
pub struct VoiceController {
    listening: Arc<AtomicBool>,
    ptt_active: Arc<AtomicBool>,
    continuous_active: Arc<AtomicBool>,
    stop_tx: Arc<parking_lot::Mutex<Option<mpsc::UnboundedSender<()>>>>,
    release_tx: Arc<parking_lot::Mutex<Option<mpsc::UnboundedSender<()>>>>,
    state: SharedIslandState,
    event_tx: mpsc::UnboundedSender<VoiceEvent>,
}

impl VoiceController {
    pub fn new(state: SharedIslandState, event_tx: mpsc::UnboundedSender<VoiceEvent>) -> Self {
        Self {
            listening: Arc::new(AtomicBool::new(false)),
            ptt_active: Arc::new(AtomicBool::new(false)),
            continuous_active: Arc::new(AtomicBool::new(false)),
            stop_tx: Arc::new(parking_lot::Mutex::new(None)),
            release_tx: Arc::new(parking_lot::Mutex::new(None)),
            state,
            event_tx,
        }
    }

    pub fn is_listening(&self) -> bool {
        self.listening.load(Ordering::SeqCst)
    }

    pub fn is_ptt_active(&self) -> bool {
        self.ptt_active.load(Ordering::SeqCst)
    }

    /// Aborts any active voice capture immediately (without committing pending audio).
    pub fn stop(&self) {
        self.listening.store(false, Ordering::SeqCst);
        self.ptt_active.store(false, Ordering::SeqCst);
        self.continuous_active.store(false, Ordering::SeqCst);
        let _ = self.release_tx.lock().take();
        if let Some(tx) = self.stop_tx.lock().take() {
            let _ = tx.send(());
        }
        self.state.update(|s| {
            s.voice_active = false;
            s.waveform = [0.08; 16];
            s.rms = 0.0;
            if s.phase == IslandPhase::Listening {
                s.phase = IslandPhase::Ambient;
                s.status_line = "Ready".into();
            }
        });
    }

    /// Starts a Push-to-Talk recording session (auto-commits the instant [`Self::release_ptt`] fires).
    pub fn start_ptt(
        &self,
        cfg: &JarvisConfig,
        language: VoiceLanguage,
        rt: &tokio::runtime::Handle,
    ) -> Result<bool> {
        if self.is_listening() {
            return Ok(false);
        }
        self.start_session_inner(cfg, language, VoiceMode::PushToTalk, rt)
    }

    /// Signals Push-to-Talk key release so `gemini_ws` sends `activityEnd` with **0 ms** silence delay.
    pub fn release_ptt(&self) {
        if !self.ptt_active.swap(false, Ordering::SeqCst) {
            return;
        }
        if let Some(tx) = self.release_tx.lock().take() {
            let _ = tx.send(());
        }
    }

    /// Signals manual commit on a 2nd hotkey press in `Toggle` mode (flushes trailing audio and
    /// emits `VoiceEvent::Final` cleanly instead of discarding speech).
    fn commit_toggle(&self) {
        if let Some(tx) = self.release_tx.lock().take() {
            let _ = tx.send(());
        } else {
            // Already finalizing and user pressed hotkey again -> force stop cleanly.
            self.stop();
        }
    }

    pub fn toggle(
        &self,
        cfg: &JarvisConfig,
        language: VoiceLanguage,
        rt: &tokio::runtime::Handle,
    ) -> Result<bool> {
        if self.is_listening() {
            if self.is_ptt_active() {
                self.release_ptt();
            } else if self.continuous_active.load(Ordering::SeqCst) {
                self.stop();
            } else {
                self.commit_toggle();
            }
            return Ok(false);
        }
        let mode = match cfg.voice_mode {
            VoiceMode::PushToTalk => VoiceMode::Toggle, // clicking mic button toggles cleanly
            other => other,
        };
        self.start_session_inner(cfg, language, mode, rt)
    }

    fn start_session_inner(
        &self,
        cfg: &JarvisConfig,
        language: VoiceLanguage,
        mode: VoiceMode,
        rt: &tokio::runtime::Handle,
    ) -> Result<bool> {
        let (keys, vocab) = discover_gemini_credentials(cfg);
        if keys.is_empty() {
            let msg = "Set GEMINI_API_KEY in Novcept Studio to use Gemini Live voice".to_string();
            self.state.update(|s| {
                s.last_error = Some(msg.clone());
                s.status_line = "No Gemini API key".into();
            });
            let _ = self.event_tx.send(VoiceEvent::Error(msg));
            return Ok(false);
        }

        let is_ptt = mode == VoiceMode::PushToTalk;
        let continuous = mode == VoiceMode::Continuous;
        self.listening.store(true, Ordering::SeqCst);
        self.ptt_active.store(is_ptt, Ordering::SeqCst);
        self.continuous_active.store(continuous, Ordering::SeqCst);

        let (stop_tx, stop_rx) = mpsc::unbounded_channel();
        let (rel_tx, rel_rx) = mpsc::unbounded_channel();
        *self.stop_tx.lock() = Some(stop_tx);
        *self.release_tx.lock() = if !continuous { Some(rel_tx) } else { None };

        let state = self.state.clone();
        let event_tx = self.event_tx.clone();
        let listening_flag = Arc::clone(&self.listening);
        let ptt_flag = Arc::clone(&self.ptt_active);
        let continuous_flag = Arc::clone(&self.continuous_active);

        state.update(|s| {
            s.voice_active = true;
            if s.phase != IslandPhase::Working {
                s.phase = IslandPhase::Listening;
                s.status_line = match mode {
                    VoiceMode::PushToTalk => format!("PTT ({})", language.badge()),
                    VoiceMode::Continuous => format!("Voice Live ({})", language.badge()),
                    VoiceMode::Toggle => format!("Listening ({})", language.badge()),
                };
            }
            s.live_transcript.clear();
            s.last_error = None;
        });

        rt.spawn(async move {
            let res = gemini_ws::run_voice_session(
                keys,
                language,
                vocab,
                continuous,
                is_ptt,
                state.clone(),
                event_tx.clone(),
                listening_flag.clone(),
                stop_rx,
                rel_rx,
            )
            .await;

            listening_flag.store(false, Ordering::SeqCst);
            ptt_flag.store(false, Ordering::SeqCst);
            continuous_flag.store(false, Ordering::SeqCst);
            state.update(|s| {
                s.voice_active = false;
                s.waveform = [0.08; 16];
                s.rms = 0.0;
                if let Err(ref e) = res {
                    s.last_error = Some(format!("{e:#}"));
                    s.status_line = "Voice error".into();
                    if s.phase == IslandPhase::Listening {
                        s.phase = IslandPhase::Ambient;
                    }
                } else if s.phase == IslandPhase::Listening {
                    s.phase = IslandPhase::Ambient;
                    s.status_line = "Ready".into();
                }
            });
            if let Err(e) = res {
                let _ = event_tx.send(VoiceEvent::Error(format!("{e:#}")));
            }
        });

        Ok(true)
    }
}
