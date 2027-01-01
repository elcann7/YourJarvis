#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;
use jarvis_agent::{
    JarvisOrchestrator, LiveModeController, MidSpeechPreExecSession,
    current_non_self_foreground_hwnd, is_current_process_elevated, relaunch_as_admin,
    set_annotation_hook,
};
use jarvis_core::{
    AmbientWatchMode, IslandCommand, IslandPhase, IslandSnapshot, JarvisConfig, ReflexIntent,
    ReflexMatcher, SharedIslandState, VoiceMode,
};
use jarvis_decisions::SystemOneEngine;
use jarvis_input::{
    UserYieldMonitor, detect_active_anticheat, set_cursor_hook, set_ignored_voice_hotkey,
};
use jarvis_island::{
    clear_screen_annotations, cursor_click_at, cursor_drag_to, cursor_move_to, cursor_say,
    push_screen_annotation, rebind_voice_hotkey, run_annotation_overlay_thread,
    run_cursor_overlay_thread, run_island_thread, set_ptt_mode, set_virtual_cursor_enabled,
    shutdown_annotation_overlay, shutdown_cursor_overlay, shutdown_island, wake_island,
};
use jarvis_studio::{StudioHandle, run_studio_event_loop};
use jarvis_vision::{
    capture_luma_thumb, capture_region_rgb, compare_thumbs, enumerate_sensitive_window_rects,
    ocr_captured_image, redact_rects_in_image, window_rect_for_hwnd,
};
use jarvis_voice::{VoiceController, VoiceEvent};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, SW_RESTORE, SetForegroundWindow,
    ShowWindow,
};
use windows::core::w;

struct SingleInstanceGuard {
    handle: Option<HANDLE>,
}

// Windows mutex HANDLE is safe to transfer across threads for clean release before UAC relaunch.
unsafe impl Send for SingleInstanceGuard {}

impl SingleInstanceGuard {
    fn acquire(is_relaunch: bool) -> Option<Self> {
        let max_attempts = if is_relaunch { 25 } else { 1 };
        for attempt in 0..max_attempts {
            unsafe {
                let Ok(h) = CreateMutexW(None, false, w!("Local\\YourJarvis_SingleInstance_v1"))
                else {
                    return Some(Self { handle: None });
                };
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(h);
                    if attempt + 1 < max_attempts {
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    // Bring existing Novcept Studio window to front so user sees it immediately.
                    let existing = FindWindowW(None, w!("Novcept Studio"))
                        .ok()
                        .filter(|h| !h.0.is_null())
                        .or_else(|| {
                            FindWindowW(None, w!("YourJarvis Studio"))
                                .ok()
                                .filter(|h| !h.0.is_null())
                        });
                    if let Some(hwnd) = existing {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    }
                    return None;
                }
                return Some(Self { handle: Some(h) });
            }
        }
        None
    }

    fn release(&mut self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.release();
    }
}

