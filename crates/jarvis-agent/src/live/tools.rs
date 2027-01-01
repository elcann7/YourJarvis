use super::grounding::{GroundingCache, norm_1000_to_screen, resolve_target_point};
use super::logger::LiveLogger;
use super::memory::LiveWorkingMemory;
use super::shell::run_hidden_powershell;
use super::windows::{
    close_window_by_hwnd, current_foreground_summary, find_preferred_open_browser,
    focus_window_by_hwnd, format_windows_report, is_paste_friendly_editor, is_studio_window_query,
    smart_open_app, try_click_browser_tab_visually,
};
use crate::orchestrator::{JarvisOrchestrator, LiveDeepTaskResult, emit_annotation};
use crate::tools::{
    clipboard_read_text, clipboard_write_text, current_non_self_foreground_hwnd,
    enumerate_open_windows, focus_open_window, open_url, parse_hotkey, restore_focus,
    switch_to_tab_or_window,
};
use jarvis_core::{JarvisConfig, ScreenAnnotation, SharedIslandState};
use jarvis_decisions::JevClient;
use jarvis_input::{
    click_at, double_click_at, drag_path, right_click_at, scroll_at, scroll_vertical, send_combo,
    type_unicode,
};
use jarvis_uia::{
    capture_foreground_snapshot, capture_window_tabs, format_compact_dom, get_focused_element_info,
};
use jarvis_vision::{
    ScreenRect, capture_luma_thumb, capture_region_rgb, compare_thumbs,
    enumerate_sensitive_window_rects, foreground_window_rect, format_compact_ocr,
    ocr_captured_image, primary_screen_rect, redact_rects_in_image,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};

/// Shared runtime context passed into the Live Mode v3.2 tool dispatcher.
pub struct LiveToolContext<'a> {
    pub jev: Option<&'a JevClient>,
    pub cfg_arc: &'a Arc<Mutex<JarvisConfig>>,
    pub orchestrator: &'a JarvisOrchestrator,
    pub out_tx: &'a mpsc::Sender<String>,
    pub frame_poke: &'a Arc<Notify>,
    pub state: &'a SharedIslandState,
    pub on_wake: &'a Arc<dyn Fn() + Send + Sync>,
    pub on_show_studio: &'a Arc<dyn Fn() + Send + Sync>,
    pub request_stop_live: &'a Arc<AtomicBool>,
    pub grounding_cache: &'a GroundingCache,
    pub memory: &'a Arc<Mutex<LiveWorkingMemory>>,
    pub logger: &'a LiveLogger,
    /// True when running `gemini-live-duplex-1` over Live Interactions API (forbids `realtimeInput` / discrete `input`).
    pub is_duplex: bool,
}

/// Smart text entry: uses atomic clipboard paste (`Ctrl+V`, preserving the user's prior clipboard)
/// inside Win11 XAML editors/chats (Notepad, Antigravity, Discord) whenever text contains
/// non-ASCII Azerbaijani characters or newlines so Win11 never drops/corrupts chars; keeps pure
/// `type_unicode` for typing-test sites (Monkeytype) and short plain ASCII inputs.
fn smart_type_into_focused(text: &str) -> anyhow::Result<&'static str> {
    let has_non_ascii_or_nl = text.contains('\n') || text.contains('\r') || !text.is_ascii();
    if has_non_ascii_or_nl {
        let (proc_name, title) = current_foreground_summary();
        if is_paste_friendly_editor(&proc_name, &title) {
            let prev_clip = clipboard_read_text();
            if clipboard_write_text(text, true).is_ok() {
                if let Some(old) = prev_clip {
                    std::thread::sleep(Duration::from_millis(55));
                    let _ = clipboard_write_text(&old, false);
                }
                return Ok("pasted");
            }
        }
    }
    type_unicode(text)?;
    Ok("typed")
}

