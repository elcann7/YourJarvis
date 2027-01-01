use crate::tools::{OpenWindowInfo, enumerate_open_windows, open_app, restore_focus};
use anyhow::{Result, anyhow};
use jarvis_uia::capture_window_tabs;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsWindow, PostMessageW, SW_RESTORE, SetForegroundWindow, ShowWindow, WM_CLOSE,
};
use windows::core::w;

#[derive(Debug, Clone)]
pub struct WindowSummary {
    pub hwnd: isize,
    pub title: String,
    pub process_name: String,
    pub tab_count: usize,
    pub is_foreground: bool,
    pub is_minimized: bool,
}

pub fn is_browser_process(proc_name: &str) -> bool {
    matches!(
        proc_name.to_ascii_lowercase().as_str(),
        "opera.exe"
            | "chrome.exe"
            | "msedge.exe"
            | "brave.exe"
            | "firefox.exe"
            | "vivaldi.exe"
            | "arc.exe"
            | "dia.exe"
            | "zen.exe"
    )
}

/// Enumerates all visible desktop windows along with exact UIA tab counts for every browser
/// window — letting Live Mode identify "the Opera window with the most tabs" in one call!
pub fn list_windows_with_tabs() -> Vec<WindowSummary> {
    let wins = enumerate_open_windows();
    let mut out = Vec::with_capacity(wins.len());
    for w in wins {
        let tab_count = if is_browser_process(&w.process_name) {
            capture_window_tabs(w.hwnd).len()
        } else {
            0
        };
        out.push(WindowSummary {
            hwnd: w.hwnd,
            title: w.title,
            process_name: w.process_name,
            tab_count,
            is_foreground: w.is_foreground,
            is_minimized: w.is_minimized,
        });
    }
    // Sort foreground & high-tab windows first so the most relevant windows appear at the top.
    out.sort_by(|a, b| {
        b.is_foreground
            .cmp(&a.is_foreground)
            .then_with(|| b.tab_count.cmp(&a.tab_count))
    });
    out
}

/// Formats open windows cleanly with numeric `hwnd` handles and tab counts for Live Mode.
pub fn format_windows_report() -> String {
    let wins = list_windows_with_tabs();
    if wins.is_empty() {
        return "No visible desktop windows found.".into();
    }
    let mut lines = Vec::with_capacity(wins.len().min(20));
    for w in wins.into_iter().take(20) {
        let tabs_tag = if w.tab_count > 0 {
            format!(" | {} tabs", w.tab_count)
        } else {
            String::new()
        };
        let fg_tag = if w.is_foreground { " [ACTIVE]" } else { "" };
        let min_tag = if w.is_minimized { " [MINIMIZED]" } else { "" };
        let title_short: String = w.title.chars().take(52).collect();
        lines.push(format!(
            "hwnd={} | \"{}\" ({}){}{}{}",
            w.hwnd, title_short, w.process_name, tabs_tag, fg_tag, min_tag
        ));
    }
    lines.join("\n")
}

/// Focuses a specific window by its Win32 `hwnd` handle.
pub fn focus_window_by_hwnd(hwnd: isize) -> Result<String> {
    if hwnd == 0 {
        return Err(anyhow!("invalid hwnd 0"));
    }
    let raw = HWND(hwnd as *mut std::ffi::c_void);
    if !unsafe { IsWindow(raw).as_bool() } {
        return Err(anyhow!("window hwnd={hwnd} no longer exists"));
    }
    restore_focus(hwnd);
    Ok(format!("focused window hwnd={hwnd}"))
}