fn main() -> Result<()> {
    let is_relaunch = std::env::args().any(|a| a == "--relaunch");
    let Some(instance_guard) = SingleInstanceGuard::acquire(is_relaunch) else {
        return Ok(());
    };
    let instance_guard = Arc::new(Mutex::new(Some(instance_guard)));

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cfg = Arc::new(Mutex::new(JarvisConfig::load_or_default()));
    let initial_cfg = cfg.lock().clone();
    let sys1 = SystemOneEngine::from_config(&initial_cfg);
    let reflexes = ReflexMatcher::from_embedded();

    let state = SharedIslandState::new(IslandSnapshot {
        phase: IslandPhase::Ambient,
        provider: initial_cfg.provider,
        action_mode: initial_cfg.action_mode,
        voice_language: initial_cfg.voice_language,
        privacy_shield: initial_cfg.privacy_shield,
        user_yield: initial_cfg.user_yield,
        floating_notch: initial_cfg.floating_notch,
        tier_badge: sys1.status_badge().to_string(),
        provider_status: format!("Connecting {}…", initial_cfg.provider.display_name()),
        ambient_status: if initial_cfg.ambient_watch {
            "Standby".into()
        } else {
            "Off".into()
        },
        is_admin: is_current_process_elevated(),
        ..Default::default()
    });

    set_ignored_voice_hotkey(&initial_cfg.toggle_hotkey);
    let user_yield = match UserYieldMonitor::start() {
        Ok(m) => Some(Arc::new(m)),
        Err(e) => {
            tracing::warn!("UserYieldMonitor unavailable ({e:#}); continuing without physical hook");
            None
        }
    };
    let anticheat_active = Arc::new(Mutex::new(None::<String>));
    let task_cancel = Arc::new(AtomicBool::new(false));

    let orchestrator = JarvisOrchestrator::new(
        state.clone(),
        sys1,
        reflexes.clone(),
        Arc::clone(&cfg),
        user_yield.clone(),
        Arc::clone(&anticheat_active),
        Arc::clone(&task_cancel),
    );

    // Keep Notch, Animations & AI Cursor visible in user PrintScreen/OBS recordings while
    // automatically excluding them during Novcept's own 16ms AI screenshot captures!
    jarvis_vision::set_capture_exclude_hook(jarvis_island::set_overlays_excluded_from_capture);
    // Notch Auto-Dodge: automatically make the top Notch click-through for 8ms whenever Novcept
    // clicks browser tabs or top-bar UI behind the Notch (y <= 110).
    jarvis_input::set_notch_dodge_hook(jarvis_island::set_notch_click_through);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;

    // Pre-warm Antigravity ACP (`agy acp`) in the background so first command has ~0ms cold boot.
    let warm_orch = orchestrator.clone();
    rt.spawn(async move {
        warm_orch.warm_connect().await;
        wake_island();
    });

    // Continuously remember the last non-YourJarvis foreground HWND so Drawer/Studio never steal target focus.
    let fg_state = state.clone();
    rt.spawn(async move {
        let my_pid = unsafe { GetCurrentProcessId() };
        let mut tick = tokio::time::interval(Duration::from_millis(350));
        loop {
            tick.tick().await;
            let fg = unsafe { GetForegroundWindow() };
            if !fg.0.is_null() {
                let mut pid = 0u32;
                unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
                if pid != 0 && pid != my_pid {
                    let raw = fg.0 as isize;
                    if fg_state.read().target_hwnd != raw {
                        fg_state.update(|s| s.target_hwnd = raw);
                    }
                }
            }
        }
    });

    // Background 2-second Anti-Cheat Auto-Sleep guard.
    let ac_state = state.clone();
    let ac_slot = Arc::clone(&anticheat_active);
    let ac_cancel = Arc::clone(&task_cancel);
    rt.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tick.tick().await;
            let detected = tokio::task::spawn_blocking(detect_active_anticheat)
                .await
                .ok()
                .flatten();
            let mut slot = ac_slot.lock();
            if *slot != detected {
                if let Some(ref proc_name) = detected {
                    ac_cancel.store(true, Ordering::SeqCst);
                    ac_state.update(|s| {
                        s.phase = IslandPhase::Yielded;
                        s.status_line = format!("Auto-Sleep ({proc_name})");
                    });
                    wake_island();
                } else if slot.is_some() {
                    ac_state.update(|s| {
                        if s.phase == IslandPhase::Yielded {
                            s.phase = IslandPhase::Ambient;
                            s.status_line = "Ready".into();
                        }
                    });
                    wake_island();
                }
                *slot = detected;
            }
        }
    });

    // Wire the 120 Hz click-through virtual cursor overlay to every synthetic mouse action.
    set_cursor_hook(|x, y, kind| match kind {
        1 => cursor_click_at(x, y),
        2 => cursor_drag_to(x, y, 260),
        _ => cursor_move_to(x, y),
    });
    set_virtual_cursor_enabled(initial_cfg.virtual_cursor);
    set_ptt_mode(initial_cfg.voice_mode == VoiceMode::PushToTalk);
    let cursor_thread = run_cursor_overlay_thread().ok();

    // Wire the full-screen click-through dynamic annotation overlay (0% CPU when empty).
    set_annotation_hook(|ann, clear_prev| match ann {
        Some(a) => push_screen_annotation(a, clear_prev),
        None => clear_screen_annotations(),
    });
    let annot_thread = run_annotation_overlay_thread().ok();

    // Ambient Screen Watch (`Standby -> Awake 90s` sliding window, UserYield-independent,
    // 0 LLM tokens at idle via local luma diff + offline Windows.Media.Ocr + free DEC-2 filter).
    let amb_state = state.clone();
    let amb_cfg = Arc::clone(&cfg);
    let amb_orch = orchestrator.clone();
    rt.spawn(async move {
        let mut last_hwnd: isize = 0;
        let mut last_thumb: Option<jarvis_vision::LumaThumb> = None;
        let mut seen_lines: HashSet<String> = HashSet::new();
        let mut awake_until: Option<Instant> = None;
        let mut last_dispatched = String::new();
        let mut last_dispatch_at = Instant::now() - Duration::from_secs(30);

        loop {
            tokio::time::sleep(Duration::from_millis(1250)).await;
            let cfg_snap = amb_cfg.lock().clone();
            if !cfg_snap.ambient_watch {
                if awake_until.is_some() || last_thumb.is_some() {
                    awake_until = None;
                    last_thumb = None;
                    seen_lines.clear();
                    amb_state.update(|s| s.ambient_status = "Off".into());
                }
                continue;
            }

            let is_awake = awake_until.is_some_and(|t| Instant::now() < t);
            if !is_awake && awake_until.is_some() {
                awake_until = None;
            }
            let desired_status = if is_awake { "Awake" } else { "Standby" };
            if amb_state.read().ambient_status != desired_status {
                amb_state.update(|s| s.ambient_status = desired_status.into());
            }

            let cur_phase = amb_state.read().phase;
            if matches!(cur_phase, IslandPhase::Working | IslandPhase::Listening) {
                continue;
            }

            let Some(fg_hwnd) = current_non_self_foreground_hwnd() else {
                continue;
            };
            let Some(rect) = window_rect_for_hwnd(fg_hwnd) else {
                continue;
            };

            let thumb_opt = tokio::task::spawn_blocking(move || capture_luma_thumb(rect).ok())
                .await
                .ok()
                .flatten();
            let Some(thumb) = thumb_opt else {
                continue;
            };

            if fg_hwnd != last_hwnd {
                last_hwnd = fg_hwnd;
                last_thumb = Some(thumb);
                // Seed existing lines on newly focused window so old text never triggers,
                // EXCEPT leave any newly typed wake-word line eligible if user switched right
                // into a quick search bar and typed immediately.
                let shield = cfg_snap.privacy_shield;
                if let Ok(Ok(items)) = tokio::task::spawn_blocking(move || -> Result<Vec<_>> {
                    let mut img = capture_region_rgb(rect, 1280, 720)?;
                    if shield {
                        let sens = enumerate_sensitive_window_rects();
                        let _ = redact_rects_in_image(&mut img, &sens);
                    }
                    ocr_captured_image(&img, 45)
                })
                .await
                {
                    seen_lines = items
                        .into_iter()
                        .map(|i| i.text.trim().to_ascii_lowercase())
                        .filter(|k| {
                            !(cfg_snap.ambient_mode == AmbientWatchMode::WakeWord
                                && (k.starts_with("jarvis ") || k.starts_with("carvis ")))
                        })
                        .collect();
                }
                continue;
            }

            let changed = last_thumb.as_ref().is_none_or(|prev| {
                let d = compare_thumbs(prev, &thumb);
                d.changed_tiles > 0 || d.global_mad >= 1.5
            });
            if !changed {
                continue;
            }
            last_thumb = Some(thumb);

            // Brief pause so user finishes typing the current sentence before offline OCR runs.
            tokio::time::sleep(Duration::from_millis(850)).await;
            let shield = cfg_snap.privacy_shield;
            let ocr_items = tokio::task::spawn_blocking(move || -> Result<Vec<_>> {
                let mut img = capture_region_rgb(rect, 1280, 720)?;
                if shield {
                    let sens = enumerate_sensitive_window_rects();
                    let _ = redact_rects_in_image(&mut img, &sens);
                }
                ocr_captured_image(&img, 45)
            })
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();

            let mut fresh_lines: Vec<String> = Vec::new();
            let mut next_seen: HashSet<String> = HashSet::new();
            for item in ocr_items {
                let trimmed = item.text.trim();
                let key = trimmed.to_ascii_lowercase();
                if trimmed.len() >= 4 && !seen_lines.contains(&key) {
                    fresh_lines.push(trimmed.to_string());
                }
                next_seen.insert(key);
            }
            seen_lines = next_seen;

            if fresh_lines.is_empty() {
                continue;
            }

            // Pick the best candidate line across ALL fresh OCR lines (never just `.last()`,
            // because search results/status bars often render below the user's input line!).
            let candidate_line = if is_awake {
                fresh_lines
                    .iter()
                    .find(|l| {
                        let lo = l.to_ascii_lowercase();
                        lo == "yat" || lo == "sleep" || lo == "ambient stop" || lo.contains("jarvis")
                    })
                    .or_else(|| fresh_lines.first())
                    .cloned()
            } else if cfg_snap.ambient_mode == AmbientWatchMode::WakeWord {
                fresh_lines
                    .iter()
                    .find(|l| {
                        let lo = l.to_ascii_lowercase();
                        lo.contains("jarvis") || lo.contains("carvis")
                    })
                    .cloned()
            } else {
                fresh_lines.first().cloned()
            };

            let Some(newest_line) = candidate_line else {
                continue;
            };
            if newest_line.eq_ignore_ascii_case(&last_dispatched)
                && last_dispatch_at.elapsed() < Duration::from_secs(8)
            {
                continue;
            }

            let low = newest_line.to_ascii_lowercase();
            if is_awake
                && (low == "yat"
                    || low == "sleep"
                    || low == "ambient stop"
                    || low.contains("jarvis yat"))
            {
                awake_until = None;
                amb_state.update(|s| s.ambient_status = "Standby".into());
                continue;
            }

            let should_trigger = if is_awake {
                // Even while Awake, NEVER dispatch random YouTube titles, chips, or OCR noise
                // ("Alp— ç- 30M", "Termş", "Ga ming") — require real sentence length + free DEC-2
                // assistant-intent check (0 output tokens)!
                let words = newest_line.split_whitespace().count();
                let looks_like_command = newest_line.len() >= 8 && words >= 2;
                if !looks_like_command {
                    false
                } else {
                    let s1 = SystemOneEngine::from_config(&cfg_snap);
                    if s1.gemini.is_some() {
                        match tokio::time::timeout(
                            Duration::from_millis(650),
                            s1.route_utterance(&newest_line),
                        )
                        .await
                        {
                            Ok(Ok(Some(r))) => r.for_assistant_prob >= 0.72,
                            _ => false,
                        }
                    } else {
                        // Without DEC-2 key, require at least 3 words to avoid garbage OCR.
                        words >= 3
                    }
                }
            } else {
                match cfg_snap.ambient_mode {
                    AmbientWatchMode::WakeWord => {
                        low.contains("jarvis") || low.contains("carvis")
                    }
                    AmbientWatchMode::AutoDec2 => {
                        let s1 = SystemOneEngine::from_config(&cfg_snap);
                        match tokio::time::timeout(
                            Duration::from_millis(600),
                            s1.route_utterance(&newest_line),
                        )
                        .await
                        {
                            Ok(Ok(Some(r))) => r.for_assistant_prob >= 0.85,
                            _ => false,
                        }
                    }
                }
            };

            if should_trigger {
                awake_until = Some(Instant::now() + Duration::from_secs(90));
                last_dispatched = newest_line.clone();
                last_dispatch_at = Instant::now();
                amb_state.update(|s| s.ambient_status = "Awake".into());
                let orch = amb_orch.clone();
                let hint = Some(
                    "User typed this directly on screen while Ambient Watch is active — if it is a question/acknowledgment, reply visibly on screen using `annotate_screen(kind:\"text\")` as well as `done`; if it is an action command, execute it cleanly.".to_string(),
                );
                tokio::spawn(async move {
                    orch.execute_goal_with_hint(newest_line, fg_hwnd, hint).await;
                    wake_island();
                });
            }
        }
    });

    // Surface AI's short final replies right beside the virtual cursor as a sleek black speech bubble.
    let b_state = state.clone();
    rt.spawn(async move {
        let mut last_answer = String::new();
        let mut tick = tokio::time::interval(Duration::from_millis(180));
        loop {
            tick.tick().await;
            let ans = {
                let s = b_state.read();
                if s.phase == IslandPhase::Answer {
                    s.answer_text.clone()
                } else {
                    String::new()
                }
            };
            if !ans.is_empty() && ans != last_answer {
                last_answer = ans.clone();
                cursor_say(&ans);
            } else if ans.is_empty() && !last_answer.is_empty() {
                last_answer.clear();
            }
        }
    });

    // Scoped UserYield is now handled cleanly and quietly inside `orchestrator.rs` ONLY while
    // physically moving/clicking/typing (no alarming "Waiting for your mouse…" banner).
    let _ = &user_yield;

    let studio_slot: Arc<Mutex<Option<StudioHandle>>> = Arc::new(Mutex::new(None));
    let studio_for_live = Arc::clone(&studio_slot);

    let (voice_tx, mut voice_rx) = tokio::sync::mpsc::unbounded_channel::<VoiceEvent>();
    let voice = VoiceController::new(state.clone(), voice_tx);
    let live_mode = LiveModeController::new(
        state.clone(),
        Arc::clone(&cfg),
        orchestrator.clone(),
        wake_island,
        move || {
            if let Some(handle) = studio_for_live.lock().as_ref() {
                handle.show();
            }
        },
    );
    let (cmd_tx, cmd_rx) = mpsc::channel::<IslandCommand>();

    // Async voice stream -> non-blocking orchestrator loop (allows real-time live coaching while Working!).
    let v_orch = orchestrator.clone();
    let v_state = state.clone();
    let v_cfg = Arc::clone(&cfg);
    let v_voice = voice.clone();
    let v_reflex = reflexes.clone();
    let v_cancel = Arc::clone(&task_cancel);
    rt.spawn(async move {
        let preexec_session = Arc::new(Mutex::new(MidSpeechPreExecSession::default()));
        let mut last_final_text = String::new();
        let mut last_final_at = std::time::Instant::now() - Duration::from_secs(10);

        while let Some(ev) = voice_rx.recv().await {
            match ev {
                VoiceEvent::Interim(txt) => {
                    wake_island();
                    if let Some(ReflexIntent::Stop) = v_reflex.classify(&txt) {
                        v_cancel.store(true, Ordering::SeqCst);
                        preexec_session.lock().reset();
                        if !v_cfg.lock().continuous_voice {
                            v_voice.stop();
                        }
                        v_state.update(|s| {
                            s.phase = if s.voice_active {
                                IslandPhase::Listening
                            } else {
                                IslandPhase::Ambient
                            };
                            s.status_line = "Stopped".into();
                            s.live_transcript.clear();
                        });
                        wake_island();
                        continue;
                    }

                    // Multi-clause predictive mid-speech execution: executes completed safe clauses
                    // (open/focus app, switch site/tab, snap left/right) live WHILE the user is
                    // still speaking the rest of the sentence!
                    let steering_on = v_cfg.lock().fast_voice_steering;
                    if steering_on && v_state.read().phase != IslandPhase::Working {
                        let txt_owned = txt.clone();
                        let sess_bg = Arc::clone(&preexec_session);
                        if let Ok(hits) = tokio::task::spawn_blocking(move || {
                            sess_bg.lock().process_interim(&txt_owned)
                        })
                        .await
                        {
                            for (desc, new_hwnd) in hits {
                                if new_hwnd != 0 {
                                    v_state.update(|s| s.target_hwnd = new_hwnd);
                                }
                                v_state.update(|s| s.status_line = desc);
                                wake_island();
                            }
                        }
                    }
                }
                VoiceEvent::Final(txt) => {
                    let clean_txt = txt.trim().to_string();
                    let has_alnum = clean_txt.chars().any(|c| c.is_alphanumeric());
                    if !has_alnum
                        || (clean_txt.eq_ignore_ascii_case(&last_final_text)
                            && last_final_at.elapsed() < Duration::from_millis(1500))
                    {
                        preexec_session.lock().reset();
                        continue;
                    }
                    last_final_text = clean_txt.clone();
                    last_final_at = std::time::Instant::now();

                    let (pre_hwnd, hint) = {
                        let mut sess = preexec_session.lock();
                        let h = sess.last_target_hwnd();
                        let note = sess.take_brain_hint();
                        (h, note)
                    };
                    let target = if pre_hwnd != 0 {
                        pre_hwnd
                    } else {
                        v_state.read().target_hwnd
                    };
                    let orch = v_orch.clone();
                    // Spawn non-blocking so continuous voice stays live while Novcept executes!
                    tokio::spawn(async move {
                        orch.execute_goal_with_hint(clean_txt, target, hint).await;
                        wake_island();
                    });
                }
                VoiceEvent::Error(err) => {
                    preexec_session.lock().reset();
                    tracing::warn!("Voice error: {err}");
                    wake_island();
                }
            }
        }
    });

    // Apply saved voice hotkey before spawning the Win32 Dynamic Notch thread.
    rebind_voice_hotkey(&initial_cfg.toggle_hotkey);

    // Launch the native 120Hz MacBook Pro Dynamic Notch on its own Win32 GUI thread.
    let island_thread = run_island_thread(state.clone(), cmd_tx.clone())?;

    let studio_for_cmd = Arc::clone(&studio_slot);
    let studio_on_ready = Arc::clone(&studio_slot);
    let guard_for_cmd = Arc::clone(&instance_guard);

    // Command router bridging Notch + Studio IPC into Voice / Agent / Config.
    let rt_handle = rt.handle().clone();
    let c_state = state.clone();
    let c_cfg = Arc::clone(&cfg);
    let c_voice = voice.clone();
    let c_live = live_mode.clone();
    let c_orch = orchestrator.clone();
    let c_cancel = Arc::clone(&task_cancel);
    let c_yield = user_yield.clone();

    std::thread::Builder::new()
        .name("jarvis-cmd-router".into())
        .spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    IslandCommand::ToggleVoice => {
                        // When Live Mode is active, your configured voice hotkey toggles ONLY
                        // Live microphone mute without closing the 60-min Live session!
                        if c_live.is_active() {
                            c_live.toggle_mic_mute();
                            wake_island();
                            continue;
                        }
                        let snap_cfg = c_cfg.lock().clone();
                        let lang = snap_cfg.voice_language;
                        if let Err(e) = c_voice.toggle(&snap_cfg, lang, &rt_handle) {
                            c_state.update(|s| s.last_error = Some(format!("{e:#}")));
                        }
                        wake_island();
                    }
                    IslandCommand::ToggleLiveMode => {
                        if !c_live.is_active() {
                            c_voice.stop();
                        }
                        if let Err(e) = c_live.toggle(&rt_handle) {
                            c_state.update(|s| s.last_error = Some(format!("{e:#}")));
                        }
                        wake_island();
                    }
                    IslandCommand::ToggleLiveMicMute => {
                        c_live.toggle_mic_mute();
                        wake_island();
                    }
                    IslandCommand::StartPtt => {
                        // Push-to-Talk Hold inside Live Mode: unmute mic while holding key!
                        if c_live.is_active() {
                            c_live.set_mic_muted(false);
                            wake_island();
                            continue;
                        }
                        let snap_cfg = c_cfg.lock().clone();
                        let lang = snap_cfg.voice_language;
                        if let Err(e) = c_voice.start_ptt(&snap_cfg, lang, &rt_handle) {
                            c_state.update(|s| s.last_error = Some(format!("{e:#}")));
                        }
                        wake_island();
                    }
                    IslandCommand::ReleasePtt => {
                        // Push-to-Talk Release inside Live Mode: re-mute + 0ms audioStreamEnd!
                        if c_live.is_active() {
                            c_live.set_mic_muted(true);
                            wake_island();
                            continue;
                        }
                        c_voice.release_ptt();
                        wake_island();
                    }
                    IslandCommand::ApprovePending => {
                        let orch = c_orch.clone();
                        let target = c_state.read().target_hwnd;
                        rt_handle.spawn(async move {
                            orch.approve_pending(target).await;
                            wake_island();
                        });
                    }
                    IslandCommand::CancelPending => {
                        c_orch.cancel_pending();
                        wake_island();
                    }
                    IslandCommand::OpenDrawer => {
                        c_voice.stop();
                        c_state.update(|s| {
                            s.phase = IslandPhase::Drawer;
                            s.last_error = None;
                        });
                        wake_island();
                    }
                    IslandCommand::OpenStudio => {
                        if let Some(handle) = studio_for_cmd.lock().as_ref() {
                            handle.show();
                        }
                    }
                    IslandCommand::CloseToAmbient => {
                        c_cancel.store(true, Ordering::SeqCst);
                        c_voice.stop();
                        c_live.stop();
                        c_state.update(|s| {
                            s.phase = IslandPhase::Ambient;
                            s.status_line = "Ready".into();
                            s.live_transcript.clear();
                            s.input_draft.clear();
                        });
                        wake_island();
                    }
                    IslandCommand::StopTask => {
                        c_cancel.store(true, Ordering::SeqCst);
                        c_voice.stop();
                        c_live.stop();
                        c_state.update(|s| {
                            s.phase = IslandPhase::Ambient;
                            s.status_line = "Stopped".into();
                            s.live_transcript.clear();
                        });
                        wake_island();
                    }
                    IslandCommand::NewSession => {
                        c_cancel.store(true, Ordering::SeqCst);
                        let orch = c_orch.clone();
                        rt_handle.spawn(async move {
                            orch.new_session().await;
                            wake_island();
                        });
                    }
                    IslandCommand::CycleActionMode => {
                        let next = {
                            let mut g = c_cfg.lock();
                            g.action_mode = g.action_mode.next();
                            let _ = g.save();
                            g.action_mode
                        };
                        c_state.update(|s| s.action_mode = next);
                        wake_island();
                    }
                    IslandCommand::CycleLanguage => {
                        let next = {
                            let mut g = c_cfg.lock();
                            g.voice_language = g.voice_language.next();
                            let _ = g.save();
                            g.voice_language
                        };
                        c_state.update(|s| s.voice_language = next);
                        wake_island();
                    }
                    IslandCommand::TogglePrivacyShield => {
                        let next = {
                            let mut g = c_cfg.lock();
                            g.privacy_shield = !g.privacy_shield;
                            let _ = g.save();
                            g.privacy_shield
                        };
                        c_state.update(|s| s.privacy_shield = next);
                        wake_island();
                    }
                    IslandCommand::ToggleFloatingNotch => {
                        let next = {
                            let mut g = c_cfg.lock();
                            g.floating_notch = !g.floating_notch;
                            let _ = g.save();
                            g.floating_notch
                        };
                        c_state.update(|s| s.floating_notch = next);
                        wake_island();
                    }
                    IslandCommand::UpdateConfig(new_cfg) => {
                        let prev_hotkey = {
                            let mut g = c_cfg.lock();
                            let prev = g.toggle_hotkey.clone();
                            *g = new_cfg.clone();
                            let _ = g.save();
                            prev
                        };
                        if prev_hotkey != new_cfg.toggle_hotkey {
                            rebind_voice_hotkey(&new_cfg.toggle_hotkey);
                            set_ignored_voice_hotkey(&new_cfg.toggle_hotkey);
                        }
                        set_ptt_mode(new_cfg.voice_mode == VoiceMode::PushToTalk);
                        set_virtual_cursor_enabled(new_cfg.virtual_cursor);
                        c_state.update(|s| {
                            s.provider = new_cfg.provider;
                            s.action_mode = new_cfg.action_mode;
                            s.voice_language = new_cfg.voice_language;
                            s.privacy_shield = new_cfg.privacy_shield;
                            s.user_yield = new_cfg.user_yield;
                            s.floating_notch = new_cfg.floating_notch;
                        });
                        let orch = c_orch.clone();
                        rt_handle.spawn(async move {
                            orch.reload_config(&new_cfg).await;
                            wake_island();
                        });
                        wake_island();
                    }
                    IslandCommand::RefreshProviders => {
                        let orch = c_orch.clone();
                        rt_handle.spawn(async move {
                            orch.refresh_providers().await;
                            wake_island();
                        });
                    }
                    IslandCommand::DeleteSavedSession(id) => {
                        c_orch.delete_saved_session(&id);
                    }
                    IslandCommand::ClearAllHistory => {
                        c_orch.clear_all_history();
                    }
                    IslandCommand::LoadSavedSession(id) => {
                        c_orch.load_saved_session(&id);
                    }
                    IslandCommand::AddBrainFact(fact) => {
                        c_orch.add_brain_fact(&fact);
                    }
                    IslandCommand::DeleteBrainFact(fact) => {
                        c_orch.delete_brain_fact(&fact);
                    }
                    IslandCommand::DeletePlaybookLesson { app, lesson } => {
                        c_orch.delete_playbook_lesson(&app, &lesson);
                    }
                    IslandCommand::DeleteDirective(rule) => {
                        c_orch.delete_directive(&rule);
                    }
                    IslandCommand::ClearBrainEpisodes => {
                        c_orch.clear_brain_episodes();
                    }
                    IslandCommand::ClearAnnotations => {
                        clear_screen_annotations();
                    }
                    IslandCommand::RestartAsAdmin => {
                        // Release single-instance mutex BEFORE launching elevated child so it acquires cleanly.
                        if let Some(mut g) = guard_for_cmd.lock().take() {
                            g.release();
                        }
                        match relaunch_as_admin() {
                            Ok(()) => {
                                c_cancel.store(true, Ordering::SeqCst);
                                c_voice.stop();
                                c_live.stop();
                                if let Some(ref y) = c_yield {
                                    y.shutdown();
                                }
                                shutdown_annotation_overlay();
                                shutdown_cursor_overlay();
                                shutdown_island();
                                if let Some(handle) = studio_for_cmd.lock().as_ref() {
                                    handle.quit();
                                }
                                std::thread::spawn(|| {
                                    std::thread::sleep(Duration::from_millis(250));
                                    std::process::exit(0);
                                });
                                break;
                            }
                            Err(e) => {
                                // User cancelled UAC — re-acquire mutex so this instance remains guarded.
                                *guard_for_cmd.lock() = SingleInstanceGuard::acquire(false);
                                c_state.update(|s| s.last_error = Some(format!("{e:#}")));
                                wake_island();
                            }
                        }
                    }
                    IslandCommand::SubmitText { text, target_hwnd } => {
                        if c_live.is_active() {
                            c_live.send_text(text);
                            wake_island();
                            continue;
                        }
                        let orch = c_orch.clone();
                        let st = c_state.clone();
                        let resolved_target = if target_hwnd != 0 {
                            target_hwnd
                        } else {
                            st.read().target_hwnd
                        };
                        rt_handle.spawn(async move {
                            orch.execute_goal(text, resolved_target).await;
                            wake_island();
                        });
                    }
                    IslandCommand::Quit => {
                        c_cancel.store(true, Ordering::SeqCst);
                        c_voice.stop();
                        c_live.stop();
                        if let Some(ref y) = c_yield {
                            y.shutdown();
                        }
                        shutdown_island();
                        if let Some(handle) = studio_for_cmd.lock().as_ref() {
                            handle.quit();
                        }
                        let orch = c_orch.clone();
                        rt_handle.spawn(async move {
                            orch.shutdown().await;
                        });
                        break;
                    }
                }
            }
        })?;

    // Run YourJarvis Studio native desktop Companion Window on the main thread.
    run_studio_event_loop(state, cfg, cmd_tx, move |handle| {
        *studio_on_ready.lock() = Some(handle);
    })?;

    shutdown_annotation_overlay();
    if let Some(ah) = annot_thread {
        let _ = ah.join();
    }
    shutdown_cursor_overlay();
    if let Some(ch) = cursor_thread {
        let _ = ch.join();
    }
    shutdown_island();
    let _ = island_thread.join();
    if let Some(ref y) = user_yield {
        y.shutdown();
    }
    Ok(())
}
