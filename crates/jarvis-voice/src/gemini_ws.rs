use crate::VoiceEvent;
use crate::mic::{MicChunk, start_mic_16k};
use anyhow::{Result, anyhow};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use jarvis_core::{IslandPhase, SharedIslandState, VoiceLanguage};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::tungstenite::Message;

const LIVE_MODELS: &[&str] = &[
    "models/gemini-transcribe-live-1",
    "models/gemini-3.5-transcribe-live",
];
const VAD_SPEECH_RMS: f32 = 0.025;
const VAD_OPENING_GRACE_MS: u64 = 280;
const VAD_SPEECH_STREAK_REQUIRED: u8 = 4;
const TOGGLE_SILENCE_COMMIT_MS: u64 = 1600;
const CONTINUOUS_SILENCE_COMMIT_MS: u64 = 1100;
const MAX_UTTERANCE_SECS: u64 = 60;
const PTT_POST_ROLL_MS: u64 = 180;
const FINAL_WAIT_MS: u64 = 1100;
const SEGMENT_QUIET_MS: u64 = 180;
const PRE_ROLL_MAX_BYTES: usize = 11_200; // ~350 ms of 16kHz 16-bit mono PCM (32KB/s)

/// Deterministic silence-commit rule shared between Toggle, Continuous, and Push-to-Talk modes.
/// Prevents F8 keypress clicks, WO Mic ambient pops, and short mid-sentence breaths from cutting
/// off the user while allowing comfortable long sentences (up to 60s) or instant 2nd-F8 commit.
pub(crate) fn should_auto_commit_silence(
    ptt_mode: bool,
    continuous: bool,
    heard_speech: bool,
    elapsed_since_start_ms: u64,
    silence_elapsed_ms: u64,
) -> bool {
    if elapsed_since_start_ms >= MAX_UTTERANCE_SECS * 1000 {
        return true;
    }
    if ptt_mode || !heard_speech {
        return false;
    }
    if elapsed_since_start_ms < VAD_OPENING_GRACE_MS {
        return false;
    }
    let threshold_ms = if continuous {
        CONTINUOUS_SILENCE_COMMIT_MS
    } else {
        TOGGLE_SILENCE_COMMIT_MS
    };
    silence_elapsed_ms >= threshold_ms
}

/// Builds the deterministic `BidiGenerateContent` setup payload for live transcription.
///
/// Architectural rationale:
/// - `mode: "VERBATIM"` guarantees exact literal speech capture (never runs `SMART` Voice Editing
///   that misinterprets desktop commands like "bağla"/"sil"/"dəyiş" as text-editing instructions).
/// - `customVocabulary` is intentionally omitted in `VERBATIM` mode so the ASR decoder never
///   force-substitutes everyday Azerbaijani/Turkish syllables into biased vocabulary entries.
/// - `automaticActivityDetection.disabled = true` puts exact utterance boundaries under our own
///   Push-to-Talk key or local DC-blocked VAD (`activityStart` / `activityEnd`), preventing
///   mid-sentence cuts when the speaker briefly pauses between code-switched words.
pub(crate) fn build_setup_payload(model_id: &str, language: VoiceLanguage) -> Value {
    let mut t_cfg = json!({
        "mode": "VERBATIM",
    });
    let codes = language.codes();
    if !codes.is_empty() {
        t_cfg["languageCodes"] = json!(codes);
    }

    json!({
        "setup": {
            "model": model_id,
            "generationConfig": { "responseModalities": ["TEXT"] },
            "realtimeInputConfig": {
                "automaticActivityDetection": { "disabled": true }
            },
            "inputAudioTranscription": t_cfg
        }
    })
}