/// Gracefully closes a specific window by its Win32 `hwnd` handle (`WM_CLOSE`).
pub fn close_window_by_hwnd(hwnd: isize) -> Result<String> {
    if hwnd == 0 {
        return Err(anyhow!("invalid hwnd 0"));
    }
    let raw = HWND(hwnd as *mut std::ffi::c_void);
    if !unsafe { IsWindow(raw).as_bool() } {
        return Err(anyhow!("window hwnd={hwnd} no longer exists"));
    }
    unsafe {
        let _ = PostMessageW(raw, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    Ok(format!("sent WM_CLOSE to window hwnd={hwnd}"))
}

/// Returns true if the requested app/window name refers to our own Novcept Studio companion window.
pub fn is_studio_window_query(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    low.contains("novcept studio")
        || low.contains("yourjarvis studio")
        || low == "studio"
        || low == "yourjarvis"
}

/// Smart app launcher that disambiguates `"Novcept Studio"` (our own companion window) from
/// external apps (such as the user's separate `novcept.exe` music player), and delegates to
/// `tools::open_app` which now prefers focusing the existing most-tabbed browser window!
pub fn smart_open_app(app: &str, on_show_studio: &dyn Fn()) -> Result<String> {
    if is_studio_window_query(app) {
        on_show_studio();
        unsafe {
            if let Ok(hwnd) = FindWindowW(None, w!("Novcept Studio"))
                && !hwnd.0.is_null()
            {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
        }
        return Ok("Restored and focused Novcept Studio window".into());
    }
    open_app(app)
}

/// Finds the existing open browser window with the highest tab count matching `query` (if any).
pub fn find_most_tabbed_window(query: &str) -> Option<OpenWindowInfo> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }
    enumerate_open_windows()
        .into_iter()
        .filter(|w| {
            w.process_name.to_ascii_lowercase().contains(&q)
                || w.title.to_ascii_lowercase().contains(&q)
        })
        .max_by_key(|w| {
            let tabs = if is_browser_process(&w.process_name) {
                capture_window_tabs(w.hwnd).len()
            } else {
                0
            };
            (tabs, usize::from(!w.is_minimized), usize::from(w.is_foreground))
        })
}

/// Resolves the user's real Windows Desktop folder (checking OneDrive Desktop first!).
pub fn resolve_real_desktop_dir() -> String {
    if let Ok(od) = std::env::var("OneDrive") {
        let cand = std::path::PathBuf::from(&od).join("Desktop");
        if cand.is_dir() {
            return cand.to_string_lossy().to_string();
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        let od_desk = std::path::PathBuf::from(&home).join("OneDrive").join("Desktop");
        if od_desk.is_dir() {
            return od_desk.to_string_lossy().to_string();
        }
        let plain = std::path::PathBuf::from(&home).join("Desktop");
        if plain.is_dir() {
            return plain.to_string_lossy().to_string();
        }
    }
    r"C:\Users\Public\Desktop".into()
}

/// Returns the preferred currently-open browser window (prioritizing Opera over Edge).
pub fn find_preferred_open_browser() -> Option<OpenWindowInfo> {
    enumerate_open_windows()
        .into_iter()
        .filter(|w| is_browser_process(&w.process_name))
        .max_by_key(|w| {
            let p = w.process_name.to_ascii_lowercase();
            let pref = if p == "opera.exe" {
                4
            } else if p != "msedge.exe" {
                3
            } else {
                1
            };
            let tabs = capture_window_tabs(w.hwnd).len();
            (pref, tabs, usize::from(!w.is_minimized), usize::from(w.is_foreground))
        })
}

/// Returns `true` when the active window is a Win11 XAML editor, IDE, or chat app where atomic
/// clipboard paste (`Ctrl+V`) preserves Azerbaijani Unicode & newlines much more reliably than
/// rapid `KEYEVENTF_UNICODE` keystrokes (never used for typing-test sites like Monkeytype).
pub fn is_paste_friendly_editor(process_name: &str, window_title: &str) -> bool {
    let title_low = window_title.to_ascii_lowercase();
    if title_low.contains("monkeytype")
        || title_low.contains("typeracer")
        || title_low.contains("10fastfingers")
        || title_low.contains("typing")
    {
        return false;
    }
    matches!(
        process_name.to_ascii_lowercase().as_str(),
        "notepad.exe"
            | "notepad++.exe"
            | "antigravity.exe"
            | "code.exe"
            | "cursor.exe"
            | "winword.exe"
            | "wordpad.exe"
            | "discord.exe"
            | "telegram.exe"
            | "whatsapp.exe"
            | "obsidian.exe"
    )
}

/// Visual OCR tab switcher for browsers like Opera GX whose custom tab strip does NOT expose
/// Windows UIA `TabItem` controls. Focuses the browser, scans its top 58px tab bar via fast
/// offline OCR (~15ms), and clicks the matching tab directly!
pub fn try_click_browser_tab_visually(target: &str, shield: bool) -> Option<String> {
    let q = target.trim().to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }
    let q_words: Vec<&str> = q.split_whitespace().collect();
    let browser = find_preferred_open_browser()?;
    restore_focus(browser.hwnd);
    std::thread::sleep(std::time::Duration::from_millis(85));

    let rect = jarvis_vision::foreground_window_rect()
        .map(|(_, r)| r)
        .unwrap_or_else(jarvis_vision::primary_screen_rect);
    let strip = jarvis_vision::ScreenRect {
        left: rect.left,
        top: rect.top,
        width: rect.width.max(320),
        height: 58.min(rect.height.max(58)),
    };
    let mut img = jarvis_vision::capture_region_rgb(strip, strip.width.min(1920) as u32, strip.height as u32).ok()?;
    if shield {
        let sens = jarvis_vision::enumerate_sensitive_window_rects();
        let _ = jarvis_vision::redact_rects_in_image(&mut img, &sens);
    }
    let items = jarvis_vision::ocr_captured_image(&img, 40).ok()?;
    let mut best: Option<(i32, jarvis_vision::OcrLineItem)> = None;
    for item in items {
        let low = item.text.to_ascii_lowercase();
        let score = if low == q {
            1000
        } else if low.contains(&q) {
            850
        } else if !q_words.is_empty() && q_words.iter().all(|w| low.contains(w)) {
            700
        } else {
            continue;
        };
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, item));
        }
    }
    let (_, hit) = best?;
    jarvis_input::click_at(hit.cx, hit.cy).ok()?;
    Some(format!(
        "Switched to tab \"{}\" in {} via visual tab bar ({}, {})",
        hit.text, browser.process_name, hit.cx, hit.cy
    ))
}

/// Returns the title and process name of the current foreground desktop window (best-effort).
pub fn current_foreground_summary() -> (String, String) {
    for w in enumerate_open_windows() {
        if w.is_foreground {
            return (w.process_name, w.title);
        }
    }
    (String::new(), String::new())
}
