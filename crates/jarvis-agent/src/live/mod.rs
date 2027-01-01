pub mod brain;
pub mod grounding;
pub mod interactions;
pub mod logger;
pub mod memory;
pub mod protocol;
pub mod shell;
pub mod tools;
pub mod windows;

use crate::orchestrator::JarvisOrchestrator;
use crate::preexec::MidSpeechPreExecSession;
use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use grounding::GroundingCache;
use interactions::{DuplexEnd, run_duplex_session};
use jarvis_core::{
    IslandPhase, JarvisConfig, LiveEngine, SharedIslandState, VoiceMode,
    discover_gemini_credentials, discover_typesafe_key,
};
use jarvis_decisions::JevClient;
use jarvis_vision::{
    LumaThumb, capture_luma_thumb, capture_region_rgb, compare_thumbs,
    enumerate_sensitive_window_rects, primary_screen_rect, redact_rects_in_image,
};
use jarvis_voice::LiveSpeaker;
use jarvis_voice::mic::start_mic_16k;
use logger::LiveLogger;
use memory::LiveWorkingMemory;
use parking_lot::Mutex;
use protocol::{LIVE_WS_ENDPOINT, build_live_setup_payload};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tools::{LiveToolContext, execute_live_tool, truncate_chars};
use windows::{current_foreground_summary, resolve_real_desktop_dir};

enum SessionEnd {
    UserStopped,
    ShouldReconnect(String),
    Fatal(anyhow::Error),
}

/// Real-time bidirectional voice + adaptive screen vision + millimeter desktop hands
/// + 60 FPS `InkMotion` animations + `Novcept Brain` (`Embedding 2`) memory + Antigravity deep-task
/// bridge powered by `models/gemini-live-1` (`thinkingLevel: LOW`, `NON_BLOCKING`, 60-min slidingWindow).
#[derive(Clone)]
pub struct LiveModeController {
    active: Arc<AtomicBool>,
    mic_muted: Arc<AtomicBool>,
    stop_tx: Arc<Mutex<Option<mpsc::UnboundedSender<()>>>>,
    text_tx: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
    mute_tx: Arc<Mutex<Option<mpsc::UnboundedSender<bool>>>>,
    state: SharedIslandState,
    cfg: Arc<Mutex<JarvisConfig>>,
    orchestrator: JarvisOrchestrator,
    on_wake: Arc<dyn Fn() + Send + Sync>,
    on_show_studio: Arc<dyn Fn() + Send + Sync>,
}