/// Runs either a single-shot utterance capture OR a continuous hands-free live coaching loop
/// with local CPU VAD gating (0 network bytes when silent, 350ms pre-roll so the first syllable
/// is never clipped, 650ms silence commit, stays active until toggled OFF).
#[allow(clippy::too_many_arguments)]
pub async fn run_voice_session(
    api_keys: Vec<String>,
    language: VoiceLanguage,
    vocabulary: Vec<String>,
    continuous: bool,
    ptt_mode: bool,
    state: SharedIslandState,
    event_tx: mpsc::UnboundedSender<VoiceEvent>,
    listening_flag: Arc<AtomicBool>,
    mut stop_rx: mpsc::UnboundedReceiver<()>,
    mut release_rx: mpsc::UnboundedReceiver<()>,
) -> Result<()> {
    let (_mic_stream, mut mic_rx) = start_mic_16k()?;

    if !continuous {
        let _ = capture_one_utterance(
            &api_keys,
            language,
            &vocabulary,
            Vec::new(),
            false,
            ptt_mode,
            &mut mic_rx,
            &state,
            &event_tx,
            &listening_flag,
            &mut stop_rx,
            &mut release_rx,
        )
        .await?;
        return Ok(());
    }

    // Continuous Hands-Free Mode: local VAD gate waits silently (0 network traffic) until speech,
    // streams the utterance to Gemini Live, commits after 650ms silence, then loops right back!
    let mut pre_roll: VecDeque<Vec<u8>> = VecDeque::with_capacity(24);
    let mut pre_roll_bytes: usize = 0;
    let mut speech_streak: u8 = 0;

    while listening_flag.load(Ordering::SeqCst) {
        if state.read().phase == IslandPhase::Ambient {
            state.update(|s| {
                s.phase = IslandPhase::Listening;
                s.status_line = format!("Voice Live ({})", language.badge());
            });
        }

        // Wait locally on CPU VAD until speech begins or user toggles Voice OFF.
        let mut triggered = false;
        while listening_flag.load(Ordering::SeqCst) {
            tokio::select! {
                _ = stop_rx.recv() => {
                    return Ok(());
                }
                maybe_chunk = mic_rx.recv() => {
                    let Some(chunk) = maybe_chunk else { return Ok(()); };
                    update_waveform(&state, chunk.rms);

                    pre_roll_bytes += chunk.pcm16_le.len();
                    pre_roll.push_back(chunk.pcm16_le);
                    while pre_roll_bytes > PRE_ROLL_MAX_BYTES {
                        if let Some(old) = pre_roll.pop_front() {
                            pre_roll_bytes = pre_roll_bytes.saturating_sub(old.len());
                        } else {
                            break;
                        }
                    }

                    if chunk.rms >= VAD_SPEECH_RMS {
                        speech_streak = speech_streak.saturating_add(1);
                        if speech_streak >= VAD_SPEECH_STREAK_REQUIRED {
                            triggered = true;
                            break;
                        }
                    } else {
                        speech_streak = 0;
                    }
                }
            }
        }

        if !triggered || !listening_flag.load(Ordering::SeqCst) {
            break;
        }

        // Flatten rolling pre-roll so the very first syllable reaches Gemini Live intact.
        let mut seed_pcm = Vec::with_capacity(pre_roll_bytes);
        while let Some(buf) = pre_roll.pop_front() {
            seed_pcm.extend_from_slice(&buf);
        }
        pre_roll_bytes = 0;
        speech_streak = 0;

        let keep_going = match capture_one_utterance(
            &api_keys,
            language,
            &vocabulary,
            seed_pcm,
            true,
            false,
            &mut mic_rx,
            &state,
            &event_tx,
            &listening_flag,
            &mut stop_rx,
            &mut release_rx,
        )
        .await
        {
            Ok(cont) => cont,
            Err(e) => {
                tracing::warn!("Continuous voice turn error (will keep mic live): {e:#}");
                let _ = event_tx.send(VoiceEvent::Error(format!("{e:#}")));
                tokio::time::sleep(Duration::from_millis(500)).await;
                listening_flag.load(Ordering::SeqCst)
            }
        };

        state.update(|s| {
            s.live_transcript.clear();
        });

        if !keep_going {
            break;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn capture_one_utterance(
    api_keys: &[String],
    language: VoiceLanguage,
    vocabulary: &[String],
    seed_pcm: Vec<u8>,
    continuous: bool,
    ptt_mode: bool,
    mic_rx: &mut mpsc::UnboundedReceiver<MicChunk>,
    state: &SharedIslandState,
    event_tx: &mpsc::UnboundedSender<VoiceEvent>,
    listening_flag: &Arc<AtomicBool>,
    stop_rx: &mut mpsc::UnboundedReceiver<()>,
    release_rx: &mut mpsc::UnboundedReceiver<()>,
) -> Result<bool> {
    let _ = vocabulary; // Intentionally unused in VERBATIM mode (prevents decoder word-substitution bias).
    let mut connected = None;
    let mut last_err = None;

    'outer: for &model_id in LIVE_MODELS {
        for key in api_keys {
            let url = format!(
                "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={key}"
            );
            let stream = match tokio_tungstenite::connect_async(&url).await {
                Ok((s, _)) => s,
                Err(e) => {
                    last_err = Some(e.to_string());
                    continue;
                }
            };
            let (mut write, mut read) = stream.split();

            let setup = build_setup_payload(model_id, language);
            if let Err(e) = write.send(Message::Text(setup.to_string().into())).await {
                last_err = Some(e.to_string());
                continue;
            }

            let setup_res = tokio::time::timeout(Duration::from_secs(4), async {
                while let Some(msg) = read.next().await {
                    let val: Option<Value> = match msg {
                        Ok(Message::Text(t)) => serde_json::from_str(&t).ok(),
                        Ok(Message::Binary(b)) => serde_json::from_slice(&b).ok(),
                        Ok(Message::Close(_)) | Err(_) => {
                            return Err(anyhow!("WebSocket closed during setup ({model_id})"));
                        }
                        _ => None,
                    };
                    if let Some(v) = val {
                        if v.get("setupComplete").is_some() {
                            return Ok(());
                        }
                        if let Some(err) = v.get("error") {
                            return Err(anyhow!("Setup error ({model_id}): {err}"));
                        }
                    }
                }
                Err(anyhow!("EOF during setup ({model_id})"))
            })
            .await;

            match setup_res {
                Ok(Ok(())) => {
                    connected = Some((write, read));
                    break 'outer;
                }
                Ok(Err(e)) => last_err = Some(e.to_string()),
                Err(_) => last_err = Some(format!("Setup timeout ({model_id})")),
            }
        }
    }

    let (mut write, mut read) = connected.ok_or_else(|| {
        anyhow!(
            "Failed to connect to Gemini Live Transcribe: {}",
            last_err.unwrap_or_else(|| "unknown error".into())
        )
    })?;

    // Open explicit client-controlled speech activity window (paired with `activityEnd` on commit).
    write
        .send(Message::Text(
            json!({ "realtimeInput": { "activityStart": {} } })
                .to_string()
                .into(),
        ))
        .await?;

    // Drain any PCM already captured during the WebSocket handshake so the very first syllable
    // spoken immediately after pressing F8 is NEVER clipped or delayed — WITHOUT letting the
    // physical F8 key-click or a single WO Mic ambient pop falsely arm silence-auto-commit!
    let mut pcm_buf: Vec<u8> = seed_pcm;
    let mut heard_speech = !pcm_buf.is_empty();
    let mut speech_streak: u8 = 0;
    let started = Instant::now();
    let mut last_voiced = Instant::now();
    while let Ok(chunk) = mic_rx.try_recv() {
        pcm_buf.extend_from_slice(&chunk.pcm16_le);
        update_waveform(state, chunk.rms);
    }

    let final_segments = Arc::new(Mutex::new(Vec::<String>::new()));
    let latest_interim = Arc::new(Mutex::new(String::new()));
    let finished_sending = Arc::new(AtomicBool::new(false));
    let has_transcript = Arc::new(AtomicBool::new(false));
    let last_transcript_ms = Arc::new(AtomicU64::new(0));
    let last_segment_at = Arc::new(Mutex::new(None::<Instant>));
    let done_notify = Arc::new(Notify::new());

    let segs_rx = Arc::clone(&final_segments);
    let interim_rx = Arc::clone(&latest_interim);
    let finished_rx = Arc::clone(&finished_sending);
    let has_tx_rx = Arc::clone(&has_transcript);
    let last_tx_ms_rx = Arc::clone(&last_transcript_ms);
    let last_seg_rx = Arc::clone(&last_segment_at);
    let notify_rx = Arc::clone(&done_notify);
    let state_rx = state.clone();
    let event_rx = event_tx.clone();
    let started_rx = started;

    let recv_handle = tokio::spawn(async move {
        while let Some(msg) = read.next().await {
            let val: Option<Value> = match msg {
                Ok(Message::Text(t)) => serde_json::from_str(&t).ok(),
                Ok(Message::Binary(b)) => serde_json::from_slice(&b).ok(),
                Ok(Message::Close(_)) | Err(_) => {
                    notify_rx.notify_one();
                    break;
                }
                _ => None,
            };
            let Some(sc) = val.as_ref().and_then(|v| v.get("serverContent")) else {
                continue;
            };

            if let Some(txt) = sc
                .get("interimInputTranscription")
                .and_then(|x| x.get("text"))
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                has_tx_rx.store(true, Ordering::SeqCst);
                last_tx_ms_rx.store(started_rx.elapsed().as_millis() as u64, Ordering::SeqCst);
                *interim_rx.lock() = txt.to_string();
                let preview = compose_transcript(&segs_rx.lock(), txt);
                state_rx.update(|s| s.live_transcript = preview.clone());
                let _ = event_rx.send(VoiceEvent::Interim(preview));
            }

            if let Some(seg) = sc
                .get("inputTranscription")
                .and_then(|x| x.get("text"))
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                has_tx_rx.store(true, Ordering::SeqCst);
                last_tx_ms_rx.store(started_rx.elapsed().as_millis() as u64, Ordering::SeqCst);
                segs_rx.lock().push(seg.to_string());
                interim_rx.lock().clear();
                *last_seg_rx.lock() = Some(Instant::now());
                let preview = compose_transcript(&segs_rx.lock(), "");
                state_rx.update(|s| s.live_transcript = preview);
                // Do NOT break on the first segment! Multi-clause utterances often arrive as 2+
                // `inputTranscription` frames before `turnComplete`/`generationComplete`.
            }

            if (sc
                .get("turnComplete")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
                || sc
                    .get("generationComplete")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false))
                && finished_rx.load(Ordering::SeqCst)
            {
                notify_rx.notify_one();
                break;
            }
        }
    });

    let b64 = base64::engine::general_purpose::STANDARD;
    // 40 ms live framing keeps interim subtitles snappy while avoiding tiny packet overhead.
    let mut flush_tick = tokio::time::interval(Duration::from_millis(40));
    let mut explicitly_stopped = false;
    let mut manual_commit_deadline: Option<Instant> = None;
    let mut last_seen_tx_ms: u64 = 0;

    loop {
        tokio::select! {
            _ = stop_rx.recv() => {
                explicitly_stopped = true;
                break;
            }
            _ = release_rx.recv(), if !continuous && manual_commit_deadline.is_none() => {
                // Keep capturing for 180 ms post-roll after PTT release or 2nd F8 Toggle press
                // so trailing syllables still inside WASAPI/WO Mic buffers are never clipped.
                manual_commit_deadline = Some(Instant::now() + Duration::from_millis(PTT_POST_ROLL_MS));
            }
            maybe_chunk = mic_rx.recv() => {
                let Some(chunk) = maybe_chunk else {
                    explicitly_stopped = true;
                    break;
                };
                pcm_buf.extend_from_slice(&chunk.pcm16_le);
                let elapsed_ms = started.elapsed().as_millis() as u64;
                if elapsed_ms >= VAD_OPENING_GRACE_MS {
                    if chunk.rms >= VAD_SPEECH_RMS {
                        speech_streak = speech_streak.saturating_add(1);
                        if speech_streak >= VAD_SPEECH_STREAK_REQUIRED {
                            heard_speech = true;
                            last_voiced = Instant::now();
                        }
                    } else {
                        speech_streak = 0;
                    }
                }
                update_waveform(state, chunk.rms);
            }
            _ = flush_tick.tick() => {
                if !listening_flag.load(Ordering::SeqCst) {
                    explicitly_stopped = true;
                    break;
                }
                // Transcript-assisted VAD: if Gemini heard quiet speech even below RMS threshold,
                // mark `heard_speech = true` and refresh `last_voiced` whenever new words arrive!
                if has_transcript.load(Ordering::SeqCst) {
                    heard_speech = true;
                    let tx_ms = last_transcript_ms.load(Ordering::SeqCst);
                    if tx_ms > last_seen_tx_ms {
                        last_seen_tx_ms = tx_ms;
                        last_voiced = Instant::now();
                    }
                }
                if !pcm_buf.is_empty() {
                    let payload = json!({
                        "realtimeInput": {
                            "audio": {
                                "mimeType": "audio/pcm;rate=16000",
                                "data": b64.encode(&pcm_buf)
                            }
                        }
                    });
                    pcm_buf.clear();
                    if write.send(Message::Text(payload.to_string().into())).await.is_err() {
                        break;
                    }
                }
                if let Some(dl) = manual_commit_deadline
                    && Instant::now() >= dl
                {
                    break;
                }
                if should_auto_commit_silence(
                    ptt_mode,
                    continuous,
                    heard_speech,
                    started.elapsed().as_millis() as u64,
                    last_voiced.elapsed().as_millis() as u64,
                ) {
                    break;
                }
            }
        }
    }

    if explicitly_stopped {
        // Explicit abort (Esc / StopTask / OpenDrawer / "dayan" reflex): close cleanly WITHOUT
        // emitting a partial `VoiceEvent::Final` command!
        recv_handle.abort();
        let _ = write.close().await;
        return Ok(false);
    }

    if !pcm_buf.is_empty() {
        let payload = json!({
            "realtimeInput": {
                "audio": {
                    "mimeType": "audio/pcm;rate=16000",
                    "data": b64.encode(&pcm_buf)
                }
            }
        });
        let _ = write.send(Message::Text(payload.to_string().into())).await;
    }

    finished_sending.store(true, Ordering::SeqCst);
    // Close our explicit client-controlled speech window so Gemini finalizes the whole utterance cleanly.
    let _ = write
        .send(Message::Text(
            json!({ "realtimeInput": { "activityEnd": {} } })
                .to_string()
                .into(),
        ))
        .await;

    // Wait for `turnComplete`/`generationComplete`, OR a clean quiet tail (380ms) after the last
    // finalized segment arrives so multi-segment sentences never truncate AND never hang!
    let wait_deadline = Instant::now() + Duration::from_millis(FINAL_WAIT_MS);
    loop {
        if Instant::now() >= wait_deadline {
            break;
        }
        if let Some(t_seg) = *last_segment_at.lock()
            && t_seg.elapsed() >= Duration::from_millis(SEGMENT_QUIET_MS)
        {
            break;
        }
        let step = wait_deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(60));
        if tokio::time::timeout(step, done_notify.notified())
            .await
            .is_ok()
        {
            break;
        }
    }
    recv_handle.abort();
    let _ = write.close().await;

    let final_text = compose_transcript(&final_segments.lock(), &latest_interim.lock());
    if !final_text.is_empty() {
        let _ = event_tx.send(VoiceEvent::Final(final_text));
    }

    Ok(!explicitly_stopped && listening_flag.load(Ordering::SeqCst))
}

