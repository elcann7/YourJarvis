use super::grounding::GroundingCache;
use super::logger::LiveLogger;
use super::memory::LiveWorkingMemory;
use super::tools::{LiveToolContext, execute_live_tool, truncate_chars};
use super::windows::{current_foreground_summary, resolve_real_desktop_dir};
use crate::orchestrator::JarvisOrchestrator;
use crate::preexec::MidSpeechPreExecSession;
use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use jarvis_core::{
    IslandPhase, JarvisConfig, SharedIslandState, VoiceLanguage, discover_typesafe_key,
};
use jarvis_decisions::JevClient;
use jarvis_vision::{
    LumaThumb, capture_luma_thumb, capture_region_rgb, compare_thumbs,
    enumerate_sensitive_window_rects, primary_screen_rect, redact_rects_in_image,
};
use jarvis_voice::LiveSpeaker;
use jarvis_voice::mic::start_mic_16k;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

pub const INTERACTIONS_REST_ENDPOINT: &str =
    "https://generativelanguage.googleapis.com/v1beta/interactions";
pub const INTERACTIONS_LIVE_WS_ENDPOINT: &str =
    "wss://generativelanguage.googleapis.com/v1beta/interactions/live";
pub const DUPLEX_MODEL_ID: &str = "gemini-live-duplex-1";
const DUPLEX_VOICE_NAME: &str = "Fola";

/// Outcome of a Live Interactions (`gemini-live-duplex-1`) session run.
pub enum DuplexEnd {
    UserStopped,
    Fatal(anyhow::Error),
}

fn fn_tool(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "name": name,
        "description": description,
        "parameters": parameters
    })
}

