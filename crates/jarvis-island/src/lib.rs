pub mod annotation_overlay;
pub mod cursor_overlay;
pub mod mascots;
pub mod renderer;
pub mod window;

use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

static OVERLAY_HWNDS: OnceLock<Mutex<Vec<isize>>> = OnceLock::new();

pub(crate) fn register_overlay_hwnd(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    let list = OVERLAY_HWNDS.get_or_init(|| Mutex::new(Vec::new()));
    let mut g = list.lock();
    if !g.contains(&hwnd) {
        g.push(hwnd);
    }
}

/// Toggles `WDA_EXCLUDEFROMCAPTURE` on Novcept's Notch, Animation, and AI Cursor overlays.
/// Default is `WDA_NONE` (100% visible in user PrintScreen / Snipping Tool / OBS recordings),
/// and flipped to `WDA_EXCLUDEFROMCAPTURE` ONLY during the ~16ms window when Novcept captures
/// its own screenshot for the AI (zero visible flicker on the user's monitor).
pub fn set_overlays_excluded_from_capture(excluded: bool) {
    let Some(list) = OVERLAY_HWNDS.get() else {
        return;
    };
    let affinity = if excluded {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    let hwnds: Vec<isize> = list.lock().clone();
    for raw in hwnds {
        if raw != 0 {
            unsafe {
                let _ = SetWindowDisplayAffinity(HWND(raw as *mut c_void), affinity);
            }
        }
    }
}

pub use annotation_overlay::{
    clear_screen_annotations, push_screen_annotation, run_annotation_overlay_thread,
    select_chalk_font_family, select_chalk_font_family_wide, shutdown_annotation_overlay,
};
pub use cursor_overlay::{
    cursor_click_at, cursor_drag_to, cursor_hide, cursor_move_to, cursor_say,
    run_cursor_overlay_thread, set_virtual_cursor_enabled, shutdown_cursor_overlay,
};
pub use window::{
    rebind_voice_hotkey, run_island_loop, run_island_thread, set_notch_click_through, set_ptt_mode,
    shutdown_island, wake_island,
};