fn update_waveform(state: &SharedIslandState, rms: f32) {
    state.update(|s| {
        s.rms = rms;
        s.waveform.rotate_left(1);
        s.waveform[15] = (rms * 24.0).clamp(0.08, 1.0);
    });
}

fn compose_transcript(segments: &[String], interim: &str) -> String {
    let committed = segments
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let tail = interim.trim();
    if committed.is_empty() {
        tail.to_string()
    } else if tail.is_empty() {
        committed
    } else {
        format!("{committed} {tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_payload_uses_verbatim_manual_vad_and_omits_custom_vocab() {
        let p = build_setup_payload("models/gemini-transcribe-live-1", VoiceLanguage::AzEn);
        let setup = &p["setup"];
        assert_eq!(setup["model"], "models/gemini-transcribe-live-1");
        assert_eq!(
            setup["realtimeInputConfig"]["automaticActivityDetection"]["disabled"],
            true
        );
        let t_cfg = &setup["inputAudioTranscription"];
        assert_eq!(t_cfg["mode"], "VERBATIM");
        assert!(t_cfg.get("customVocabulary").is_none());
        // AzEn explicitly pins AZ/TR/EN so short Azerbaijani phrases never drift into Persian/Hebrew!
        assert_eq!(
            t_cfg["languageCodes"],
            json!(["az-AZ", "tr-TR", "en-US"])
        );

        let p_tr = build_setup_payload("models/gemini-transcribe-live-1", VoiceLanguage::TrEn);
        assert_eq!(
            p_tr["setup"]["inputAudioTranscription"]["languageCodes"],
            json!(["tr-TR", "en-US"])
        );
    }

    #[test]
    fn silence_commit_prevents_instant_f8_close_and_allows_long_pauses() {
        // Opening 280ms grace window NEVER commits even if heard_speech was set
        assert!(!should_auto_commit_silence(false, false, true, 150, 2000));
        // Before user actually starts speaking, Toggle mode stays open calmly (does NOT close!)
        assert!(!should_auto_commit_silence(false, false, false, 4000, 4000));
        // Short 450ms–1200ms mid-sentence breath in Toggle mode NEVER cuts user off
        assert!(!should_auto_commit_silence(false, false, true, 3000, 450));
        assert!(!should_auto_commit_silence(false, false, true, 5000, 1200));
        // 1600ms+ real silence after speech commits cleanly in Toggle mode
        assert!(should_auto_commit_silence(false, false, true, 5000, 1600));
        // Continuous mode commits slightly snappier (1100ms)
        assert!(!should_auto_commit_silence(false, true, true, 4000, 900));
        assert!(should_auto_commit_silence(false, true, true, 4000, 1100));
        // Push-to-Talk never auto-commits on silence (waits for release or 60s hard cap)
        assert!(!should_auto_commit_silence(true, false, true, 15_000, 10_000));
        assert!(should_auto_commit_silence(true, false, true, 60_000, 0));
    }

    #[test]
    fn compose_transcript_merges_segments_and_interim_cleanly() {
        assert_eq!(compose_transcript(&[], "salam"), "salam");
        assert_eq!(
            compose_transcript(&["Opera GX aç".into()], "YouTube gir"),
            "Opera GX aç YouTube gir"
        );
        assert_eq!(
            compose_transcript(&["bağla".into(), "  ".into()], ""),
            "bağla"
        );
    }
}