/// Curated, rock-solid toolset for `gemini-live-duplex-1` (`thinking_level: "medium"`):
/// handles fast desktop control, HD reading, visual Q&A, animations, memory, AND hands all heavy
/// scripting/forms/PDF/typing-test work cleanly to Novcept's active configured AI provider — with
/// ZERO dangerous `run_shell` or blind `click_xy` tools that caused hallucinated scripts/clicks!
pub fn duplex_function_declarations() -> Vec<Value> {
    vec![
        fn_tool(
            "open_app",
            "Focus an already-open desktop app (e.g. 'Antigravity', 'Opera', 'Notepad', 'OBS', 'Discord') OR launch it. Note: 'Antigravity' is the desktop IDE (`Antigravity.exe`), NEVER 'Novcept Studio'!",
            json!({
                "type": "object",
                "properties": {
                    "app": { "type": "string", "description": "Application name or executable." }
                },
                "required": ["app"]
            }),
        ),
        fn_tool(
            "switch_tab",
            "Switch to an already-open browser tab (supports Opera GX visual tab bar!) or desktop window matching target, with optional fallback URL.",
            json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Tab title or keyword (e.g. 'youtube', '2048', 'rate limit')." },
                    "fallback_url": { "type": "string", "description": "Optional https:// URL to open if no matching tab exists." }
                },
                "required": ["target"]
            }),
        ),
        fn_tool(
            "open_url",
            "Open a verified URL in the user's open primary browser (prefers Opera over Edge).",
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Full https:// URL to open." },
                    "app": { "type": "string", "description": "Optional browser name." }
                },
                "required": ["url"]
            }),
        ),
        fn_tool(
            "web_search",
            "Open a Google search in the user's open primary browser (prefers Opera).",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query text." },
                    "app": { "type": "string", "description": "Optional browser name." }
                },
                "required": ["query"]
            }),
        ),
        fn_tool(
            "scroll",
            "Scroll vertically (+delta UP, -delta DOWN) inside the active window; returns whether visual content actually moved.",
            json!({
                "type": "object",
                "properties": {
                    "delta": { "type": "integer", "description": "Scroll notches (+up, -down)." },
                    "x": { "type": "integer", "description": "Optional normalized X (0..1000)." },
                    "y": { "type": "integer", "description": "Optional normalized Y (0..1000)." }
                },
                "required": ["delta"]
            }),
        ),
        fn_tool(
            "hotkey",
            "Press a keyboard shortcut or key (e.g. 'ctrl+w', 'ctrl+r', 'alt+f4', 'left', 'right', 'up', 'down', 'enter', 'space', 'esc').",
            json!({
                "type": "object",
                "properties": {
                    "keys": { "type": "string", "description": "Key combination separated by '+'." }
                },
                "required": ["keys"]
            }),
        ),
        fn_tool(
            "click_element",
            "Click a clearly visible button, link, or UI control by its exact visible label (UIA -> OCR -> Jev Box). Never clicks Novcept's own Live ON/OFF controls.",
            json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Exact visible label or button description." },
                    "double": { "type": "boolean" },
                    "button": { "type": "string", "description": "'left' or 'right'." }
                },
                "required": ["target"]
            }),
        ),
        fn_tool(
            "read_screen_text",
            "Fast (~25ms) crisp 1280x720 offline OCR of visible text on screen — use to verify exact numbers, prices, errors, or lines before answering.",
            json!({ "type": "object", "properties": {} }),
        ),
        fn_tool(
            "ask_smart_brain",
            "Consult Novcept's precision multimodal visual brain (~1.5s, 1280x720) for tough math, code errors, tables, or quiz/benchmark analysis.",
            json!({
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "Exact question about the screen or problem." },
                    "depth": { "type": "string", "description": "'fast' (default, ~1.5s) or 'deep' (5s cap + fast fallback)." },
                    "include_screen": { "type": "boolean", "description": "Attach crisp 1280x720 screenshot (default true)." }
                },
                "required": ["question"]
            }),
        ),
        fn_tool(
            "animate_screen",
            "Generate and play a live 60 FPS chalkboard InkMotion animation on screen while continuing to talk.",
            json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Clear description of the animation to draw." },
                    "duration_ms": { "type": "integer", "description": "Display duration in ms (default 28000)." }
                },
                "required": ["prompt"]
            }),
        ),
        fn_tool(
            "annotate_screen",
            "Draw a click-through circle/box/arrow/text highlight on screen, or clear all annotations with kind='clear' ONLY when the user asks.",
            json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "description": "'circle' | 'box' | 'arrow' | 'underline' | 'text' | 'clear'." },
                    "target": { "type": "string" },
                    "text": { "type": "string" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" }
                },
                "required": ["kind"]
            }),
        ),
        fn_tool(
            "remember_fact",
            "Permanently save an important user fact or preference to Novcept Brain.",
            json!({
                "type": "object",
                "properties": {
                    "fact": { "type": "string" }
                },
                "required": ["fact"]
            }),
        ),
        fn_tool(
            "recall_memory",
            "Search Novcept Brain long-term memory across past facts, playbooks, and notes.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" }
                },
                "required": ["query"]
            }),
        ),
        fn_tool(
            "delegate_deep_task",
            "Run ANY multi-step, file/PDF/CSV creation, PowerShell/system report, coding/Python scripting, Notepad/document writing, Monkeytype/typing test, complex multi-input web form, Paint drawing, or deep research task through Novcept's active configured AI provider in the background! Reply concisely ('Başladım, edirəm') without naming internal backends and NEVER claim finished until completion arrives.",
            json!({
                "type": "object",
                "properties": {
                    "goal": { "type": "string", "description": "Complete, detailed task goal (include real Desktop path if creating Desktop files)." },
                    "replace_running": { "type": "boolean", "description": "Set true to cancel any previous unrelated running task first." }
                },
                "required": ["goal"]
            }),
        ),
        fn_tool(
            "steer_deep_task",
            "Send a live mid-task addition or adjustment to the currently running background task without restarting it.",
            json!({
                "type": "object",
                "properties": {
                    "instruction": { "type": "string" }
                },
                "required": ["instruction"]
            }),
        ),
        fn_tool(
            "stop_deep_task",
            "Immediately stop/cancel any background task currently running.",
            json!({ "type": "object", "properties": {} }),
        ),
        fn_tool(
            "stop_live_mode",
            "Cleanly end and disconnect Novcept Live Mode ONLY when the user explicitly asks to turn off or close Live Mode.",
            json!({ "type": "object", "properties": {} }),
        ),
    ]
}