impl LiveModeController {
    pub fn new(
        state: SharedIslandState,
        cfg: Arc<Mutex<JarvisConfig>>,
        orchestrator: JarvisOrchestrator,
        on_wake: impl Fn() + Send + Sync + 'static,
        on_show_studio: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            active: Arc::new(AtomicBool::new(false)),
            mic_muted: Arc::new(AtomicBool::new(false)),
            stop_tx: Arc::new(Mutex::new(None)),
            text_tx: Arc::new(Mutex::new(None)),
            mute_tx: Arc::new(Mutex::new(None)),
            state,
            cfg,
            orchestrator,
            on_wake: Arc::new(on_wake),
            on_show_studio: Arc::new(on_show_studio),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub fn is_mic_muted(&self) -> bool {
        self.mic_muted.load(Ordering::SeqCst)
    }

    /// Mutes or unmutes microphone streaming while keeping the Gemini Live 1 session connected!
    /// Transitioning `unmuted -> muted` immediately sends `audioStreamEnd: true` for 0 ms commit.
    pub fn set_mic_muted(&self, muted: bool) {
        if !self.is_active() {
            return;
        }
        let prev = self.mic_muted.swap(muted, Ordering::SeqCst);
        if prev != muted
            && let Some(tx) = self.mute_tx.lock().as_ref()
        {
            let _ = tx.send(muted);
        }
        self.state.update(|s| {
            s.live_mic_muted = muted;
            if muted {
                s.waveform = [0.06; 16];
                s.rms = 0.0;
                if !s.live_bg_active {
                    s.status_line = "Live · Muted".into();
                }
            } else if !s.live_bg_active {
                s.status_line = "Live · Listening".into();
            }
        });
        (self.on_wake)();
    }

    /// Toggles Live Mode microphone mute on/off without closing the Live session.
    pub fn toggle_mic_mute(&self) -> bool {
        let next = !self.is_mic_muted();
        self.set_mic_muted(next);
        next
    }

    /// Sends a typed mid-session text turn directly into the active `Gemini Live 1` session.
    pub fn send_text(&self, text: impl Into<String>) -> bool {
        let trimmed = text.into().trim().to_string();
        if trimmed.is_empty() || !self.is_active() {
            return false;
        }
        if let Some(tx) = self.text_tx.lock().as_ref() {
            return tx.send(trimmed).is_ok();
        }
        false
    }

    /// Toggles real-time `Live Mode` ON or OFF. Returns `Ok(true)` if started, `Ok(false)` if stopped.
    pub fn toggle(&self, rt: &tokio::runtime::Handle) -> Result<bool> {
        if self.is_active() {
            self.stop();
            return Ok(false);
        }
        self.start(rt)?;
        Ok(true)
    }

    /// Immediately terminates an active Live Mode session, releasing mic, speaker, and WebSocket.
    pub fn stop(&self) {
        let was_active = self.active.swap(false, Ordering::SeqCst);
        self.mic_muted.store(false, Ordering::SeqCst);
        let _ = self.text_tx.lock().take();
        let _ = self.mute_tx.lock().take();
        if let Some(tx) = self.stop_tx.lock().take() {
            let _ = tx.send(());
        }
        if was_active || self.state.read().live_mode_active {
            self.orchestrator.live_cancel_deep_task();
            self.state.update(|s| {
                s.live_mode_active = false;
                s.live_mic_muted = false;
                s.live_bg_active = false;
                s.live_bg_status.clear();
                s.voice_active = false;
                s.waveform = [0.08; 16];
                s.rms = 0.0;
                s.live_transcript.clear();
                if matches!(s.phase, IslandPhase::Listening | IslandPhase::Working) {
                    s.phase = IslandPhase::Ambient;
                    s.status_line = "Ready".into();
                }
            });
            (self.on_wake)();
        }
    }

    /// Starts a live `Gemini Live 1` bidirectional audio + adaptive screen vision session.
    pub fn start(&self, rt: &tokio::runtime::Handle) -> Result<()> {
        if self.active.swap(true, Ordering::SeqCst) {
            return Ok(());
        }

        let cfg_snap = self.cfg.lock().clone();
        let (keys, _) = discover_gemini_credentials(&cfg_snap);
        let Some(api_key) = keys.into_iter().next() else {
            self.active.store(false, Ordering::SeqCst);
            let msg = "Gemini API açarı tapılmadı — Live Mode üçün Studio -> Providers hissəsindən Gemini API açarı əlavə et.";
            self.state.update(|s| {
                s.live_mode_active = false;
                s.last_error = Some(msg.into());
            });
            (self.on_wake)();
            return Err(anyhow!("{msg}"));
        };

        let start_muted = cfg_snap.voice_mode == VoiceMode::PushToTalk;
        self.mic_muted.store(start_muted, Ordering::SeqCst);

        let (stop_tx, mut stop_rx) = mpsc::unbounded_channel::<()>();
        let (text_tx, mut text_rx) = mpsc::unbounded_channel::<String>();
        let (mute_tx, mut mute_rx) = mpsc::unbounded_channel::<bool>();
        *self.stop_tx.lock() = Some(stop_tx);
        *self.text_tx.lock() = Some(text_tx);
        *self.mute_tx.lock() = Some(mute_tx);

        self.state.update(|s| {
            s.live_mode_active = true;
            s.live_mic_muted = start_muted;
            s.live_bg_active = false;
            s.live_bg_status.clear();
            s.voice_active = true;
            s.phase = IslandPhase::Listening;
            s.status_line = "Live · Connecting…".into();
            s.live_transcript.clear();
            s.last_error = None;
            s.timeline.clear();
        });
        let engine = cfg_snap.live_engine;
        let connect_note = match engine {
            LiveEngine::Duplex1 => {
                "Connecting to Gemini Live Duplex 1 (medium thinking · full-duplex Live Interactions)…"
            }
            LiveEngine::Live1Lite => {
                "Connecting to Gemini Live 1 Lite (safe mini-helper + unified deep executor)…"
            }
        };
        self.state.push_step("Live", connect_note, 0);
        (self.on_wake)();

        let active_flag = Arc::clone(&self.active);
        let mic_muted_flag = Arc::clone(&self.mic_muted);
        let stop_slot = Arc::clone(&self.stop_tx);
        let text_slot = Arc::clone(&self.text_tx);
        let mute_slot = Arc::clone(&self.mute_tx);
        let state = self.state.clone();
        let cfg_arc = Arc::clone(&self.cfg);
        let orch = self.orchestrator.clone();
        let on_wake = Arc::clone(&self.on_wake);
        let on_show_studio = Arc::clone(&self.on_show_studio);

        rt.spawn(async move {
            let logger = LiveLogger::new_session();
            let mut reconnects_left: u8 = 1; // At most 1 automatic reconnect (never burns RPD in a loop!)
            let mut final_err: Option<anyhow::Error> = None;

            if engine == LiveEngine::Duplex1 {
                match run_duplex_session(
                    &api_key,
                    &cfg_snap,
                    Arc::clone(&cfg_arc),
                    state.clone(),
                    orch.clone(),
                    Arc::clone(&on_wake),
                    Arc::clone(&on_show_studio),
                    Arc::clone(&mic_muted_flag),
                    &logger,
                    &mut stop_rx,
                    &mut text_rx,
                    &mut mute_rx,
                )
                .await
                {
                    DuplexEnd::UserStopped => {}
                    DuplexEnd::Fatal(e) => final_err = Some(e),
                }
            } else {
                loop {
                    let end = run_live_session_once(
                        &api_key,
                        cfg_snap.clone(),
                        Arc::clone(&cfg_arc),
                        orch.clone(),
                        state.clone(),
                        Arc::clone(&on_wake),
                        Arc::clone(&on_show_studio),
                        Arc::clone(&mic_muted_flag),
                        &logger,
                        &mut stop_rx,
                        &mut text_rx,
                        &mut mute_rx,
                    )
                    .await;

                    match end {
                        SessionEnd::UserStopped => break,
                        SessionEnd::ShouldReconnect(reason)
                            if reconnects_left > 0 && active_flag.load(Ordering::Acquire) =>
                        {
                            reconnects_left -= 1;
                            logger.log_event("reconnect", json!({ "reason": reason }));
                            state.push_step("Live", format!("Reconnecting once ({reason})…"), 0);
                            state.update(|s| {
                                s.phase = IslandPhase::Listening;
                                s.status_line = "Live · Reconnecting…".into();
                            });
                            (on_wake)();
                            tokio::time::sleep(Duration::from_millis(600)).await;
                        }
                        SessionEnd::ShouldReconnect(reason) => {
                            final_err = Some(anyhow!("Live sessiyası kəsildi ({reason})"));
                            break;
                        }
                        SessionEnd::Fatal(e) => {
                            final_err = Some(e);
                            break;
                        }
                    }
                }
            }

            active_flag.store(false, Ordering::SeqCst);
            mic_muted_flag.store(false, Ordering::SeqCst);
            let _ = stop_slot.lock().take();
            let _ = text_slot.lock().take();
            let _ = mute_slot.lock().take();

            match final_err {
                None => {
                    logger.log_event("disconnect", json!({ "clean": true }));
                    state.update(|s| {
                        s.live_mode_active = false;
                        s.live_mic_muted = false;
                        s.live_bg_active = false;
                        s.live_bg_status.clear();
                        s.voice_active = false;
                        s.waveform = [0.08; 16];
                        s.rms = 0.0;
                        if matches!(s.phase, IslandPhase::Listening | IslandPhase::Working) {
                            s.phase = IslandPhase::Ambient;
                            s.status_line = "Ready".into();
                        }
                    });
                }
                Some(err) => {
                    let msg = format!("{err:#}");
                    tracing::warn!("Gemini Live 1 session ended with error: {msg}");
                    logger.log_event("error", json!({ "message": msg }));
                    state.push_step("Error", &msg, 0);
                    state.update(|s| {
                        s.live_mode_active = false;
                        s.live_mic_muted = false;
                        s.live_bg_active = false;
                        s.live_bg_status.clear();
                        s.voice_active = false;
                        s.waveform = [0.08; 16];
                        s.rms = 0.0;
                        s.last_error = Some(msg);
                        s.phase = IslandPhase::Ambient;
                        s.status_line = "Ready".into();
                    });
                }
            }
            (on_wake)();
        });

        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_live_session_once(
    api_key: &str,
    initial_cfg: JarvisConfig,
    cfg_arc: Arc<Mutex<JarvisConfig>>,
    orchestrator: JarvisOrchestrator,
    state: SharedIslandState,
    on_wake: Arc<dyn Fn() + Send + Sync>,
    on_show_studio: Arc<dyn Fn() + Send + Sync>,
    mic_muted: Arc<AtomicBool>,
    logger: &LiveLogger,
    stop_rx: &mut mpsc::UnboundedReceiver<()>,
    text_rx: &mut mpsc::UnboundedReceiver<String>,
    mute_rx: &mut mpsc::UnboundedReceiver<bool>,
) -> SessionEnd {
    let url = format!("{LIVE_WS_ENDPOINT}?key={api_key}");
    let ws_stream = match connect_async(&url)
        .await
        .context("Gemini Live 1 WebSocket bağlantısı alınmadı")
    {
        Ok((s, _)) => s,
        Err(e) => return SessionEnd::Fatal(e),
    };
    let (mut ws_sink, mut ws_read) = ws_stream.split();

    let screen = primary_screen_rect();
    let jev_client = discover_typesafe_key(&initial_cfg)
        .and_then(|k| JevClient::new(k).ok())
        .map(Arc::new);
    let memory_block = orchestrator.live_memory_bootstrap_block();
    let desktop_dir = resolve_real_desktop_dir();
    let setup_payload = build_live_setup_payload(
        screen.width,
        screen.height,
        initial_cfg.voice_language,
        jev_client.is_some(),
        &desktop_dir,
        &memory_block,
    );

    if let Err(e) = ws_sink
        .send(Message::Text(setup_payload.to_string().into()))
        .await
        .context("Live setup paketi göndərilmədi")
    {
        return SessionEnd::Fatal(e);
    }

    let speaker = match LiveSpeaker::start().context("LiveSpeaker audio çıxışı başlamadı") {
        Ok(s) => s,
        Err(e) => return SessionEnd::Fatal(e),
    };
    let (_mic_guard, mut mic_rx) = match start_mic_16k().context("Mikrofon başlatılmadı") {
        Ok(pair) => pair,
        Err(e) => {
            speaker.stop();
            return SessionEnd::Fatal(e);
        }
    };

    let (out_tx, mut out_rx) = mpsc::channel::<String>(128);
    let writer_task = tokio::spawn(async move {
        while let Some(json_text) = out_rx.recv().await {
            if ws_sink.send(Message::Text(json_text.into())).await.is_err() {
                break;
            }
        }
        let _ = ws_sink.close().await;
    });

    let setup_ready = Arc::new(AtomicBool::new(false));
    let setup_notify = Arc::new(Notify::new());
    let frame_poke = Arc::new(Notify::new());
    let session_alive = Arc::new(AtomicBool::new(true));
    let request_stop_live = Arc::new(AtomicBool::new(false));
    let grounding_cache = GroundingCache::default();
    let working_memory = Arc::new(Mutex::new(LiveWorkingMemory::default()));
    let shared_last_frame_sent = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(10)));
    let shared_last_thumb = Arc::new(Mutex::new(None::<LumaThumb>));

    // Task A: Live 16 kHz microphone streamer with mute/PTT gating + speaker-echo tail (220ms).
    let mic_tx = out_tx.clone();
    let mic_state = state.clone();
    let mic_wake = Arc::clone(&on_wake);
    let mic_speaker = speaker.clone();
    let mic_alive = Arc::clone(&session_alive);
    let mic_ready = Arc::clone(&setup_ready);
    let mic_muted_bg = Arc::clone(&mic_muted);
    let mic_task = tokio::spawn(async move {
        let mut last_wave_wake = Instant::now();
        let mut last_speaker_active = Instant::now() - Duration::from_secs(5);
        while let Some(chunk) = mic_rx.recv().await {
            if !mic_alive.load(Ordering::Acquire) {
                break;
            }
            if !mic_ready.load(Ordering::Acquire) {
                continue;
            }
            // When Live Mic is muted (Toggle or Push-to-Talk released), drop ALL WO Mic audio
            // so background room/keyboard noise never leaks to Gemini! (Adaptive video keepalive
            // every 4s keeps the BidiGenerateContent session alive indefinitely.)
            if mic_muted_bg.load(Ordering::Acquire) {
                continue;
            }
            if mic_speaker.is_playing() {
                last_speaker_active = Instant::now();
            }
            let in_echo_window = last_speaker_active.elapsed() < Duration::from_millis(220);

            // Suppress laptop speaker acoustic bleed while still letting close-range human voice
            // (rms >= 0.058) punch right through for instant barge-in!
            let effective_pcm = if in_echo_window && chunk.rms < 0.058 {
                attenuate_pcm16_le(&chunk.pcm16_le, 0.14)
            } else {
                chunk.pcm16_le
            };

            let b64 = base64::engine::general_purpose::STANDARD.encode(&effective_pcm);
            let msg = json!({
                "realtimeInput": {
                    "audio": {
                        "data": b64,
                        "mimeType": "audio/pcm;rate=16000"
                    }
                }
            });
            let _ = mic_tx.try_send(msg.to_string());

            let norm = (chunk.rms * 7.5).clamp(0.06, 1.0);
            mic_state.update(|s| {
                s.rms = norm;
                for i in 0..15 {
                    s.waveform[i] = s.waveform[i + 1];
                }
                s.waveform[15] = norm;
            });
            if last_wave_wake.elapsed() >= Duration::from_millis(40) {
                last_wave_wake = Instant::now();
                (mic_wake)();
            }
        }
    });

    // Task B: Adaptive Screen Video Stream (1 FPS on visual change, 0.25 FPS static, and
    // synchronized with post-action fresh frames via `shared_last_frame_sent` >= 450ms TPM guard!).
    let vid_tx = out_tx.clone();
    let vid_cfg = Arc::clone(&cfg_arc);
    let vid_poke = Arc::clone(&frame_poke);
    let vid_alive = Arc::clone(&session_alive);
    let vid_ready = Arc::clone(&setup_ready);
    let vid_setup_notify = Arc::clone(&setup_notify);
    let vid_last_sent = Arc::clone(&shared_last_frame_sent);
    let vid_last_thumb = Arc::clone(&shared_last_thumb);
    let video_task = tokio::spawn(async move {
        while !vid_ready.load(Ordering::Acquire) {
            if !vid_alive.load(Ordering::Acquire) {
                return;
            }
            vid_setup_notify.notified().await;
        }

        let mut force_next = true;

        loop {
            if !vid_alive.load(Ordering::Acquire) {
                break;
            }
            if !force_next {
                tokio::select! {
                    _ = vid_poke.notified() => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        force_next = true;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(950)) => {}
                }
            }
            if !vid_alive.load(Ordering::Acquire) {
                break;
            }

            let shield = vid_cfg.lock().privacy_shield;
            let force_now = std::mem::take(&mut force_next);
            let elapsed = vid_last_sent.lock().elapsed();
            // Enforce >= 450ms spacing to prevent duplicate frames & stay well inside 65K TPM!
            if elapsed < Duration::from_millis(450) && !force_now {
                continue;
            }

            let screen_rect = primary_screen_rect();
            let thumb_opt =
                tokio::task::spawn_blocking(move || capture_luma_thumb(screen_rect).ok())
                    .await
                    .ok()
                    .flatten();

            let changed = {
                let prev = vid_last_thumb.lock();
                match (prev.as_ref(), &thumb_opt) {
                    (Some(p), Some(curr)) => {
                        let d = compare_thumbs(p, curr);
                        d.changed_tiles > 0 || d.global_mad >= 1.2
                    }
                    _ => true,
                }
            };

            let should_send = force_now || changed || elapsed >= Duration::from_secs(4);
            if !should_send {
                continue;
            }
            if let Some(t) = thumb_opt {
                *vid_last_thumb.lock() = Some(t);
            }

            let jpeg_res = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                // Crisp HD 1280x720 paired with `MEDIA_RESOLUTION_HIGH` (~300 tokens/frame, well within 65K TPM!)
                let mut img = capture_region_rgb(screen_rect, 1280, 720)?;
                if shield {
                    let sens = enumerate_sensitive_window_rects();
                    let _ = redact_rects_in_image(&mut img, &sens);
                }
                img.encode_jpeg(82)
            })
            .await;

            if let Ok(Ok(jpeg)) = jpeg_res {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                let frame_msg = json!({
                    "realtimeInput": {
                        "video": {
                            "data": b64,
                            "mimeType": "image/jpeg"
                        }
                    }
                });
                let _ = vid_tx.try_send(frame_msg.to_string());
                *vid_last_sent.lock() = Instant::now();
            }
        }
    });

    // Main receive & control loop (handles BOTH Binary and Text JSON frames identically!).
    let mut user_transcript = String::new();
    let mut model_transcript = String::new();
    let preexec_session = Arc::new(Mutex::new(MidSpeechPreExecSession::default()));
    let mut last_action_caption_until = Instant::now() - Duration::from_secs(5);
    let mut end_reason = SessionEnd::UserStopped;

    loop {
        tokio::select! {
            _ = stop_rx.recv() => {
                end_reason = SessionEnd::UserStopped;
                break;
            }
            Some(now_muted) = mute_rx.recv() => {
                logger.log_event("mic_mute", json!({ "muted": now_muted }));
                if now_muted && setup_ready.load(Ordering::Acquire) {
                    // Instantly commit pending speech with 0 ms silence delay on PTT release / Mute!
                    let end_msg = json!({
                        "realtimeInput": {
                            "audioStreamEnd": true
                        }
                    });
                    let _ = out_tx.try_send(end_msg.to_string());
                }
            }
            Some(typed_text) = text_rx.recv() => {
                speaker.clear();
                working_memory.lock().on_user_speech(&typed_text);
                user_transcript = typed_text.clone();
                preexec_session.lock().reset();
                logger.log_text("user_text", &typed_text);
                state.push_step("User", &typed_text, 0);
                state.update(|s| {
                    s.live_transcript = typed_text.clone();
                    if !s.live_bg_active {
                        s.status_line = "Live · Thinking…".into();
                    }
                });
                (on_wake)();
                let msg = json!({
                    "realtimeInput": {
                        "text": typed_text
                    }
                });
                let _ = out_tx.send(msg.to_string()).await;
                frame_poke.notify_one();
            }
            next_msg = ws_read.next() => {
                let raw_json_text: Option<String> = match next_msg {
                    Some(Ok(Message::Text(txt))) => Some(txt.to_string()),
                    Some(Ok(Message::Binary(bin))) => String::from_utf8(bin.to_vec()).ok(),
                    Some(Ok(Message::Close(frame))) => {
                        if let Some(cf) = frame {
                            let reason = cf.reason.to_string();
                            let code = cf.code;
                            if code != tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Normal {
                                let msg = format!("{code} {reason}");
                                // 1007 = invalid setup/schema (fatal, do not reconnect); transient network/1006/1011 can retry once.
                                let code_u16: u16 = code.into();
                                end_reason = if code_u16 == 1007 || code_u16 == 1008 {
                                    SessionEnd::Fatal(anyhow!("Gemini Live 1 bağlandı ({msg})"))
                                } else {
                                    SessionEnd::ShouldReconnect(msg)
                                };
                            }
                        }
                        break;
                    }
                    Some(Err(e)) => {
                        end_reason = SessionEnd::ShouldReconnect(format!("WebSocket xətası: {e}"));
                        break;
                    }
                    None => {
                        end_reason = SessionEnd::ShouldReconnect("connection closed".into());
                        break;
                    }
                    _ => None,
                };

                let Some(txt) = raw_json_text else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                    continue;
                };

                if val.get("setupComplete").is_some() {
                    setup_ready.store(true, Ordering::Release);
                    setup_notify.notify_waiters();
                    logger.log_event("connected", json!({ "thinking": "MINIMAL", "media": "1280x720_HIGH", "window": "slidingWindow" }));
                    state.push_step(
                        "Live",
                        "Connected · Novcept Live v3.3 ready (HD 1280×720 HIGH vision + auto-healing audio + unified executor)",
                        0,
                    );
                    state.update(|s| {
                        s.phase = IslandPhase::Listening;
                        s.status_line = if mic_muted.load(Ordering::Acquire) {
                            "Live · Muted".into()
                        } else {
                            "Live · Listening".into()
                        };
                    });
                    (on_wake)();
                    frame_poke.notify_one();
                    continue;
                }

                if let Some(go_away) = val.get("goAway") {
                    let left = go_away["timeLeft"].as_str().unwrap_or("");
                    logger.log_event("go_away", json!({ "timeLeft": left }));
                    state.push_step("Live", format!("Session rotating ({left})"), 0);
                    end_reason = SessionEnd::ShouldReconnect(format!("GoAway ({left})"));
                    break;
                }

                if let Some(sc) = val.get("serverContent") {
                    if sc["interrupted"].as_bool().unwrap_or(false) {
                        speaker.clear();
                        model_transcript.clear();
                        working_memory.lock().on_user_interrupt();
                        logger.log_event("interrupted", json!({}));
                        state.update(|s| {
                            s.phase = IslandPhase::Listening;
                            if !s.live_bg_active {
                                s.status_line = "Live · Listening".into();
                            }
                        });
                        (on_wake)();
                    }

                    if let Some(inp) = sc["inputTranscription"]["text"].as_str()
                        && !inp.is_empty()
                    {
                        user_transcript.push_str(inp);
                        let shown = user_transcript.trim().to_string();
                        state.update(|s| {
                            s.live_transcript = shown.clone();
                        });
                        (on_wake)();

                        // Multi-clause zero-latency mid-speech pre-exec: fires each completed safe
                        // clause (open/focus app, switch known tab/site, snap left/right) live
                        // WHILE the user is still finishing the rest of the sentence!
                        if cfg_arc.lock().fast_voice_steering && !state.read().live_bg_active {
                            let probe = shown.clone();
                            let sess_bg = Arc::clone(&preexec_session);
                            if let Ok(hits) = tokio::task::spawn_blocking(move || {
                                sess_bg.lock().process_interim(&probe)
                            })
                            .await
                            {
                                for (desc, new_hwnd) in hits {
                                    if new_hwnd != 0 {
                                        state.update(|s| s.target_hwnd = new_hwnd);
                                    }
                                    logger.log_event("mid_speech_preexec", json!({ "desc": desc }));
                                    state.push_step("Live · Pre-Exec", &desc, 0);
                                    frame_poke.notify_one();
                                }
                            }
                        }
                    }

                    if let Some(out_txt) = sc["outputTranscription"]["text"].as_str()
                        && !out_txt.is_empty()
                    {
                        model_transcript.push_str(out_txt);
                        let shown = model_transcript.trim().to_string();
                        state.update(|s| {
                            if !s.live_bg_active && Instant::now() >= last_action_caption_until {
                                s.status_line = format!("Live · {}", truncate_chars(&shown, 52));
                            }
                            // Never overwrite an open Long Answer Reader Card or Deny/Allow card!
                            if s.phase != IslandPhase::Answer && s.pending_confirmation.is_none() {
                                s.answer_text = shown;
                            }
                        });
                        (on_wake)();
                    }

                    if let Some(parts) = sc["modelTurn"]["parts"].as_array() {
                        for part in parts {
                            if let Some(b64) = part["inlineData"]["data"].as_str()
                                && let Ok(pcm) =
                                    base64::engine::general_purpose::STANDARD.decode(b64)
                            {
                                speaker.push_pcm24k_le(&pcm);
                            }
                        }
                    }

                    // Under LOW thinking, Gemini Live 1 emits `turnComplete: true` on intermediate
                    // updates AND sets `interactionStatus: "IDLE"` when the full turn truly ends!
                    let interaction_status = sc["interactionStatus"].as_str();
                    let turn_finished = match interaction_status {
                        Some(st) => st.eq_ignore_ascii_case("IDLE"),
                        None => sc["turnComplete"].as_bool().unwrap_or(false),
                    };
                    if turn_finished {
                        let u_done = user_transcript.trim().to_string();
                        let m_done = model_transcript.trim().to_string();
                        if !u_done.is_empty() {
                            working_memory.lock().on_user_speech(&u_done);
                            logger.log_text("user_speech", &u_done);
                            state.push_step("Voice", &u_done, 0);
                        }
                        if !m_done.is_empty() {
                            logger.log_text("model_reply", &m_done);
                            state.push_step("Live Reply", &m_done, 0);
                        }
                        user_transcript.clear();
                        model_transcript.clear();
                        preexec_session.lock().reset();
                        state.update(|s| {
                            // Keep an open Reader Card or Deny/Allow confirmation card visible!
                            if s.phase != IslandPhase::Answer && s.pending_confirmation.is_none() {
                                s.phase = IslandPhase::Listening;
                            }
                            s.live_transcript.clear();
                            if !s.live_bg_active && Instant::now() >= last_action_caption_until {
                                s.status_line = if mic_muted.load(Ordering::Acquire) {
                                    "Live · Muted".into()
                                } else {
                                    "Live · Listening".into()
                                };
                            }
                        });
                        (on_wake)();

                        // If the model spoke/finished a turn prematurely while `continuous_loop`
                        // is STILL active (e.g. 2048 stopped after 5 moves), push a fresh HD frame
                        // and nudge it to continue nonstop until finished or interrupted!
                        let loop_still_active = working_memory.lock().is_loop_active();
                        if loop_still_active && u_done.is_empty() {
                            let shield = cfg_arc.lock().privacy_shield;
                            let screen_rect = primary_screen_rect();
                            if let Ok(Ok(jpeg)) = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                                let mut img = capture_region_rgb(screen_rect, 1280, 720)?;
                                if shield {
                                    let sens = enumerate_sensitive_window_rects();
                                    let _ = redact_rects_in_image(&mut img, &sens);
                                }
                                img.encode_jpeg(82)
                            })
                            .await
                            {
                                let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                                let _ = out_tx
                                    .try_send(
                                        json!({
                                            "realtimeInput": {
                                                "video": { "data": b64, "mimeType": "image/jpeg" }
                                            }
                                        })
                                        .to_string(),
                                    );
                                *shared_last_frame_sent.lock() = Instant::now();
                            }
                            let _ = out_tx.try_send(
                                json!({
                                    "realtimeInput": {
                                        "text": "[Loop active: inspect the fresh HD screen above and immediately make the NEXT move without speaking!]"
                                    }
                                })
                                .to_string(),
                            );
                        }
                    }
                }

                if let Some(calls) = val["toolCall"]["functionCalls"].as_array() {
                    let mut raw_results: Vec<(String, String, String)> = Vec::with_capacity(calls.len());
                    let mut any_ui_mutated = false;
                    let mut any_web_nav = false;
                    let mut last_tool_name = String::new();
                    let mut last_tool_detail = String::new();

                    for call in calls {
                        let call_id = call["id"].as_str().unwrap_or("").to_string();
                        let name = call["name"].as_str().unwrap_or("").to_string();
                        let args = call.get("args").cloned().unwrap_or_else(|| json!({}));

                        if is_ui_mutating_tool(&name) {
                            any_ui_mutated = true;
                        }
                        if matches!(name.as_str(), "open_url" | "web_search") {
                            any_web_nav = true;
                        }

                        state.update(|s| {
                            if !s.live_bg_active {
                                s.phase = IslandPhase::Listening;
                                s.status_line = format!("Live · {name}…");
                            }
                        });
                        (on_wake)();

                        let t0 = Instant::now();
                        let tool_ctx = LiveToolContext {
                            jev: jev_client.as_deref(),
                            cfg_arc: &cfg_arc,
                            orchestrator: &orchestrator,
                            out_tx: &out_tx,
                            frame_poke: &frame_poke,
                            state: &state,
                            on_wake: &on_wake,
                            on_show_studio: &on_show_studio,
                            request_stop_live: &request_stop_live,
                            grounding_cache: &grounding_cache,
                            memory: &working_memory,
                            logger,
                            is_duplex: false,
                        };
                        let (result_str, caption) = execute_live_tool(&name, &args, &tool_ctx).await;
                        let dur = t0.elapsed().as_millis() as u64;
                        logger.log_tool(&name, &args, &result_str, dur);
                        state.push_step(format!("Live · {name}"), &result_str, dur);

                        // Hold direct tool caption visibly in Notch for 2.2s so the user sees what ran!
                        last_action_caption_until = Instant::now() + Duration::from_millis(2200);
                        state.update(|s| {
                            if s.live_mode_active && !s.live_bg_active {
                                s.phase = IslandPhase::Listening;
                                s.status_line = caption;
                            }
                        });
                        (on_wake)();

                        last_tool_name = name.clone();
                        last_tool_detail = truncate_chars(&result_str, 40);
                        raw_results.push((call_id, name, result_str));
                    }

                    // CRITICAL v3.2 ORDER: Push a FRESH post-action screenshot BEFORE `toolResponse`
                    // so Gemini Live 1 immediately sees the NEW screen/board and chains the next
                    // move/step cleanly without stopping after 1 action!
                    let mut screen_changed: Option<bool> = None;
                    if any_ui_mutated && !request_stop_live.load(Ordering::Acquire) {
                        let settle_ms = if any_web_nav { 650 } else { 120 };
                        tokio::time::sleep(Duration::from_millis(settle_ms)).await;
                        let shield = cfg_arc.lock().privacy_shield;
                        let screen_rect = primary_screen_rect();
                        if let Ok(Ok((jpeg, thumb_opt))) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, Option<LumaThumb>)> {
                            let thumb = capture_luma_thumb(screen_rect).ok();
                            let mut img = capture_region_rgb(screen_rect, 1280, 720)?;
                            if shield {
                                let sens = enumerate_sensitive_window_rects();
                                let _ = redact_rects_in_image(&mut img, &sens);
                            }
                            Ok((img.encode_jpeg(82)?, thumb))
                        }).await {
                            let changed_now = {
                                let mut prev = shared_last_thumb.lock();
                                let c = match (prev.as_ref(), thumb_opt.as_ref()) {
                                    (Some(p), Some(curr)) => {
                                        let d = compare_thumbs(p, curr);
                                        d.changed_tiles > 0 || d.global_mad >= 0.8
                                    }
                                    _ => true,
                                };
                                if let Some(t) = thumb_opt {
                                    *prev = Some(t);
                                }
                                c
                            };
                            screen_changed = Some(changed_now);
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                            let frame_msg = json!({
                                "realtimeInput": {
                                    "video": {
                                        "data": b64,
                                        "mimeType": "image/jpeg"
                                    }
                                }
                            });
                            let _ = out_tx.send(frame_msg.to_string()).await;
                            *shared_last_frame_sent.lock() = Instant::now();
                        }
                    }

                    let active_win_label = tokio::task::spawn_blocking(|| {
                        let (p, t) = current_foreground_summary();
                        if t.is_empty() { p } else { format!("{t} ({p})") }
                    })
                    .await
                    .unwrap_or_default();

                    let state_suffix = {
                        let mut mem = working_memory.lock();
                        let pause_note = if !last_tool_name.is_empty() {
                            mem.record_tool_step(&last_tool_name, &last_tool_detail, screen_changed)
                        } else {
                            None
                        };
                        mem.format_tool_state_suffix(&active_win_label, pause_note.as_deref())
                    };

                    let last_idx = raw_results.len().saturating_sub(1);
                    let responses: Vec<Value> = raw_results
                        .into_iter()
                        .enumerate()
                        .map(|(i, (call_id, name, mut result_str))| {
                            if i == last_idx && !state_suffix.is_empty() && name != "stop_live_mode" {
                                result_str.push_str(&state_suffix);
                            }
                            json!({
                                "id": call_id,
                                "name": name,
                                "response": { "result": result_str }
                            })
                        })
                        .collect();

                    let resp_msg = json!({
                        "toolResponse": {
                            "functionResponses": responses
                        }
                    });
                    let _ = out_tx.send(resp_msg.to_string()).await;

                    if request_stop_live.load(Ordering::Acquire) {
                        end_reason = SessionEnd::UserStopped;
                        break;
                    }
                }
            }
        }
    }

    session_alive.store(false, Ordering::SeqCst);
    setup_notify.notify_waiters();
    frame_poke.notify_one();
    speaker.stop();
    drop(out_tx);
    mic_task.abort();
    video_task.abort();
    writer_task.abort();
    end_reason
}

fn is_ui_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "click_element"
            | "click_xy"
            | "click"
            | "type_into"
            | "type_text"
            | "hotkey"
            | "scroll"
            | "drag"
            | "focus_window"
            | "open_app"
            | "open_url"
            | "web_search"
            | "switch_tab"
            | "close_window"
    )
}

fn attenuate_pcm16_le(bytes: &[u8], gain: f32) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for pair in bytes.chunks_exact(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]) as f32 * gain;
        let clamped = s.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}