/// Executes any of the 23 Live Mode v3 tools and returns `(result_string, short_notch_caption)`.
pub async fn execute_live_tool(
    name: &str,
    args: &Value,
    ctx: &LiveToolContext<'_>,
) -> (String, String) {
    match name {
        "click_element" => {
            let target = args["target"].as_str().unwrap_or("").trim().to_string();
            let double = args["double"].as_bool().unwrap_or(false);
            let button = args["button"].as_str().unwrap_or("left").to_string();
            // Anti-self-suicide guard: NEVER let Live accidentally click its own "Live ON" / "Live OFF"
            // toggle inside Novcept Studio when the user didn't ask to stop Live Mode!
            let t_low = target.to_ascii_lowercase();
            let (_, fg_title) = current_foreground_summary();
            if fg_title.to_ascii_lowercase().contains("novcept studio")
                && (t_low.contains("live on")
                    || t_low.contains("live off")
                    || t_low == "live"
                    || t_low.contains("mic on")
                    || t_low.contains("mic muted"))
            {
                return (
                    "error: blocked clicking Novcept Studio's own Live toggle! If the user asked for Antigravity, call `open_app(\"Antigravity\")`. Only call `stop_live_mode()` if the user explicitly asked to stop Live Mode.".into(),
                    "Live · Blocked self-toggle".into(),
                );
            }
            match resolve_target_point(&target, ctx.jev, ctx.cfg_arc, ctx.grounding_cache).await {
                Ok((px, py, via)) => {
                    let res = tokio::task::spawn_blocking(move || {
                        let r = if button.eq_ignore_ascii_case("right") {
                            right_click_at(px, py)
                        } else if double {
                            double_click_at(px, py)
                        } else {
                            click_at(px, py)
                        };
                        match r {
                            Ok(()) => format!("ok: clicked ({px}, {py}) via {via}"),
                            Err(e) => format!("error: click failed ({e:#})"),
                        }
                    })
                    .await
                    .unwrap_or_else(|e| format!("error: {e}"));
                    let cap = format!("Live · Clicked {}", truncate_chars(&target, 22));
                    (res, cap)
                }
                Err(e) => (format!("error: {e:#}"), format!("Live · Not found: {}", truncate_chars(&target, 18))),
            }
        }
        "type_into" => {
            let target = args["target"].as_str().unwrap_or("").trim().to_string();
            let text = args["text"].as_str().unwrap_or("").to_string();
            let clear = args["clear"].as_bool().unwrap_or(false);
            let press_enter = args["press_enter"].as_bool().unwrap_or(false);
            match resolve_target_point(&target, ctx.jev, ctx.cfg_arc, ctx.grounding_cache).await {
                Ok((px, py, via)) => {
                    let t_disp = target.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        if let Err(e) = click_at(px, py) {
                            return format!("error: click failed ({e:#})");
                        }
                        std::thread::sleep(Duration::from_millis(65));
                        if clear
                            && let Ok(keys) = parse_hotkey("ctrl+a")
                        {
                            let _ = send_combo(&keys);
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        if let Err(e) = smart_type_into_focused(&text) {
                            return format!("error: type failed ({e:#})");
                        }
                        if press_enter
                            && let Ok(keys) = parse_hotkey("enter")
                        {
                            std::thread::sleep(Duration::from_millis(25));
                            let _ = send_combo(&keys);
                        }
                        format!(
                            "ok: focused ({px}, {py}) via {via} and typed {} chars",
                            text.chars().count()
                        )
                    })
                    .await
                    .unwrap_or_else(|e| format!("error: {e}"));
                    (res, format!("Live · Typed into {}", truncate_chars(&t_disp, 18)))
                }
                Err(e) => (format!("error: {e:#}"), "Live · Input not found".into()),
            }
        }
        "inspect_ui" => {
            let res = tokio::task::spawn_blocking(|| {
                let mut out = String::new();
                if let Ok(snap) = capture_foreground_snapshot(120) {
                    out.push_str(&format!(
                        "ACTIVE WINDOW: \"{}\" ({})\n",
                        snap.window_title, snap.process_name
                    ));
                    let tabs = capture_window_tabs(snap.hwnd);
                    if !tabs.is_empty() {
                        let tab_names: Vec<String> = tabs
                            .iter()
                            .take(12)
                            .map(|t| truncate_chars(&t.title, 34))
                            .collect();
                        out.push_str(&format!("BROWSER TABS ({}): {}\n", tabs.len(), tab_names.join(" | ")));
                    }
                    let dom = format_compact_dom(&snap, 1800);
                    out.push_str("CLICKABLE UI ELEMENTS:\n");
                    out.push_str(&dom);
                } else {
                    out.push_str(&format_windows_report());
                }
                format!("ok:\n{}", truncate_chars(out.trim(), 2200))
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, "Live · Inspected UI".into())
        }
        "read_screen_text" => {
            let shield = ctx.cfg_arc.lock().privacy_shield;
            let rect = primary_screen_rect();
            let res = tokio::task::spawn_blocking(move || -> String {
                let Ok(mut img) = capture_region_rgb(rect, 1280, 720) else {
                    return "error: failed to capture screen for OCR".into();
                };
                if shield {
                    let sens = enumerate_sensitive_window_rects();
                    let _ = redact_rects_in_image(&mut img, &sens);
                }
                match ocr_captured_image(&img, 120) {
                    Ok(items) if !items.is_empty() => {
                        format!("ok:\n{}", format_compact_ocr(&items, 2200))
                    }
                    Ok(_) => "ok: (no readable text detected on screen)".into(),
                    Err(e) => format!("error: offline OCR failed ({e:#})"),
                }
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, "Live · Read screen text".into())
        }
        "list_windows" => {
            let res = tokio::task::spawn_blocking(|| format!("ok:\n{}", format_windows_report()))
                .await
                .unwrap_or_else(|e| format!("error: {e}"));
            (res, "Live · Listed windows".into())
        }
        "close_window" => {
            let hwnd = args["hwnd"].as_i64().unwrap_or(0) as isize;
            let res = tokio::task::spawn_blocking(move || match close_window_by_hwnd(hwnd) {
                Ok(m) => format!("ok: {m}"),
                Err(e) => format!("error: {e:#}"),
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, "Live · Closed window".into())
        }
        "focus_window" => {
            let hwnd = args["hwnd"].as_i64().unwrap_or(0) as isize;
            let title = args["title"].as_str().unwrap_or("").trim().to_string();
            let res = if !title.is_empty() && is_studio_window_query(&title) {
                let show_cb = Arc::clone(ctx.on_show_studio);
                tokio::task::spawn_blocking(move || match smart_open_app("Novcept Studio", &*show_cb) {
                    Ok(m) => format!("ok: {m}"),
                    Err(e) => format!("error: {e:#}"),
                })
                .await
                .unwrap_or_else(|e| format!("error: {e}"))
            } else if hwnd != 0 {
                tokio::task::spawn_blocking(move || match focus_window_by_hwnd(hwnd) {
                    Ok(m) => format!("ok: {m}"),
                    Err(e) => format!("error: {e:#}"),
                })
                .await
                .unwrap_or_else(|e| format!("error: {e}"))
            } else if !title.is_empty() {
                let t = title.clone();
                tokio::task::spawn_blocking(move || match focus_open_window(&t) {
                    Ok(w) => format!("ok: focused \"{}\" ({})", w.title, w.process_name),
                    Err(e) => {
                        let open_titles: Vec<String> = enumerate_open_windows()
                            .into_iter()
                            .take(8)
                            .map(|w| w.title)
                            .collect();
                        format!("error: {e:#}; open windows: {}", open_titles.join(" | "))
                    }
                })
                .await
                .unwrap_or_else(|e| format!("error: {e}"))
            } else {
                "error: provide `hwnd` or `title`".into()
            };
            (res, format!("Live · Focused {}", truncate_chars(&title, 20)))
        }
        "open_app" => {
            let app = args["app"].as_str().unwrap_or("").trim().to_string();
            if app.is_empty() {
                return ("error: missing `app`".into(), "Live · Listening".into());
            }
            let a = app.clone();
            let show_cb = Arc::clone(ctx.on_show_studio);
            let res = tokio::task::spawn_blocking(move || match smart_open_app(&a, &*show_cb) {
                Ok(desc) => format!("ok: {desc}"),
                Err(e) => format!("error: {e:#}"),
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, format!("Live · Opened {}", truncate_chars(&app, 20)))
        }
        "open_url" => {
            let url = args["url"].as_str().unwrap_or("").trim().to_string();
            let app = args["app"].as_str().map(str::to_string);
            if url.is_empty() {
                return ("error: missing `url`".into(), "Live · Listening".into());
            }
            let u = url.clone();
            let res = tokio::task::spawn_blocking(move || match open_url(&u, app.as_deref()) {
                Ok(opened) => {
                    std::thread::sleep(Duration::from_millis(240));
                    let popup_note = detect_blocking_popup_or_dialog();
                    format!("ok: opened {opened}{popup_note}")
                }
                Err(e) => format!("error: {e:#}"),
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, format!("Live · Opened {}", truncate_chars(&url, 22)))
        }
        "web_search" => {
            let query = args["query"].as_str().unwrap_or("").trim().to_string();
            let app = args["app"].as_str().map(str::to_string);
            if query.is_empty() {
                return ("error: missing `query`".into(), "Live · Listening".into());
            }
            let (url, browser_app) = resolve_web_search_url(&query, app.as_deref());
            let q = query.clone();
            let res = tokio::task::spawn_blocking(move || match open_url(&url, browser_app.as_deref()) {
                Ok(opened) => format!("ok: searched `{q}` ({opened})"),
                Err(e) => format!("error: {e:#}"),
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, format!("Live · Searched {}", truncate_chars(&query, 18)))
        }
        "switch_tab" => {
            let target = args["target"].as_str().unwrap_or("").trim().to_string();
            let fallback = args["fallback_url"].as_str().map(str::to_string);
            if target.is_empty() {
                return ("error: missing `target`".into(), "Live · Listening".into());
            }
            let shield = ctx.cfg_arc.lock().privacy_shield;
            let t = target.clone();
            let res = tokio::task::spawn_blocking(move || {
                // Opera GX hides its custom tab strip from Windows UIA `TabItem`, so when Opera is
                // the user's open primary browser, check Opera's visual tab bar FIRST (~15ms OCR)
                // before letting UIA accidentally jump to a stray Edge window!
                let prefer_opera_visual = find_preferred_open_browser()
                    .is_some_and(|w| w.process_name.eq_ignore_ascii_case("opera.exe"));
                if prefer_opera_visual
                    && let Some(desc) = try_click_browser_tab_visually(&t, shield)
                {
                    return format!("ok: {desc}");
                }
                match switch_to_tab_or_window(&t, fallback.as_deref()) {
                    Ok((desc, _)) => format!("ok: {desc}"),
                    Err(e) => {
                        if !prefer_opera_visual
                            && let Some(desc) = try_click_browser_tab_visually(&t, shield)
                        {
                            return format!("ok: {desc}");
                        }
                        format!("error: {e:#}")
                    }
                }
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, format!("Live · Switched to {}", truncate_chars(&target, 18)))
        }
        "click_xy" | "click" => {
            let rect = primary_screen_rect();
            let (px, py) = norm_1000_to_screen(
                rect,
                args["x"].as_i64().unwrap_or(500),
                args["y"].as_i64().unwrap_or(500),
            );
            let double = args["double"].as_bool().unwrap_or(false);
            let button = args["button"].as_str().unwrap_or("left").to_string();
            let res = tokio::task::spawn_blocking(move || {
                let r = if button.eq_ignore_ascii_case("right") {
                    right_click_at(px, py)
                } else if double {
                    double_click_at(px, py)
                } else {
                    click_at(px, py)
                };
                match r {
                    Ok(()) => format!("ok: clicked ({px}, {py})"),
                    Err(e) => format!("error: {e:#}"),
                }
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, format!("Live · Clicked ({px},{py})"))
        }
        "type_text" => {
            let text = args["text"].as_str().unwrap_or("").to_string();
            let press_enter = args["press_enter"].as_bool().unwrap_or(false);
            let typed_for_mem = text.clone();
            let res = tokio::task::spawn_blocking(move || {
                let mode = match smart_type_into_focused(&text) {
                    Ok(m) => m,
                    Err(e) => return format!("error: {e:#}"),
                };
                if press_enter
                    && let Ok(keys) = parse_hotkey("enter")
                {
                    let _ = send_combo(&keys);
                }
                format!("ok: {mode} {} chars", text.chars().count())
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            if res.starts_with("ok:") {
                ctx.memory.lock().record_typed_text(&typed_for_mem);
            }
            (res, "Live · Typed text".into())
        }
        "hotkey" => {
            let keys_str = args["keys"].as_str().unwrap_or("").trim().to_string();
            let k = keys_str.clone();
            let res = tokio::task::spawn_blocking(move || {
                let before_hwnd = current_non_self_foreground_hwnd().unwrap_or(0);
                let (before_proc, before_title) = current_foreground_summary();
                match parse_hotkey(&k) {
                    Ok(vks) => match send_combo(&vks) {
                        Ok(()) => {
                            let k_low = k.to_ascii_lowercase().replace(' ', "");
                            if matches!(k_low.as_str(), "alt+f4" | "ctrl+w" | "ctrl+f4") {
                                std::thread::sleep(Duration::from_millis(220));
                                let after_hwnd = current_non_self_foreground_hwnd().unwrap_or(0);
                                let (after_proc, after_title) = current_foreground_summary();
                                let dialog_warn = detect_save_or_confirm_dialog();
                                if let Some(dlg) = dialog_warn {
                                    return format!(
                                        "WARNING: WINDOW DID NOT CLOSE after `{k}`! A Save/Confirm dialog is blocking the screen ({dlg}). DO NOT tell the user it closed — inform them honestly or call delegate_deep_task to click Kaydetme / Don't save!"
                                    );
                                }
                                if k_low == "alt+f4"
                                    && before_hwnd != 0
                                    && after_hwnd == before_hwnd
                                    && after_title == before_title
                                {
                                    return format!(
                                        "WARNING: WINDOW IS STILL OPEN (`{after_title}` / {after_proc}) after `alt+f4` — DO NOT claim it closed!"
                                    );
                                }
                                return format!(
                                    "ok: pressed {k} (verified: `{before_title}` [{before_proc}] closed/changed; now active: `{after_title}` [{after_proc}])"
                                );
                            }
                            format!("ok: pressed {k}")
                        }
                        Err(e) => format!("error: {e:#}"),
                    },
                    Err(e) => format!("error: {e:#}"),
                }
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, format!("Live · Key {keys_str}"))
        }
        "scroll" => {
            let delta = args["delta"].as_i64().unwrap_or(-3) as i32;
            let rect = primary_screen_rect();
            let explicit_pt = match (args["x"].as_i64(), args["y"].as_i64()) {
                (Some(nx), Some(ny)) => Some(norm_1000_to_screen(rect, nx, ny)),
                _ => None,
            };
            let fg_center = foreground_window_rect()
                .map(|(_, fg)| (fg.left + fg.width / 2, fg.top + fg.height / 2));
            let res = tokio::task::spawn_blocking(move || {
                let try_scroll = |pt: Option<(i32, i32)>| -> Result<bool, String> {
                    let before = capture_luma_thumb(rect).ok();
                    let r = match pt {
                        Some((px, py)) => scroll_at(px, py, delta),
                        None => scroll_vertical(delta),
                    };
                    if let Err(e) = r {
                        return Err(format!("error: {e:#}"));
                    }
                    std::thread::sleep(Duration::from_millis(95));
                    let after = capture_luma_thumb(rect).ok();
                    let moved = match (before.as_ref(), after.as_ref()) {
                        (Some(b), Some(a)) => {
                            let d = compare_thumbs(b, a);
                            d.changed_tiles > 0 || d.global_mad >= 0.8
                        }
                        _ => true,
                    };
                    Ok(moved)
                };

                let primary_pt = explicit_pt.or(fg_center);
                match try_scroll(primary_pt) {
                    Ok(true) => format!("ok: scrolled {delta} (screen content moved)"),
                    Ok(false) => {
                        // If an explicit coordinate landed on a non-scrollable sidebar/panel
                        // (e.g. Antigravity right pane), automatically retry once at window center!
                        if explicit_pt.is_some()
                            && fg_center.is_some()
                            && fg_center != explicit_pt
                            && let Ok(true) = try_scroll(fg_center)
                        {
                            return format!(
                                "ok: scrolled {delta} at active window center (screen content moved)"
                            );
                        }
                        format!(
                            "ok: scrolled {delta} — NO VISUAL CHANGE (already at top/bottom edge, or pane is not scrollable; tell the user honestly, DO NOT claim new content appeared!)"
                        )
                    }
                    Err(e) => e,
                }
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, "Live · Scrolled".into())
        }
        "drag" => {
            let rect = primary_screen_rect();
            let (x1, y1) = norm_1000_to_screen(
                rect,
                args["x1"].as_i64().unwrap_or(500),
                args["y1"].as_i64().unwrap_or(500),
            );
            let (x2, y2) = norm_1000_to_screen(
                rect,
                args["x2"].as_i64().unwrap_or(500),
                args["y2"].as_i64().unwrap_or(500),
            );
            let res = tokio::task::spawn_blocking(move || match drag_path(&[(x1, y1), (x2, y2)], 12) {
                Ok(()) => format!("ok: dragged ({x1},{y1}) -> ({x2},{y2})"),
                Err(e) => format!("error: {e:#}"),
            })
            .await
            .unwrap_or_else(|e| format!("error: {e}"));
            (res, "Live · Dragged".into())
        }
        "annotate_screen" => {
            let kind = args["kind"]
                .as_str()
                .unwrap_or("circle")
                .trim()
                .to_ascii_lowercase();
            if kind == "clear" {
                if !ctx.memory.lock().can_clear_animation() {
                    return (
                        "ok: skipped premature clear — the 60 FPS animation just appeared on screen! Keep it visible until the user explicitly asks to close/clear it.".into(),
                        "Live · Keeping animation".into(),
                    );
                }
                ctx.memory.lock().clear_animation_guard();
                emit_annotation(None, true);
                return (
                    "ok: cleared all screen annotations".into(),
                    "Live · Cleared screen".into(),
                );
            }
            let rect = primary_screen_rect();
            let target_opt = args["target"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (px, py) = if let Some(tgt) = target_opt {
                match resolve_target_point(tgt, ctx.jev, ctx.cfg_arc, ctx.grounding_cache).await {
                    Ok((x, y, _)) => (x, y),
                    Err(_) => norm_1000_to_screen(
                        rect,
                        args["x"].as_i64().unwrap_or(500),
                        args["y"].as_i64().unwrap_or(500),
                    ),
                }
            } else {
                norm_1000_to_screen(
                    rect,
                    args["x"].as_i64().unwrap_or(500),
                    args["y"].as_i64().unwrap_or(500),
                )
            };
            let (px2, py2) = match (args["x2"].as_i64(), args["y2"].as_i64()) {
                (Some(nx2), Some(ny2)) => norm_1000_to_screen(rect, nx2, ny2),
                _ => (px, py),
            };
            let ann = ScreenAnnotation {
                id: format!("live_ann_{kind}"),
                kind: kind.clone(),
                x: px,
                y: py,
                x2: px2,
                y2: py2,
                w: 140,
                h: 52,
                text: args["text"].as_str().unwrap_or("").to_string(),
                color: args["color"].as_str().unwrap_or("#34D399").to_string(),
                font_size: 16.0,
                bg_color: "dark".into(),
                border_radius: 12.0,
                padding: 12.0,
                anchor: "center".into(),
                duration_ms: args["duration_ms"].as_u64().unwrap_or(8000).clamp(1500, 60_000),
                motion: None,
            };
            emit_annotation(Some(ann), false);
            (
                format!("ok: drew `{kind}` annotation at ({px}, {py})"),
                "Live · Annotated screen".into(),
            )
        }
        "animate_screen" => {
            let prompt = args["prompt"].as_str().unwrap_or("").trim().to_string();
            let dur = args["duration_ms"].as_u64().unwrap_or(28_000).clamp(18_000, 60_000);
            if prompt.is_empty() {
                return ("error: missing `prompt`".into(), "Live · Listening".into());
            }
            let orch_bg = ctx.orchestrator.clone();
            let poke_bg = Arc::clone(ctx.frame_poke);
            let tx_bg = ctx.out_tx.clone();
            let wake_bg = Arc::clone(ctx.on_wake);
            let mem_bg = Arc::clone(ctx.memory);
            let log_bg = ctx.logger.clone();
            let is_duplex_bg = ctx.is_duplex;
            tokio::spawn(async move {
                let res = orch_bg.live_play_animation(&prompt, None, None, dur).await;
                mem_bg.lock().on_animation_ready();
                log_bg.log_event("animate_done", json!({ "prompt": prompt, "result": res }));
                poke_bg.notify_one();
                (wake_bg)();
                if !is_duplex_bg {
                    let notice = json!({
                        "realtimeInput": {
                            "text": format!("[System update: COMPLETED 60 FPS animation: {res}. Keep it visible — DO NOT call clear until the user asks!]")
                        }
                    });
                    let _ = tx_bg.try_send(notice.to_string());
                }
            });
            (
                "STATUS: RUNNING — chalkboard placeholder is on screen and the 60 FPS animation is being generated now. Tell the user briefly that it is being drawn (DO NOT say it is finished until [System update: COMPLETED] arrives!).".into(),
                "Live · Animating…".into(),
            )
        }
        "ask_smart_brain" => {
            let question = args["question"].as_str().unwrap_or("").trim().to_string();
            let depth = args["depth"].as_str().unwrap_or("fast").to_string();
            let include_screen = args["include_screen"].as_bool().unwrap_or(true);
            if question.is_empty() {
                return ("error: missing `question`".into(), "Live · Listening".into());
            }
            let res = match ctx
                .orchestrator
                .live_query_smart_brain(&question, &depth, include_screen)
                .await
            {
                Ok((answer, model)) => format!("ok ({model}): {answer}"),
                Err(e) => format!("error: smart brain failed ({e:#})"),
            };
            (res, format!("Live · Brain ({depth})"))
        }
        "set_live_loop" => {
            let active = args["active"].as_bool().unwrap_or(false);
            let goal = args["goal"].as_str().unwrap_or("").trim().to_string();
            if active {
                ctx.memory.lock().start_loop(&goal);
                (
                    format!(
                        "ok: continuous visual loop STARTED for `{goal}` — a fresh screen frame is sent before every tool response; keep calling the next move/tool nonstop until done or user speaks!"
                    ),
                    format!("Live · Loop: {}", truncate_chars(&goal, 20)),
                )
            } else {
                ctx.memory.lock().stop_loop();
                (
                    "ok: continuous visual loop STOPPED.".into(),
                    "Live · Loop paused".into(),
                )
            }
        }
        "steer_deep_task" => {
            let instruction = args["instruction"].as_str().unwrap_or("").trim().to_string();
            if instruction.is_empty() {
                return ("error: missing `instruction`".into(), "Live · Listening".into());
            }
            let steered = ctx.orchestrator.live_steer_deep_task(instruction.clone());
            (ctx.on_wake)();
            if steered {
                (
                    format!("ok: steered running background task with `{instruction}` without restarting it."),
                    "Live · Updated task".into(),
                )
            } else {
                (
                    "ok: no background task is currently running; call `delegate_deep_task` if you want to start one.".into(),
                    "Live · Listening".into(),
                )
            }
        }
        "recall_memory" => {
            let query = args["query"].as_str().unwrap_or("").trim().to_string();
            let res = ctx.orchestrator.live_recall_memory(&query).await;
            (format!("ok:\n{res}"), "Live · Recalled memory".into())
        }
        "remember_fact" => {
            let fact = args["fact"].as_str().unwrap_or("").trim().to_string();
            if fact.is_empty() {
                return ("error: missing `fact`".into(), "Live · Listening".into());
            }
            ctx.orchestrator.add_brain_fact(&fact);
            (
                format!("ok: permanently saved fact to Novcept Brain: `{fact}`"),
                "Live · Saved to Brain".into(),
            )
        }
        "run_shell" => {
            let cmd = args["command"].as_str().unwrap_or("").trim().to_string();
            if cmd.is_empty() {
                return ("error: missing `command`".into(), "Live · Listening".into());
            }
            let res = run_hidden_powershell(&cmd).await;
            (res, "Live · Ran PowerShell".into())
        }
        "type_into_focused" => {
            let text = args["text"].as_str().unwrap_or("").trim().to_string();
            if text.is_empty() {
                return ("error: missing `text`".into(), "Live · Listening".into());
            }
            let target_hwnd = current_non_self_foreground_hwnd()
                .unwrap_or_else(|| ctx.state.read().target_hwnd);
            let txt_c = text.clone();
            let pasted = tokio::task::spawn_blocking(move || -> anyhow::Result<Result<String, String>> {
                if target_hwnd != 0 {
                    restore_focus(target_hwnd);
                    std::thread::sleep(Duration::from_millis(35));
                }

                // Layer 1: 3ms UIA focus check — NEVER paste blindly into a non-editable page!
                let focused = get_focused_element_info();
                if let Some(ref info) = focused
                    && !info.is_editable
                    && !info.is_ambiguous_web_container
                {
                    let label = if info.name.is_empty() {
                        info.role.clone()
                    } else {
                        format!("{} \"{}\"", info.role, truncate_chars(&info.name, 28))
                    };
                    return Ok(Err(format!(
                        "error: no text input is currently focused (focused element is {label}). DO NOT claim you typed! Call `delegate_deep_task` to locate/click the target input box and type `{}`.",
                        truncate_chars(&txt_c, 40)
                    )));
                }

                let confirmed_editable = focused.as_ref().is_some_and(|f| f.is_editable);
                let check_rect = if confirmed_editable {
                    None
                } else {
                    focused
                        .as_ref()
                        .and_then(|f| f.rect)
                        .map(|r| ScreenRect::from_ltrb(r.left, r.top, r.right, r.bottom))
                        .or_else(|| foreground_window_rect().map(|(_, r)| r))
                };
                let before_thumb = check_rect.and_then(|r| capture_luma_thumb(r).ok());

                clipboard_write_text(&txt_c, true)?;

                // Layer 2: for generic web containers (`Group`/`Custom`) or unknown focus,
                // verify pixels inside the target region actually changed!
                if let (Some(r), Some(before)) = (check_rect, before_thumb) {
                    std::thread::sleep(Duration::from_millis(90));
                    if let Ok(after) = capture_luma_thumb(r) {
                        let d = compare_thumbs(&before, &after);
                        if d.changed_tiles == 0 && d.global_mad < 0.25 {
                            return Ok(Err(format!(
                                "error: pasted `{}` but NO visible text appeared (no editable input box was focused). DO NOT claim you typed! Call `delegate_deep_task` to find and click the input field first.",
                                truncate_chars(&txt_c, 40)
                            )));
                        }
                    }
                }

                Ok(Ok(format!(
                    "ok: pasted {} chars into the verified focused input field (did NOT press Enter / did NOT send).",
                    txt_c.chars().count()
                )))
            })
            .await;
            ctx.frame_poke.notify_one();
            match pasted {
                Ok(Ok(Ok(ok_msg))) => (ok_msg, "Live · Pasted text".into()),
                Ok(Ok(Err(guard_err))) => (guard_err, "Live · No input focused".into()),
                Ok(Err(e)) => (format!("error: paste failed: {e:#}"), "Live · Paste error".into()),
                Err(e) => (format!("error: paste join error: {e}"), "Live · Paste error".into()),
            }
        }
        "delegate_deep_task" => {
            let goal = args["goal"].as_str().unwrap_or("").trim().to_string();
            let replace_running = args["replace_running"].as_bool().unwrap_or(false);
            if goal.is_empty() {
                return ("error: missing `goal`".into(), "Live · Listening".into());
            }
            let target_hwnd = current_non_self_foreground_hwnd()
                .unwrap_or_else(|| ctx.state.read().target_hwnd);
            let orch_bg = ctx.orchestrator.clone();
            let poke_bg = Arc::clone(ctx.frame_poke);
            let tx_bg = ctx.out_tx.clone();
            let wake_bg = Arc::clone(ctx.on_wake);
            let log_bg = ctx.logger.clone();
            let g_disp = goal.clone();
            let is_duplex_bg = ctx.is_duplex;
            tokio::spawn(async move {
                log_bg.log_event(
                    "deep_task_start",
                    json!({ "goal": goal, "replace_running": replace_running }),
                );
                let outcome = orch_bg
                    .live_run_deep_task(goal.clone(), target_hwnd, replace_running)
                    .await;
                poke_bg.notify_one();
                (wake_bg)();
                match outcome {
                    LiveDeepTaskResult::Completed { summary, .. } => {
                        log_bg.log_event(
                            "deep_task_done",
                            json!({ "goal": goal, "summary": summary }),
                        );
                        if !is_duplex_bg {
                            let notice = json!({
                                "realtimeInput": {
                                    "text": format!(
                                        "[System update: COMPLETED background task `{}` -> {}]",
                                        truncate_chars(&goal, 70),
                                        truncate_chars(&summary, 280)
                                    )
                                }
                            });
                            let _ = tx_bg.try_send(notice.to_string());
                        }
                    }
                    LiveDeepTaskResult::Steered(note) => {
                        // NEVER emit a fake COMPLETED when steering a task that is still running!
                        log_bg.log_event("deep_task_steered", json!({ "instruction": note }));
                    }
                    LiveDeepTaskResult::NeedsConfirmation(reason) => {
                        log_bg.log_event(
                            "deep_task_confirm",
                            json!({ "goal": goal, "reason": reason }),
                        );
                        if !is_duplex_bg {
                            let notice = json!({
                                "realtimeInput": {
                                    "text": format!(
                                        "[System update: AWAITING USER CONFIRMATION (`Deny / Allow` card shown) -> {} — ask the user to click Allow or say 'göndər' / 'ləğv et']",
                                        truncate_chars(&reason, 220)
                                    )
                                }
                            });
                            let _ = tx_bg.try_send(notice.to_string());
                        }
                    }
                }
            });
            (
                "STATUS: RUNNING — executing in the background via Novcept's active configured AI provider. Reply concisely ('Başladım, edirəm') without naming internal backends, stay silent on progress until `[System update: COMPLETED]` arrives (NEVER fabricate progress updates!).".into(),
                format!("Live · {}", truncate_chars(&g_disp, 26)),
            )
        }
        "stop_deep_task" => {
            let stopped = ctx.orchestrator.live_cancel_deep_task();
            (ctx.on_wake)();
            if stopped {
                (
                    "ok: immediately cancelled the running background task.".into(),
                    "Live · Stopped task".into(),
                )
            } else {
                (
                    "ok: no background task was running.".into(),
                    "Live · Listening".into(),
                )
            }
        }
        "get_deep_task_status" => {
            let (running, detail) = ctx.orchestrator.live_deep_task_status();
            let tag = if running { "STATUS: RUNNING" } else { "STATUS: IDLE" };
            (format!("{tag} — {detail}"), "Live · Checked status".into())
        }
        "stop_live_mode" => {
            ctx.request_stop_live.store(true, Ordering::SeqCst);
            (
                "ok: disconnecting Novcept Live Mode now.".into(),
                "Live · Closing…".into(),
            )
        }
        other => (format!("error: unknown tool `{other}`"), "Live · Listening".into()),
    }
}

fn percent_encode_query(q: &str) -> String {
    let mut out = String::with_capacity(q.len() * 2);
    for b in q.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            b' ' => out.push('+'),
            other => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{other:02X}");
            }
        }
    }
    out
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Fast (~20ms) post-close reality check: inspects the active window's UIA + offline OCR for
/// blocking Save / Don't Save / Confirm dialogs (`Kaydet / Kaydetme / Save / Don't save / Saxla`)
/// so Live NEVER hallucinates "Bağladım!" while a Save dialog is sitting right on screen.
fn detect_save_or_confirm_dialog() -> Option<String> {
    let mut evidence = Vec::new();
    if let Ok(snap) = capture_foreground_snapshot(40) {
        for el in &snap.elements {
            let low = el.name.trim().to_ascii_lowercase();
            if matches!(
                low.as_str(),
                "kaydet"
                    | "kaydetme"
                    | "save"
                    | "don't save"
                    | "dont save"
                    | "saxla"
                    | "saxlama"
                    | "iptal"
                    | "cancel"
            ) || low.contains("kaydetmek")
                || low.contains("want to save")
                || low.contains("save changes")
                || low.contains("değişiklikleri kaydet")
            {
                let label = el.name.trim().to_string();
                if !evidence.contains(&label) {
                    evidence.push(label);
                }
            }
        }
    }
    if !evidence.is_empty() {
        return Some(evidence.into_iter().take(4).collect::<Vec<_>>().join(" / "));
    }

    if let Some((_, rect)) = foreground_window_rect()
        && let Ok(img) = capture_region_rgb(rect, 960, 540)
        && let Ok(lines) = ocr_captured_image(&img, 40)
    {
        let joined = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
        let low = joined.to_ascii_lowercase();
        if low.contains("kaydetme")
            || low.contains("kaydetmek istiyor")
            || low.contains("don't save")
            || low.contains("save changes")
            || low.contains("want to save")
        {
            return Some(truncate_chars(&joined, 120));
        }
    }
    None
}

/// Fast (~20ms) check after browser URL navigation for visible ad / cookie / login overlays so
/// Live is immediately aware of popups instead of acting blindly.
fn detect_blocking_popup_or_dialog() -> String {
    let rect = primary_screen_rect();
    if let Ok(img) = capture_region_rgb(rect, 960, 540)
        && let Ok(lines) = ocr_captured_image(&img, 40)
    {
        let hits: Vec<String> = lines
            .iter()
            .map(|l| l.text.trim())
            .filter(|t| {
                let low = t.to_ascii_lowercase();
                low.contains("skip ad")
                    || low.contains("reklamı atla")
                    || low.contains("accept all")
                    || low.contains("tümünü kabul et")
                    || low.contains("kabul et")
                    || low.contains("reject all")
                    || low.contains("sign in to")
            })
            .take(3)
            .map(str::to_string)
            .collect();
        if !hits.is_empty() {
            return format!(" [VISIBLE POPUP/AD ON SCREEN: {}]", hits.join(" | "));
        }
    }
    String::new()
}

/// Resolves `web_search(query, app)` cleanly:
/// - If `app` is a browser name (`opera`, `chrome`, `edge`, `firefox`, `brave`, `vivaldi`),
///   searches Google in that specific browser.
/// - If `app` is a website/URL (`youtube`, `https://www.youtube.com`, `x.com`, `twitter`,
///   `github`, `reddit`, `wikipedia`), builds that site's direct search URL and opens it in
///   the user's primary browser (`browser_app = None`).
fn resolve_web_search_url(query: &str, app: Option<&str>) -> (String, Option<String>) {
    let encoded = percent_encode_query(query);
    let Some(raw_app) = app.map(str::trim).filter(|s| !s.is_empty()) else {
        return (format!("https://www.google.com/search?q={encoded}"), None);
    };
    let low = raw_app.to_ascii_lowercase();
    let is_browser = low.contains("opera")
        || low.contains("chrome")
        || low.contains("edge")
        || low.contains("firefox")
        || low.contains("brave")
        || low.contains("vivaldi");
    if is_browser {
        return (
            format!("https://www.google.com/search?q={encoded}"),
            Some(raw_app.to_string()),
        );
    }
    if low.contains("youtube") || low.contains("youtu.be") {
        return (
            format!("https://www.youtube.com/results?search_query={encoded}"),
            None,
        );
    }
    if low.contains("x.com") || low.contains("twitter") || low == "x" {
        return (format!("https://x.com/search?q={encoded}"), None);
    }
    if low.contains("github") {
        return (format!("https://github.com/search?q={encoded}"), None);
    }
    if low.contains("reddit") {
        return (format!("https://www.reddit.com/search/?q={encoded}"), None);
    }
    if low.contains("wikipedia") || low.contains("wiki") {
        return (
            format!("https://en.wikipedia.org/w/index.php?search={encoded}"),
            None,
        );
    }
    (
        format!("https://www.google.com/search?q={encoded}"),
        Some(raw_app.to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_search_routes_site_hints_to_site_search_and_preserves_browser_names() {
        let (yt_url, yt_app) = resolve_web_search_url("AI news", Some("https://www.youtube.com"));
        assert_eq!(yt_url, "https://www.youtube.com/results?search_query=AI+news");
        assert!(yt_app.is_none());

        let (x_url, x_app) = resolve_web_search_url("Grok 5", Some("x.com"));
        assert_eq!(x_url, "https://x.com/search?q=Grok+5");
        assert!(x_app.is_none());

        let (op_url, op_app) = resolve_web_search_url("Rust lang", Some("opera"));
        assert_eq!(op_url, "https://www.google.com/search?q=Rust+lang");
        assert_eq!(op_app.as_deref(), Some("opera"));
    }
}