/// Builds the canonical `POST /v1beta/interactions` request JSON for `gemini-live-duplex-1`:
/// - `store: false` (required by Live Interactions API)
/// - `generation_config.thinking_level: "medium"` (lowercase! `"minimal"` is rejected on Duplex 1!)
/// - `generation_config.speech_config`: array `[{ "voice": "Fola", "language": "en-US" }]`
pub fn build_duplex_create_payload(
    screen_w: i32,
    screen_h: i32,
    language: VoiceLanguage,
    desktop_dir: &str,
    memory_block: &str,
) -> Value {
    let lang_hint = match language {
        VoiceLanguage::AzEn => {
            "Azerbaijani (Azərbaycan dili) or English — match whichever language the user speaks naturally"
        }
        VoiceLanguage::TrEn => "Turkish (Türkçe) or English — match whichever language the user speaks",
        VoiceLanguage::En => "English",
        VoiceLanguage::RuEn => "Russian or English — match whichever language the user speaks",
        VoiceLanguage::De => "German",
        VoiceLanguage::Es => "Spanish",
        VoiceLanguage::Fr => "French",
        VoiceLanguage::Ar => "Arabic",
        VoiceLanguage::Auto => "the exact language the user speaks",
    };

    let mem_section = if memory_block.trim().is_empty() {
        String::new()
    } else {
        format!("\n\nPERMANENT USER MEMORY:\n{memory_block}")
    };

    let system_instruction = format!(
        "You are Novcept — an intelligent, calm, strictly honest full-duplex desktop AI partner seeing the user's live HD screen ({screen_w}x{screen_h} px) and conversing naturally in real time.\n\
         REAL USER DESKTOP PATH: `{desktop_dir}`.\n\
         CORE PRINCIPLES:\n\
         1. LANGUAGE & NATURAL TONE: Speak in {lang_hint}. Be crisp, direct, and grounded (1 short sentence — ZERO filler phrases like 'bir saniyə...', 'axtarıram...', 'yoxlayıram...'). Speak as ONE unified assistant — never mention internal backend names like 'Antigravity' or 'AGY'.\n\
         2. STRICT NO-ROLEPLAY HONESTY:\n\
            - NEVER narrate or pretend to open, switch, close, scroll, click, or script anything unless you ACTUALLY invoke the real function_call in this turn!\n\
            - ALWAYS check the live screen (or call `read_screen_text()` / `ask_smart_brain()`) before stating what is on screen, numbers, errors, or whether an action succeeded.\n\
            - NEVER claim a click, scroll, restart, file update, or deletion succeeded unless a tool confirmed it AND you see the change on screen!\n\
            - If the user asks to turn off Live Mode, IMMEDIATELY call `stop_live_mode()` — never say you cannot.\n\
         3. SMART DELEGATION vs INSTANT HANDS:\n\
            - Handle fast everyday UI actions directly yourself: `open_app`, `switch_tab`, `open_url`, `web_search`, `scroll`, `hotkey`, `click_element`, `read_screen_text`, `ask_smart_brain`, `animate_screen`, `remember_fact`, `recall_memory`, `stop_live_mode`.\n\
            - Note: `'Antigravity'` is the desktop app `Antigravity.exe` — NEVER open `'Novcept Studio'` when the user asks for `'Antigravity'`! And NEVER click `'Live ON'` / `'Live OFF'`.\n\
            - For ANY file/PDF/CSV/report creation, PowerShell/system check, Notepad writing, coding/Python scripting, Monkeytype/typing test, complex multi-input web form, Paint drawing, or deep multi-page research, immediately call `delegate_deep_task(goal, replace_running)` and reply simply ('Başladım, edirəm'). Never invent completion or fake progress updates.\n\
            - Keep animations visible until the user asks to close/clear them.{mem_section}"
    );

    json!({
        "model": DUPLEX_MODEL_ID,
        "store": false,
        "system_instruction": system_instruction,
        "tools": duplex_function_declarations(),
        "generation_config": {
            "thinking_level": "low",
            "speech_config": [{
                "voice": DUPLEX_VOICE_NAME,
                "language": "en-US"
            }]
        }
    })
}

/// Runs a full `gemini-live-duplex-1` Live Interactions (`v1beta`) session with automatic
/// `interaction.requires_reconnection` handling, 200ms zero-PCM WebSocket keepalive, 1 FPS HD
/// screen streaming, self-healing `LiveSpeaker`, and clean `interaction.complete` teardown.
#[allow(clippy::too_many_arguments)]
pub async fn run_duplex_session(
    api_key: &str,
    initial_cfg: &JarvisConfig,
    cfg_arc: Arc<Mutex<JarvisConfig>>,
    state: SharedIslandState,
    orchestrator: JarvisOrchestrator,
    on_wake: Arc<dyn Fn() + Send + Sync>,
    on_show_studio: Arc<dyn Fn() + Send + Sync>,
    mic_muted: Arc<AtomicBool>,
    logger: &LiveLogger,
    stop_rx: &mut mpsc::UnboundedReceiver<()>,
    text_rx: &mut mpsc::UnboundedReceiver<String>,
    mute_rx: &mut mpsc::UnboundedReceiver<bool>,
) -> DuplexEnd {
    let screen = primary_screen_rect();
    let memory_block = orchestrator.live_memory_bootstrap_block();
    let desktop_dir = resolve_real_desktop_dir();
    let create_payload = build_duplex_create_payload(
        screen.width,
        screen.height,
        initial_cfg.voice_language,
        &desktop_dir,
        &memory_block,
    );

    // Step 1: Create Live Interaction via `POST /v1beta/interactions` (`store: false`).
    let interaction_id = match create_live_interaction(api_key, &create_payload).await {
        Ok(id) => id,
        Err(e) => return DuplexEnd::Fatal(e),
    };
    logger.log_event(
        "duplex_created",
        json!({ "model": DUPLEX_MODEL_ID, "thinking": "low", "interaction_id": interaction_id }),
    );

    let jev_client = discover_typesafe_key(initial_cfg)
        .and_then(|k| JevClient::new(k).ok())
        .map(Arc::new);

    let speaker = match LiveSpeaker::start().context("LiveSpeaker audio çıxışı başlamadı") {
        Ok(s) => s,
        Err(e) => return DuplexEnd::Fatal(e),
    };
    let (_mic_guard, mut mic_rx) = match start_mic_16k().context("Mikrofon başlatılmadı") {
        Ok(pair) => pair,
        Err(e) => {
            speaker.stop();
            return DuplexEnd::Fatal(e);
        }
    };

    let grounding_cache = GroundingCache::default();
    let working_memory = Arc::new(Mutex::new(LiveWorkingMemory::default()));
    let request_stop_live = Arc::new(AtomicBool::new(false));

    // Reconnection loop: seamlessly handles `interaction.requires_reconnection` on the SAME
    // `interaction_id` while keeping mic + speaker streams alive!
    let mut final_end = DuplexEnd::UserStopped;
    for reconnect_try in 0..3u8 {
        let mut ws_req = match INTERACTIONS_LIVE_WS_ENDPOINT.into_client_request() {
            Ok(r) => r,
            Err(e) => {
                final_end = DuplexEnd::Fatal(anyhow!("WS request error: {e}"));
                break;
            }
        };
        if let Ok(hv) = HeaderValue::from_str(api_key) {
            ws_req.headers_mut().insert("x-goog-api-key", hv);
        }

        let ws_stream = match connect_async(ws_req)
            .await
            .context("Gemini Live Duplex 1 WebSocket bağlantısı alınmadı")
        {
            Ok((s, _)) => s,
            Err(e) => {
                final_end = DuplexEnd::Fatal(e);
                break;
            }
        };
        let (mut ws_sink, mut ws_read) = ws_stream.split();

        let connect_msg = json!({
            "event_type": "interaction.connect",
            "id": interaction_id
        });
        if let Err(e) = ws_sink
            .send(Message::Text(connect_msg.to_string().into()))
            .await
            .context("interaction.connect göndərilmədi")
        {
            final_end = DuplexEnd::Fatal(e);
            break;
        }

        let (out_tx, mut out_rx) = mpsc::channel::<String>(160);
        let send_failed = Arc::new(AtomicBool::new(false));
        let send_failed_w = Arc::clone(&send_failed);
        let writer_task = tokio::spawn(async move {
            while let Some(json_text) = out_rx.recv().await {
                if ws_sink.send(Message::Text(json_text.into())).await.is_err() {
                    send_failed_w.store(true, Ordering::SeqCst);
                    break;
                }
            }
            let _ = ws_sink.close().await;
        });

        let conn_ready = Arc::new(AtomicBool::new(false));
        let conn_notify = Arc::new(Notify::new());
        let frame_poke = Arc::new(Notify::new());
        let conn_alive = Arc::new(AtomicBool::new(true));
        let shared_last_frame_sent = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(10)));
        let shared_last_thumb = Arc::new(Mutex::new(None::<LumaThumb>));

        // Task A: Continuous 16 kHz audio + 200ms zero-PCM keepalive (REQUIRED by Duplex 1 WebSocket
        // so muted/silent pauses NEVER stall inference or hit the 60-second session_idle_timeout!).
        let mic_tx = out_tx.clone();
        let mic_state = state.clone();
        let mic_wake = Arc::clone(&on_wake);
        let mic_speaker = speaker.clone();
        let mic_ready = Arc::clone(&conn_ready);
        let mic_muted_bg = Arc::clone(&mic_muted);
        let mic_send_err = Arc::clone(&send_failed);
        let zero_pcm_b64 = base64::engine::general_purpose::STANDARD.encode(vec![0u8; 6400]); // 200ms @ 16kHz 16-bit mono
        let mut keepalive_tick = tokio::time::interval(Duration::from_millis(200));
        let mut last_audio_sent = Instant::now();
        let mut last_wave_wake = Instant::now();
        let mut last_speaker_active = Instant::now() - Duration::from_secs(5);

        // Task B: Crisp 1280x720 1 FPS adaptive video stream (`input.video.append`).
        let vid_tx = out_tx.clone();
        let vid_cfg = Arc::clone(&cfg_arc);
        let vid_poke = Arc::clone(&frame_poke);
        let vid_alive = Arc::clone(&conn_alive);
        let vid_ready = Arc::clone(&conn_ready);
        let vid_notify = Arc::clone(&conn_notify);
        let vid_last_sent = Arc::clone(&shared_last_frame_sent);
        let vid_last_thumb = Arc::clone(&shared_last_thumb);
        let vid_send_err = Arc::clone(&send_failed);
        let video_task = tokio::spawn(async move {
            while !vid_ready.load(Ordering::Acquire) {
                if !vid_alive.load(Ordering::Acquire) {
                    return;
                }
                vid_notify.notified().await;
            }
            let mut force_next = true;
            loop {
                if !vid_alive.load(Ordering::Acquire) || vid_send_err.load(Ordering::Acquire) {
                    break;
                }
                if !force_next {
                    tokio::select! {
                        _ = vid_poke.notified() => {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            force_next = true;
                        }
                        _ = tokio::time::sleep(Duration::from_millis(1000)) => {}
                    }
                }
                if !vid_alive.load(Ordering::Acquire) || vid_send_err.load(Ordering::Acquire) {
                    break;
                }
                let shield = vid_cfg.lock().privacy_shield;
                let force_now = std::mem::take(&mut force_next);
                let elapsed = vid_last_sent.lock().elapsed();
                if elapsed < Duration::from_millis(850) && !force_now {
                    continue;
                }

                let rect = primary_screen_rect();
                let thumb_opt = tokio::task::spawn_blocking(move || capture_luma_thumb(rect).ok())
                    .await
                    .ok()
                    .flatten();
                let changed = {
                    let prev = vid_last_thumb.lock();
                    match (prev.as_ref(), &thumb_opt) {
                        (Some(p), Some(curr)) => {
                            let d = compare_thumbs(p, curr);
                            d.changed_tiles > 0 || d.global_mad >= 1.1
                        }
                        _ => true,
                    }
                };
                if !(force_now || changed || elapsed >= Duration::from_secs(4)) {
                    continue;
                }
                if let Some(t) = thumb_opt {
                    *vid_last_thumb.lock() = Some(t);
                }

                let jpeg_res = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                    let mut img = capture_region_rgb(rect, 1280, 720)?;
                    if shield {
                        let sens = enumerate_sensitive_window_rects();
                        let _ = redact_rects_in_image(&mut img, &sens);
                    }
                    img.encode_jpeg(78)
                })
                .await;

                if let Ok(Ok(jpeg)) = jpeg_res {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                    let msg = json!({
                        "event_type": "input.video.append",
                        "data": b64,
                        "mime_type": "image/jpeg"
                    });
                    let _ = vid_tx.try_send(msg.to_string());
                    *vid_last_sent.lock() = Instant::now();
                }
            }
        });

        let mut transcript_sources: HashMap<String, String> = HashMap::new();
        let mut transcript_buffers: HashMap<String, String> = HashMap::new();
        let preexec_session = Arc::new(Mutex::new(MidSpeechPreExecSession::default()));
        let mut last_action_caption_until = Instant::now() - Duration::from_secs(5);
        let mut need_reconnect = false;
        let mut user_stopped = false;

        loop {
            if send_failed.load(Ordering::Acquire) {
                need_reconnect = true;
                break;
            }

            tokio::select! {
                _ = stop_rx.recv() => {
                    user_stopped = true;
                    break;
                }
                Some(now_muted) = mute_rx.recv() => {
                    logger.log_event("mic_mute", json!({ "muted": now_muted }));
                    // Never send `input.audio.stop` on Duplex 1 — zero-PCM keepalive handles mute cleanly!
                }
                Some(typed_text) = text_rx.recv() => {
                    // Duplex 1 does not accept discrete mid-session `input` turns; route typed studio
                    // prompt directly to Novcept's deep executor so typed commands still work seamlessly!
                    logger.log_text("user_text", &typed_text);
                    working_memory.lock().on_user_speech(&typed_text);
                    let orch_bg = orchestrator.clone();
                    let wake_bg = Arc::clone(&on_wake);
                    let target_hwnd = state.read().target_hwnd;
                    tokio::spawn(async move {
                        let _ = orch_bg.live_run_deep_task(typed_text, target_hwnd, false).await;
                        (wake_bg)();
                    });
                }
                _ = keepalive_tick.tick() => {
                    if mic_ready.load(Ordering::Acquire)
                        && !mic_send_err.load(Ordering::Acquire)
                        && last_audio_sent.elapsed() >= Duration::from_millis(190)
                    {
                        let msg = json!({
                            "event_type": "input.audio.append",
                            "data": zero_pcm_b64
                        });
                        let _ = mic_tx.try_send(msg.to_string());
                        last_audio_sent = Instant::now();
                    }
                }
                Some(chunk) = mic_rx.recv() => {
                    if !mic_ready.load(Ordering::Acquire) || mic_send_err.load(Ordering::Acquire) {
                        continue;
                    }
                    if mic_muted_bg.load(Ordering::Acquire) {
                        // Drop real WO Mic audio when muted; 200ms keepalive_tick streams zero-PCM!
                        continue;
                    }
                    if mic_speaker.is_playing() {
                        last_speaker_active = Instant::now();
                    }
                    let in_echo_window = last_speaker_active.elapsed() < Duration::from_millis(220);
                    let effective_pcm = if in_echo_window && chunk.rms < 0.058 {
                        attenuate_pcm16_le(&chunk.pcm16_le, 0.14)
                    } else {
                        chunk.pcm16_le
                    };
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&effective_pcm);
                    let msg = json!({
                        "event_type": "input.audio.append",
                        "data": b64
                    });
                    let _ = mic_tx.try_send(msg.to_string());
                    last_audio_sent = Instant::now();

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
                next_msg = ws_read.next() => {
                    let raw_json_text: Option<String> = match next_msg {
                        Some(Ok(Message::Text(txt))) => Some(txt.to_string()),
                        Some(Ok(Message::Binary(bin))) => String::from_utf8(bin.to_vec()).ok(),
                        Some(Ok(Message::Close(frame))) => {
                            if let Some(cf) = frame {
                                let code_u16: u16 = cf.code.into();
                                let reason = cf.reason.to_string();
                                logger.log_event("duplex_close", json!({ "code": code_u16, "reason": reason }));
                                if code_u16 == 1007 || code_u16 == 1008 {
                                    final_end = DuplexEnd::Fatal(anyhow!("Duplex 1 bağlandı ({code_u16} {reason})"));
                                } else {
                                    need_reconnect = true;
                                }
                            } else {
                                need_reconnect = true;
                            }
                            break;
                        }
                        Some(Err(e)) => {
                            logger.log_event("duplex_ws_err", json!({ "error": e.to_string() }));
                            need_reconnect = true;
                            break;
                        }
                        None => {
                            need_reconnect = true;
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

                    let ev_type = val["event_type"].as_str().unwrap_or("");
                    match ev_type {
                        "interaction.connected" => {
                            conn_ready.store(true, Ordering::Release);
                            conn_notify.notify_waiters();
                            logger.log_event("connected", json!({
                                "model": DUPLEX_MODEL_ID,
                                "thinking": "low",
                                "media": "1280x720_1FPS",
                                "reconnect_try": reconnect_try
                            }));
                            state.push_step(
                                "Live",
                                "Connected · Gemini Live Duplex 1 (low thinking · full-duplex HD)",
                                0,
                            );
                            state.update(|s| {
                                s.phase = IslandPhase::Listening;
                                s.status_line = if mic_muted.load(Ordering::Acquire) {
                                    "Live · Muted".into()
                                } else {
                                    "Live · Duplex".into()
                                };
                            });
                            (on_wake)();
                            frame_poke.notify_one();
                        }
                        "interaction.requires_reconnection" => {
                            logger.log_event("duplex_requires_reconnection", json!({}));
                            let _ = out_tx.try_send(json!({ "event_type": "interaction.disconnect" }).to_string());
                            need_reconnect = true;
                            break;
                        }
                        "interaction.completed" | "interaction.cancelled" => {
                            logger.log_event("duplex_ended", json!({ "event_type": ev_type }));
                            user_stopped = true;
                            break;
                        }
                        "error" => {
                            let err_msg = val["error"]["message"]
                                .as_str()
                                .or_else(|| val["message"].as_str())
                                .unwrap_or("Duplex 1 error")
                                .to_string();
                            let err_code = val["error"]["code"].as_str().unwrap_or("").to_string();
                            logger.log_event("duplex_error", json!({ "code": err_code, "message": err_msg }));
                            if matches!(err_code.as_str(), "rate_limit_exceeded" | "quota_exceeded" | "too_many_requests" | "invalid_argument") {
                                final_end = DuplexEnd::Fatal(anyhow!("Duplex 1 ({err_code}): {err_msg}"));
                                break;
                            }
                        }
                        "output.audio.append" => {
                            if let Some(b64) = val["data"].as_str()
                                && let Ok(pcm) = base64::engine::general_purpose::STANDARD.decode(b64)
                            {
                                speaker.push_pcm24k_le(&pcm);
                            }
                        }
                        "output.transcript.start" => {
                            let tid = val["transcript_id"].as_str().unwrap_or("").to_string();
                            let src = val["source"].as_str().unwrap_or("model").to_string();
                            if !tid.is_empty() {
                                transcript_sources.insert(tid.clone(), src);
                                transcript_buffers.insert(tid, String::new());
                            }
                        }
                        "output.transcript.delta" => {
                            let tid = val["transcript_id"].as_str().unwrap_or("").to_string();
                            let src = val["source"]
                                .as_str()
                                .map(str::to_string)
                                .or_else(|| transcript_sources.get(&tid).cloned())
                                .unwrap_or_else(|| "model".into());
                            let piece = val["text"].as_str().unwrap_or("");
                            if piece.is_empty() {
                                continue;
                            }
                            let is_interim = val["transcription_type"]
                                .as_str()
                                .is_some_and(|t| t.eq_ignore_ascii_case("interim"));

                            let shown = if is_interim {
                                let base = transcript_buffers.get(&tid).cloned().unwrap_or_default();
                                format!("{base}{piece}").trim().to_string()
                            } else {
                                let buf = transcript_buffers.entry(tid.clone()).or_default();
                                buf.push_str(piece);
                                buf.trim().to_string()
                            };

                            if src == "user" {
                                state.update(|s| s.live_transcript = shown.clone());
                                (on_wake)();
                                if cfg_arc.lock().fast_voice_steering
                                    && !state.read().live_bg_active
                                {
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
                                            frame_poke.notify_one();
                                        }
                                    }
                                }
                            } else {
                                state.update(|s| {
                                    if !s.live_bg_active && Instant::now() >= last_action_caption_until {
                                        s.status_line = format!("Live · {}", truncate_chars(&shown, 52));
                                    }
                                    if s.phase != IslandPhase::Answer && s.pending_confirmation.is_none() {
                                        s.answer_text = shown.clone();
                                    }
                                });
                                (on_wake)();
                            }
                        }
                        "output.transcript.stop" => {
                            let tid = val["transcript_id"].as_str().unwrap_or("").to_string();
                            let src = transcript_sources.remove(&tid).unwrap_or_else(|| "model".into());
                            let full = transcript_buffers.remove(&tid).unwrap_or_default().trim().to_string();
                            if !full.is_empty() {
                                if src == "user" {
                                    preexec_session.lock().reset();
                                    working_memory.lock().on_user_speech(&full);
                                    logger.log_text("user_speech", &full);
                                    state.push_step("Voice", &full, 0);
                                    state.update(|s| s.live_transcript.clear());
                                } else {
                                    logger.log_text("model_reply", &full);
                                    state.push_step("Live Reply", &full, 0);
                                }
                                (on_wake)();
                            }
                        }
                        "function_call" => {
                            let call_id = val["call_id"]
                                .as_str()
                                .or_else(|| val["id"].as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = val["name"].as_str().unwrap_or("").to_string();
                            let args = val
                                .get("arguments")
                                .or_else(|| val.get("args"))
                                .cloned()
                                .unwrap_or_else(|| json!({}));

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
                                is_duplex: true,
                            };
                            let (mut result_str, caption) = execute_live_tool(&name, &args, &tool_ctx).await;
                            let dur = t0.elapsed().as_millis() as u64;
                            logger.log_tool(&name, &args, &result_str, dur);
                            state.push_step(format!("Live · {name}"), &result_str, dur);

                            last_action_caption_until = Instant::now() + Duration::from_millis(2200);
                            state.update(|s| {
                                if s.live_mode_active && !s.live_bg_active {
                                    s.phase = IslandPhase::Listening;
                                    s.status_line = caption;
                                }
                            });
                            (on_wake)();

                            // Send a fresh HD screen frame right after UI-mutating actions!
                            if matches!(
                                name.as_str(),
                                "click_element" | "open_app" | "open_url" | "web_search" | "switch_tab" | "scroll" | "hotkey"
                            ) && !request_stop_live.load(Ordering::Acquire)
                            {
                                let settle = if matches!(name.as_str(), "open_url" | "web_search") { 550 } else { 140 };
                                tokio::time::sleep(Duration::from_millis(settle)).await;
                                let shield = cfg_arc.lock().privacy_shield;
                                let rect = primary_screen_rect();
                                if let Ok(Ok((jpeg, thumb_opt))) = tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, Option<LumaThumb>)> {
                                    let thumb = capture_luma_thumb(rect).ok();
                                    let mut img = capture_region_rgb(rect, 1280, 720)?;
                                    if shield {
                                        let sens = enumerate_sensitive_window_rects();
                                        let _ = redact_rects_in_image(&mut img, &sens);
                                    }
                                    Ok((img.encode_jpeg(78)?, thumb))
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
                                    if !changed_now && matches!(name.as_str(), "click_element" | "hotkey") {
                                        result_str.push_str(" [WARNING: SCREEN DID NOT CHANGE — DO NOT claim it worked!]");
                                    }
                                    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                                    let _ = out_tx.send(json!({
                                        "event_type": "input.video.append",
                                        "data": b64,
                                        "mime_type": "image/jpeg"
                                    }).to_string()).await;
                                    *shared_last_frame_sent.lock() = Instant::now();
                                }
                            }

                            let active_win_label = tokio::task::spawn_blocking(|| {
                                let (p, t) = current_foreground_summary();
                                if t.is_empty() { p } else { format!("{t} ({p})") }
                            })
                            .await
                            .unwrap_or_default();
                            if !active_win_label.is_empty() && name != "stop_live_mode" {
                                result_str.push_str(&format!(" [active_window=\"{}\"]", truncate_chars(&active_win_label, 48)));
                            }

                            let is_err = result_str.starts_with("error:");
                            let fr = json!({
                                "event_type": "function_result",
                                "call_id": call_id,
                                "name": name,
                                "is_error": is_err,
                                "result": result_str
                            });
                            let _ = out_tx.send(fr.to_string()).await;

                            if request_stop_live.load(Ordering::Acquire) {
                                user_stopped = true;
                                break;
                            }
                        }
                        "interaction.status_update" => {
                            let st = val["status"].as_str().unwrap_or("");
                            if st == "failed" {
                                final_end = DuplexEnd::Fatal(anyhow!("Duplex 1 interaction failed"));
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        conn_alive.store(false, Ordering::SeqCst);
        conn_notify.notify_waiters();
        frame_poke.notify_one();
        if user_stopped && !send_failed.load(Ordering::Acquire) {
            let _ = out_tx
                .send(json!({ "event_type": "interaction.complete" }).to_string())
                .await;
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        drop(out_tx);
        video_task.abort();
        writer_task.abort();

        if user_stopped || !need_reconnect {
            break;
        }
        tokio::time::sleep(Duration::from_millis(350)).await;
    }

    speaker.stop();
    final_end
}

async fn create_live_interaction(api_key: &str, payload: &Value) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("HTTP client error")?;
    let resp = client
        .post(INTERACTIONS_REST_ENDPOINT)
        .header("x-goog-api-key", api_key)
        .json(payload)
        .send()
        .await
        .context("POST /v1beta/interactions uğursuz oldu")?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .with_context(|| format!("Invalid JSON from /v1beta/interactions (HTTP {status})"))?;
    if !status.is_success() {
        let msg = body["error"]["message"]
            .as_str()
            .unwrap_or("API error");
        return Err(anyhow!(
            "Gemini Live Duplex 1 HTTP {status}: {msg} (Free Tier 5 RPD limitinə çatmısansa Studio → Voice-dan `Live 1 (Lite)` seç!)"
        ));
    }
    body["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Missing interaction `id` in response"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplex_create_payload_matches_v1beta_live_interactions_spec() {
        let payload = build_duplex_create_payload(
            1920,
            1080,
            VoiceLanguage::AzEn,
            r"C:\Users\elcan\OneDrive\Desktop",
            "USER FACTS:\n- User Name: Elcan",
        );
        assert_eq!(payload["model"], "gemini-live-duplex-1");
        assert_eq!(payload["store"], false);
        // Must be lowercase "low" (3x faster than "medium"; "minimal" is rejected on Duplex 1!)
        assert_eq!(payload["generation_config"]["thinking_level"], "low");
        // speech_config MUST be an array!
        let speech = payload["generation_config"]["speech_config"]
            .as_array()
            .expect("speech_config must be array");
        assert_eq!(speech[0]["voice"], "Fola");

        let tools = payload["tools"].as_array().expect("tools array");
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"open_app"));
        assert!(names.contains(&"switch_tab"));
        assert!(names.contains(&"delegate_deep_task"));
        assert!(names.contains(&"ask_smart_brain"));
        // Dangerous/hallucination-prone tools MUST NOT be exposed to Live!
        assert!(!names.contains(&"run_shell"));
        assert!(!names.contains(&"click_xy"));
    }
}
