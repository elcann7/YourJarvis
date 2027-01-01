use crate::renderer::{
    FLOATING_TOP_OFFSET, HitRegions, HoverTarget, render_notch_with_state, target_geometry,
};
use anyhow::{Result, anyhow};
use jarvis_core::{IslandCommand, IslandPhase, SharedIslandState, Spring1D};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    COLORREF, GlobalFree, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetMonitorInfoW,
    HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    ScreenToClient, SelectObject,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN, RegisterHotKey, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    UnregisterHotKey, VK_BACK, VK_CONTROL, VK_ESCAPE, VK_F1, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6,
    VK_F7, VK_F8, VK_F9, VK_F10, VK_F11, VK_F12, VK_RETURN, VK_SPACE,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CS_HREDRAW, CS_VREDRAW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, GWL_EXSTYLE, GetCursorPos, GetForegroundWindow,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, HTCLIENT, HWND_TOPMOST, IDC_ARROW, IDC_HAND,
    IDI_APPLICATION, IsWindow, KillTimer, LoadCursorW, LoadIconW, MA_ACTIVATE, MA_NOACTIVATE,
    MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SM_CXSCREEN, SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SetCursor, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TPM_BOTTOMALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow,
    WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_CHAR, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_NULL, WM_RBUTTONUP,
    WM_SETCURSOR, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

const CF_UNICODETEXT: u32 = 13;
const COPY_FEEDBACK_MS: u64 = 1800;

const TIMER_FRAME: usize = 1;
const FRAME_MS_ACTIVE: u32 = 8; // ~120 Hz while morphing or active
const FRAME_MS_IDLE: u32 = 500; // ~0% idle CPU when settled in Ambient

const HOTKEY_VOICE: i32 = 0x7A01;
const HOTKEY_DRAWER: i32 = 0x7A02;
const HOTKEY_LIVE: i32 = 0x7A03;

const TRAY_ICON_ID: u32 = 0x7A10;
const WM_TRAY: u32 = WM_APP + 1;
const WM_WAKE_ISLAND: u32 = WM_APP + 2;
const WM_SHUTDOWN_ISLAND: u32 = WM_APP + 3;
const WM_REBIND_HOTKEY: u32 = WM_APP + 4;
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

const MENU_STUDIO: usize = 2001;
const MENU_VOICE: usize = 2002;
const MENU_LIVE: usize = 2005;
const MENU_DRAWER: usize = 2003;
const MENU_QUIT: usize = 2004;

const SPRING_OMEGA: f32 = 24.0;

static ISLAND_HWND: AtomicIsize = AtomicIsize::new(0);
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static VOICE_HOTKEY_SPEC: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);
static PTT_ENABLED: AtomicBool = AtomicBool::new(false);
static PTT_WATCHER_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Enables Push-to-Talk hold-and-release behavior on the global voice hotkey.
pub fn set_ptt_mode(enabled: bool) {
    PTT_ENABLED.store(enabled, Ordering::Release);
}

/// Parses a human-readable hotkey (e.g. `Alt+Shift+J`, `Ctrl+Shift+Space`, `F8`) into Win32
/// `RegisterHotKey` modifiers + virtual key code. Rejects bare `Alt+Space` (Windows system menu).
pub fn parse_win32_hotkey(spec: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = MOD_NOREPEAT.0;
    let mut vk: Option<u32> = None;

    for raw in spec.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        match tok.as_str() {
            "alt" | "option" => mods |= MOD_ALT.0,
            "ctrl" | "control" => mods |= MOD_CONTROL.0,
            "shift" => mods |= MOD_SHIFT.0,
            "win" | "super" | "meta" => mods |= MOD_WIN.0,
            "space" => vk = Some(VK_SPACE.0 as u32),
            "f1" => vk = Some(VK_F1.0 as u32),
            "f2" => vk = Some(VK_F2.0 as u32),
            "f3" => vk = Some(VK_F3.0 as u32),
            "f4" => vk = Some(VK_F4.0 as u32),
            "f5" => vk = Some(VK_F5.0 as u32),
            "f6" => vk = Some(VK_F6.0 as u32),
            "f7" => vk = Some(VK_F7.0 as u32),
            "f8" => vk = Some(VK_F8.0 as u32),
            "f9" => vk = Some(VK_F9.0 as u32),
            "f10" => vk = Some(VK_F10.0 as u32),
            "f11" => vk = Some(VK_F11.0 as u32),
            "f12" => vk = Some(VK_F12.0 as u32),
            single if single.len() == 1 => {
                let b = single.as_bytes()[0];
                if b.is_ascii_alphanumeric() {
                    vk = Some(b.to_ascii_uppercase() as u32);
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }

    let key = vk?;
    let base_mods = mods & !MOD_NOREPEAT.0;
    // Block bare `Alt+Space` (system window menu conflict) and bare printable keys without modifiers.
    if key == VK_SPACE.0 as u32 && base_mods == MOD_ALT.0 {
        return None;
    }
    let is_fn_key = (VK_F1.0 as u32..=VK_F12.0 as u32).contains(&key);
    if base_mods == 0 && !is_fn_key {
        return None;
    }
    Some((HOT_KEY_MODIFIERS(mods), key))
}

unsafe fn register_voice_hotkey(hwnd: HWND) {
    let spec = VOICE_HOTKEY_SPEC
        .lock()
        .clone()
        .unwrap_or_else(|| "Alt+Shift+J".to_string());
    let (mods, vk) = parse_win32_hotkey(&spec)
        .unwrap_or((HOT_KEY_MODIFIERS(MOD_ALT.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0), 'J' as u32));
    unsafe {
        let _ = UnregisterHotKey(hwnd, HOTKEY_VOICE);
        let _ = RegisterHotKey(hwnd, HOTKEY_VOICE, mods, vk);
    }
}

/// Updates the active Win32 global voice toggle hotkey immediately (without restarting the app).
pub fn rebind_voice_hotkey(spec: &str) {
    let clean = spec.trim();
    if !clean.is_empty() {
        *VOICE_HOTKEY_SPEC.lock() = Some(clean.to_string());
    }
    let raw = ISLAND_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_REBIND_HOTKEY, WPARAM(0), LPARAM(0));
        }
    }
}

fn taskbar_created_msg() -> u32 {
    static MSG_ID: OnceLock<u32> = OnceLock::new();
    *MSG_ID.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

/// Immediately wakes the Notch UI thread to render updated state at 120 FPS.
/// Temporarily makes the top Notch click-through (`WS_EX_TRANSPARENT`) while Novcept clicks
/// browser tabs or UI elements sitting in the top-center bezel zone (`y <= 110`).
pub fn set_notch_click_through(transparent: bool) {
    let raw = ISLAND_HWND.load(Ordering::Acquire);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut std::ffi::c_void);
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = if transparent {
            cur | (WS_EX_TRANSPARENT.0 as isize)
        } else {
            cur & !(WS_EX_TRANSPARENT.0 as isize)
        };
        if next != cur {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
    }
}

pub fn wake_island() {
    let raw = ISLAND_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_WAKE_ISLAND, WPARAM(0), LPARAM(0));
        }
    }
}

/// Gracefully shuts down the Notch window, tray icon, and hotkeys.
pub fn shutdown_island() {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    let raw = ISLAND_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_SHUTDOWN_ISLAND, WPARAM(0), LPARAM(0));
        }
    }
}

/// Spawns the MacBook Pro Dynamic Notch on its own dedicated Win32 GUI thread so
/// `jarvis-studio` (or another GUI) can own the main thread cleanly.
pub fn run_island_thread(
    state: SharedIslandState,
    cmd_tx: mpsc::Sender<IslandCommand>,
) -> Result<JoinHandle<()>> {
    SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    let handle = std::thread::Builder::new()
        .name("yourjarvis-island".into())
        .spawn(move || {
            let _ = run_island_loop(state, cmd_tx);
        })?;
    Ok(handle)
}

/// Persistent Win32 memory DC + top-down 32bpp DIB section cache.
/// Reallocated ONLY when the required bitmap size exceeds the cached capacity.
struct SurfaceCache {
    mem_dc: HDC,
    hbmp: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    cap_w: i32,
    cap_h: i32,
}

impl SurfaceCache {
    fn new() -> Self {
        Self {
            mem_dc: HDC::default(),
            hbmp: HBITMAP::default(),
            old_obj: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            cap_w: 0,
            cap_h: 0,
        }
    }

    unsafe fn ensure_capacity(&mut self, req_w: i32, req_h: i32) -> bool {
        if !self.bits.is_null() && req_w <= self.cap_w && req_h <= self.cap_h {
            return true;
        }
        unsafe {
            if self.mem_dc.is_invalid() {
                self.mem_dc = CreateCompatibleDC(HDC::default());
                if self.mem_dc.is_invalid() {
                    return false;
                }
            }
            if !self.hbmp.is_invalid() {
                SelectObject(self.mem_dc, self.old_obj);
                let _ = DeleteObject(self.hbmp);
                self.hbmp = HBITMAP::default();
                self.old_obj = HGDIOBJ::default();
                self.bits = std::ptr::null_mut();
            }

            // Grow with generous headroom so normal spring morphing never reallocates per frame.
            let new_w = (req_w.max(self.cap_w).max(520) + 63) & !63;
            let new_h = (req_h.max(self.cap_h).max(160) + 31) & !31;

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: new_w,
                    biHeight: -new_h, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(hbmp) = CreateDIBSection(self.mem_dc, &bmi, DIB_RGB_COLORS, &mut ptr, None, 0)
            else {
                return false;
            };
            if ptr.is_null() {
                let _ = DeleteObject(hbmp);
                return false;
            }
            self.old_obj = SelectObject(self.mem_dc, hbmp);
            self.hbmp = hbmp;
            self.bits = ptr as *mut u8;
            self.cap_w = new_w;
            self.cap_h = new_h;
            true
        }
    }

    /// Uploads a premultiplied RGBA frame `(w x h)` into the cached premultiplied BGRA DIB and
    /// presents it via `UpdateLayeredWindow`.
    unsafe fn present(&mut self, hwnd: HWND, rgba: &[u8], w: i32, h: i32, win_x: i32, win_y: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        unsafe {
            if !self.ensure_capacity(w, h) {
                return;
            }
            let cap_w = self.cap_w as usize;
            let row_px = w as usize;
            let rows = h as usize;
            let dst_all = std::slice::from_raw_parts_mut(self.bits, cap_w * self.cap_h as usize * 4);

            for y in 0..rows {
                let src_row = &rgba[y * row_px * 4..(y + 1) * row_px * 4];
                let dst_row = &mut dst_all[y * cap_w * 4..(y * cap_w + row_px) * 4];
                for (d, s) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }

            let pt_dst = POINT { x: win_x, y: win_y };
            let sz = SIZE { cx: w, cy: h };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                HDC::default(),
                Some(&pt_dst),
                Some(&sz),
                self.mem_dc,
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }
}

impl Drop for SurfaceCache {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.hbmp.is_invalid() {
                    SelectObject(self.mem_dc, self.old_obj);
                    let _ = DeleteObject(self.hbmp);
                }
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

#[derive(Clone, PartialEq)]
struct RenderKey {
    phase: IslandPhase,
    floating_notch: bool,
    live_mode_active: bool,
    live_mic_muted: bool,
    live_bg_active: bool,
    live_bg_status: String,
    action_mode_badge: &'static str,
    lang_badge: &'static str,
    status_line: String,
    live_transcript: String,
    answer_text: String,
    input_draft: String,
    last_error: Option<String>,
    pending_confirm_sig: Option<(String, String, i32)>,
    scroll_y_q: i32,
    copied_feedback: bool,
    hover: HoverTarget,
    w_q: i32,
    h_q: i32,
    r_q: i32,
    dpi_q: i32,
    mon_rect: (i32, i32, i32, i32),
}

struct IslandRuntime {
    state: SharedIslandState,
    cmd_tx: mpsc::Sender<IslandCommand>,
    spring_w: Spring1D,
    spring_h: Spring1D,
    spring_r: Spring1D,
    smooth_wave: [f32; 12],
    last_tick: Instant,
    started: Instant,
    hits: HitRegions,
    hover: HoverTarget,
    tracking_mouse: bool,
    last_phase: IslandPhase,
    focus_enabled: bool,
    drawer_was_activated: bool,
    drawer_released: bool,
    dpi_scale: f32,
    timer_interval_ms: u32,
    idle_keepalive_ticks: u32,
    pending_high_surrogate: Option<u16>,
    answer_scroll_y: f32,
    last_answer_text: String,
    copied_until: Option<Instant>,
    pixel_buf: Vec<u8>,
    surface: SurfaceCache,
    last_key: Option<RenderKey>,
}

/// Copies UTF-8 text into the Windows clipboard cleanly as `CF_UNICODETEXT`.
fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(hmem);
        let ok = SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0)).is_ok();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        let _ = CloseClipboard();
        ok
    }
}

thread_local! {
    static RUNTIME: RefCell<Option<IslandRuntime>> = const { RefCell::new(None) };
}

/// Runs the native Win32 MacBook Pro Dynamic Notch message loop on the calling thread.
pub fn run_island_loop(
    state: SharedIslandState,
    cmd_tx: mpsc::Sender<IslandCommand>,
) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        let class_name = w!("YourJarvisMacNotchClass");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let ex_style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(
            ex_style,
            class_name,
            w!("Novcept"),
            WS_POPUP,
            0,
            0,
            166,
            26,
            HWND::default(),
            None,
            hinst,
            None,
        )?;
        if hwnd.0.is_null() {
            return Err(anyhow!("CreateWindowExW failed for YourJarvis notch"));
        }

        // Keep Notch visible in user PrintScreen/OBS by default; dynamically excluded ONLY during
        // Novcept's own 16ms AI screenshot captures via `register_overlay_hwnd`.
        crate::register_overlay_hwnd(hwnd.0 as isize);

        let snap = state.read();
        let (tw, th, tr) = target_geometry(&snap);
        let dpi = (GetDpiForWindow(hwnd) as f32 / 96.0).max(1.0);

        RUNTIME.with(|cell| {
            *cell.borrow_mut() = Some(IslandRuntime {
                state,
                cmd_tx,
                spring_w: Spring1D::new(tw, SPRING_OMEGA),
                spring_h: Spring1D::new(th, SPRING_OMEGA),
                spring_r: Spring1D::new(tr, SPRING_OMEGA),
                smooth_wave: [0.06; 12],
                last_tick: Instant::now(),
                started: Instant::now(),
                hits: HitRegions::default(),
                hover: HoverTarget::None,
                tracking_mouse: false,
                last_phase: snap.phase,
                focus_enabled: false,
                drawer_was_activated: false,
                drawer_released: false,
                dpi_scale: dpi,
                timer_interval_ms: 0,
                idle_keepalive_ticks: 0,
                pending_high_surrogate: None,
                answer_scroll_y: 0.0,
                last_answer_text: snap.answer_text.clone(),
                copied_until: None,
                pixel_buf: Vec::new(),
                surface: SurfaceCache::new(),
                last_key: None,
            });
        });

        ISLAND_HWND.store(hwnd.0 as isize, Ordering::Release);

        // Register global shortcuts: configured Voice toggle (default Alt+Shift+J), Alt+Shift+K (Drawer), Alt+Shift+L (Live Mode).
        register_voice_hotkey(hwnd);
        let drawer_mods = HOT_KEY_MODIFIERS(MOD_ALT.0 | MOD_SHIFT.0 | MOD_NOREPEAT.0);
        let _ = RegisterHotKey(hwnd, HOTKEY_DRAWER, drawer_mods, 'K' as u32);
        let _ = RegisterHotKey(hwnd, HOTKEY_LIVE, drawer_mods, 'L' as u32);

        // Touch TaskbarCreated message id once so Explorer restarts restore the tray icon.
        let _ = taskbar_created_msg();
        add_tray_icon(hwnd);

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );

        tick_and_present(hwnd, true);

        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
            let _ = PostMessageW(hwnd, WM_SHUTDOWN_ISLAND, WPARAM(0), LPARAM(0));
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        ISLAND_HWND.store(0, Ordering::Release);
        let _ = KillTimer(hwnd, TIMER_FRAME);
        let _ = UnregisterHotKey(hwnd, HOTKEY_VOICE);
        let _ = UnregisterHotKey(hwnd, HOTKEY_DRAWER);
        let _ = UnregisterHotKey(hwnd, HOTKEY_LIVE);
        remove_tray_icon(hwnd);
        RUNTIME.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
    Ok(())
}

/// Primary monitor `(rcMonitor, rcWork)` in physical screen pixels.
unsafe fn primary_monitor_rects() -> (RECT, RECT) {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            return (info.rcMonitor, info.rcWork);
        }
        let w = GetSystemMetrics(SM_CXSCREEN).max(1280);
        let fallback = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: 1080,
        };
        (fallback, fallback)
    }
}

/// Captures the current foreground window into `state.target_hwnd` if it is a valid non-notch window.
unsafe fn capture_target_hwnd(hwnd: HWND, state: &SharedIslandState) -> isize {
    unsafe {
        let prev = GetForegroundWindow();
        if prev != hwnd && !prev.0.is_null() {
            let raw = prev.0 as isize;
            state.update(|s| s.target_hwnd = raw);
            return raw;
        }
        state.read().target_hwnd
    }
}

unsafe fn restore_foreground(hwnd: HWND, target_hwnd: isize) {
    if target_hwnd == 0 {
        return;
    }
    let target = HWND(target_hwnd as *mut _);
    if target == hwnd {
        return;
    }
    unsafe {
        if IsWindow(target).as_bool() {
            let _ = SetForegroundWindow(target);
        }
    }
}

unsafe fn set_focusable(hwnd: HWND, focusable: bool) {
    unsafe {
        let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = if focusable {
            cur & !(WS_EX_NOACTIVATE.0 as isize)
        } else {
            cur | (WS_EX_NOACTIVATE.0 as isize)
        };
        if next != cur {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
        if focusable {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(hwnd);
        }
    }
}

unsafe fn set_timer_rate(hwnd: HWND, rt: &mut IslandRuntime, interval_ms: u32) {
    if rt.timer_interval_ms != interval_ms {
        unsafe {
            let _ = SetTimer(hwnd, TIMER_FRAME, interval_ms, None);
        }
        rt.timer_interval_ms = interval_ms;
    }
}

/// Opens the inline command Drawer: FIRST records the non-notch foreground window, drops the
/// `RefCell` borrow, and THEN calls Win32 focus APIs so re-entrant `WM_ACTIVATE` never panics!
unsafe fn open_drawer_now(hwnd: HWND, pre_captured_fg: Option<HWND>) {
    let cmd_tx = RUNTIME.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(rt) = borrow.as_mut() else {
            return None;
        };

        unsafe {
            if let Some(prev) = pre_captured_fg {
                if prev != hwnd && !prev.0.is_null() {
                    rt.state.update(|s| s.target_hwnd = prev.0 as isize);
                }
            } else {
                capture_target_hwnd(hwnd, &rt.state);
            }
        }

        rt.state.update(|s| {
            s.phase = IslandPhase::Drawer;
            s.last_error = None;
        });
        rt.last_phase = IslandPhase::Drawer;
        rt.drawer_released = false;
        rt.drawer_was_activated = false;
        rt.focus_enabled = true;
        rt.last_tick = Instant::now();
        rt.last_key = None;
        unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
        Some(rt.cmd_tx.clone())
    });

    if let Some(tx) = cmd_tx {
        // Call synchronous Win32 activation OUTSIDE `RUNTIME.borrow_mut()`!
        unsafe { set_focusable(hwnd, true) };
        let _ = tx.send(IslandCommand::OpenDrawer);
        unsafe { tick_and_present(hwnd, true) };
    }
}

/// Closes the Drawer on Esc / Close click: drops the `RefCell` borrow before re-adding
/// `WS_EX_NOACTIVATE` and restoring foreground focus so `WM_ACTIVATE` never panics!
unsafe fn close_drawer_and_restore(hwnd: HWND, emit_close: bool) {
    let info = RUNTIME.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(rt) = borrow.as_mut() else {
            return None;
        };

        let target_hwnd = rt.state.read().target_hwnd;
        rt.focus_enabled = false;
        rt.drawer_was_activated = false;
        rt.drawer_released = true;
        rt.last_phase = IslandPhase::Ambient;
        rt.last_tick = Instant::now();
        rt.last_key = None;

        rt.state.update(|s| {
            s.phase = IslandPhase::Ambient;
            s.input_draft.clear();
            s.live_transcript.clear();
        });
        unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
        Some((target_hwnd, rt.cmd_tx.clone()))
    });

    if let Some((target_hwnd, tx)) = info {
        unsafe {
            set_focusable(hwnd, false);
            restore_foreground(hwnd, target_hwnd);
        }
        if emit_close {
            let _ = tx.send(IslandCommand::CloseToAmbient);
        }
        unsafe { tick_and_present(hwnd, true) };
    }
}

/// Submits typed Drawer text on Enter: drops the `RefCell` borrow before restoring foreground
/// window focus so `WM_ACTIVATE` never panics, then emits `IslandCommand::SubmitText`.
unsafe fn submit_drawer_and_restore(hwnd: HWND) {
    let info = RUNTIME.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(rt) = borrow.as_mut() else {
            return None;
        };

        let snap = rt.state.read();
        let text = snap.input_draft.trim().to_string();
        if text.is_empty() {
            return None;
        }
        let target_hwnd = snap.target_hwnd;

        rt.focus_enabled = false;
        rt.drawer_was_activated = false;
        rt.drawer_released = true;
        rt.last_tick = Instant::now();
        rt.last_key = None;

        rt.state.update(|s| {
            s.input_draft.clear();
            s.last_error = None;
        });
        unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
        Some((text, target_hwnd, rt.cmd_tx.clone()))
    });

    if let Some((text, target_hwnd, tx)) = info {
        unsafe {
            set_focusable(hwnd, false);
            restore_foreground(hwnd, target_hwnd);
        }
        let _ = tx.send(IslandCommand::SubmitText { text, target_hwnd });
        unsafe { tick_and_present(hwnd, true) };
    }
}

unsafe fn tick_and_present(hwnd: HWND, force_draw: bool) {
    RUNTIME.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(rt) = borrow.as_mut() else { return };

        let now = Instant::now();
        let dt = (now - rt.last_tick).as_secs_f32().clamp(0.002, 0.05);
        rt.last_tick = now;

        let snap = rt.state.read();

        // Sync focus state cleanly if another thread changed `snap.phase`.
        if snap.phase != rt.last_phase {
            if snap.phase == IslandPhase::Drawer && !rt.drawer_released {
                unsafe { capture_target_hwnd(hwnd, &rt.state) };
                rt.focus_enabled = true;
                rt.drawer_was_activated = false;
                unsafe { set_focusable(hwnd, true) };
            } else {
                if rt.focus_enabled {
                    rt.focus_enabled = false;
                    rt.drawer_was_activated = false;
                    unsafe {
                        set_focusable(hwnd, false);
                        restore_foreground(hwnd, snap.target_hwnd);
                    }
                }
                if snap.phase != IslandPhase::Drawer {
                    rt.drawer_released = false;
                }
            }
            rt.last_phase = snap.phase;
        }

        // Smoothly step springs (omega = 24.0) for buttery MacBook Pro morphing.
        let (tw, th, tr) = target_geometry(&snap);
        rt.spring_w.set_target(tw);
        rt.spring_h.set_target(th);
        rt.spring_r.set_target(tr);
        let moving_w = rt.spring_w.step(dt);
        let moving_h = rt.spring_h.step(dt);
        let moving_r = rt.spring_r.step(dt);
        let spring_moving = moving_w || moving_h || moving_r;

        // Resample 16-band waveform -> 12 smooth bars when listening.
        let wave_alpha = 1.0 - (-22.0 * dt).exp();
        if snap.phase == IslandPhase::Listening {
            for i in 0..12 {
                let src_idx = (i * 15) / 11;
                let target = snap.waveform[src_idx].clamp(0.0, 1.0);
                rt.smooth_wave[i] += (target - rt.smooth_wave[i]) * wave_alpha;
            }
        } else {
            for bar in &mut rt.smooth_wave {
                *bar += (0.06 - *bar) * wave_alpha;
            }
        }

        // Reset scroll offset whenever answer text changes or we leave Answer mode.
        if snap.phase != IslandPhase::Answer
            || snap.pending_confirmation.is_some()
            || snap.answer_text != rt.last_answer_text
        {
            rt.answer_scroll_y = 0.0;
            rt.last_answer_text = snap.answer_text.clone();
            if snap.phase != IslandPhase::Answer {
                rt.copied_until = None;
            }
        }

        let copied_feedback = match rt.copied_until {
            Some(until) if until > now => true,
            Some(_) => {
                rt.copied_until = None;
                rt.last_key = None;
                false
            }
            None => false,
        };

        // Adaptive 120 Hz vs 500 ms timer: zero idle CPU when settled in Ambient!
        let active_phase = matches!(
            snap.phase,
            IslandPhase::Listening
                | IslandPhase::Working
                | IslandPhase::Yielded
                | IslandPhase::Drawer
        );
        let needs_fast_timer = spring_moving || active_phase || copied_feedback;
        let desired_ms = if needs_fast_timer {
            FRAME_MS_ACTIVE
        } else {
            FRAME_MS_IDLE
        };
        unsafe { set_timer_rate(hwnd, rt, desired_ms) };

        let (mon_rect, work_rect) = unsafe { primary_monitor_rects() };
        let pending_confirm_sig = snap.pending_confirmation.as_ref().map(|p| {
            (
                p.reason.clone(),
                p.goal.clone(),
                (p.risk_prob * 100.0).round() as i32,
            )
        });
        let key = RenderKey {
            phase: snap.phase,
            floating_notch: snap.floating_notch,
            live_mode_active: snap.live_mode_active,
            live_mic_muted: snap.live_mic_muted,
            live_bg_active: snap.live_bg_active,
            live_bg_status: snap.live_bg_status.clone(),
            action_mode_badge: snap.action_mode.badge(),
            lang_badge: snap.voice_language.badge(),
            status_line: snap.status_line.clone(),
            live_transcript: snap.live_transcript.clone(),
            answer_text: snap.answer_text.clone(),
            input_draft: snap.input_draft.clone(),
            last_error: snap.last_error.clone(),
            pending_confirm_sig,
            scroll_y_q: (rt.answer_scroll_y * 10.0).round() as i32,
            copied_feedback,
            hover: rt.hover,
            w_q: (rt.spring_w.value * 20.0).round() as i32,
            h_q: (rt.spring_h.value * 20.0).round() as i32,
            r_q: (rt.spring_r.value * 20.0).round() as i32,
            dpi_q: (rt.dpi_scale * 100.0).round() as i32,
            mon_rect: (mon_rect.left, mon_rect.top, mon_rect.right, mon_rect.bottom),
        };

        // Skip rasterization & GDI upload completely when settled and nothing changed!
        if !force_draw && !needs_fast_timer && rt.last_key.as_ref() == Some(&key) {
            rt.idle_keepalive_ticks = rt.idle_keepalive_ticks.wrapping_add(1);
            if rt.idle_keepalive_ticks.is_multiple_of(3) {
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            return;
        }
        rt.idle_keepalive_ticks = 0;

        let elapsed_t = rt.started.elapsed().as_secs_f32();
        let (px_w, px_h, hits) = render_notch_with_state(
            &mut rt.pixel_buf,
            &snap,
            rt.spring_w.value,
            rt.spring_h.value,
            rt.spring_r.value,
            rt.dpi_scale,
            elapsed_t,
            &rt.smooth_wave,
            rt.hover,
            rt.answer_scroll_y,
            copied_feedback,
        );
        rt.answer_scroll_y = rt.answer_scroll_y.clamp(0.0, hits.max_scroll.max(0.0));
        rt.hits = hits;

        let win_x = mon_rect.left + ((mon_rect.right - mon_rect.left) - px_w as i32) / 2;
        let win_y = if snap.floating_notch {
            work_rect.top + (FLOATING_TOP_OFFSET * rt.dpi_scale).round() as i32
        } else {
            // Docked flush against the y = 0 top bezel of the primary monitor.
            mon_rect.top
        };

        unsafe {
            rt.surface
                .present(hwnd, &rt.pixel_buf, px_w as i32, px_h as i32, win_x, win_y);
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        rt.last_key = Some(key);
    });
}

fn is_ctrl_down() -> bool {
    unsafe { (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER if wparam.0 == TIMER_FRAME => {
            unsafe { tick_and_present(hwnd, false) };
            LRESULT(0)
        }
        WM_WAKE_ISLAND => {
            RUNTIME.with(|cell| {
                if let Some(rt) = cell.borrow_mut().as_mut() {
                    rt.last_tick = Instant::now();
                    rt.last_key = None;
                    unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
                }
            });
            unsafe { tick_and_present(hwnd, true) };
            LRESULT(0)
        }
        WM_SHUTDOWN_ISLAND => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_REBIND_HOTKEY => {
            unsafe { register_voice_hotkey(hwnd) };
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => {
            // NEVER steal focus during Ambient, Listening, Working, Yielded, or Answer!
            let allow_activate = RUNTIME.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .is_some_and(|rt| rt.focus_enabled && rt.state.read().phase == IslandPhase::Drawer)
            });
            LRESULT(if allow_activate {
                MA_ACTIVATE as isize
            } else {
                MA_NOACTIVATE as isize
            })
        }
        WM_ACTIVATE => {
            let state_lo = (wparam.0 & 0xFFFF) as u32;
            let dismiss_tx = RUNTIME.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let Some(rt) = borrow.as_mut() else {
                    return None;
                };
                if state_lo != WA_INACTIVE {
                    if rt.focus_enabled {
                        rt.drawer_was_activated = true;
                    }
                    return None;
                }
                // User clicked outside the Drawer onto another app: cleanly re-lock NOACTIVATE
                // and collapse WITHOUT stealing focus back from the window they just clicked.
                if rt.focus_enabled && rt.drawer_was_activated {
                    rt.focus_enabled = false;
                    rt.drawer_was_activated = false;
                    rt.drawer_released = true;
                    rt.last_phase = IslandPhase::Ambient;
                    rt.last_key = None;
                    rt.state.update(|s| {
                        s.phase = IslandPhase::Ambient;
                        s.input_draft.clear();
                    });
                    unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
                    return Some(rt.cmd_tx.clone());
                }
                None
            });
            if let Some(tx) = dismiss_tx {
                unsafe { set_focusable(hwnd, false) };
                let _ = tx.send(IslandCommand::CloseToAmbient);
                unsafe { tick_and_present(hwnd, true) };
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            if id == HOTKEY_VOICE {
                if PTT_ENABLED.load(Ordering::Acquire) {
                    if !PTT_WATCHER_ACTIVE.swap(true, Ordering::AcqRel) {
                        let spec = VOICE_HOTKEY_SPEC
                            .lock()
                            .clone()
                            .unwrap_or_else(|| "Alt+Shift+J".to_string());
                        let vk = parse_win32_hotkey(&spec)
                            .map(|(_, k)| k as i32)
                            .unwrap_or('J' as i32);
                        let tx_opt = RUNTIME.with(|cell| {
                            cell.borrow_mut().as_mut().map(|rt| {
                                rt.last_tick = Instant::now();
                                unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
                                let _ = rt.cmd_tx.send(IslandCommand::StartPtt);
                                rt.cmd_tx.clone()
                            })
                        });
                        if let Some(tx) = tx_opt {
                            std::thread::spawn(move || {
                                // Poll main trigger key every 20ms until physically released.
                                std::thread::sleep(std::time::Duration::from_millis(45));
                                loop {
                                    let down = (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0;
                                    if !down || SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                                        break;
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(20));
                                }
                                let _ = tx.send(IslandCommand::ReleasePtt);
                                PTT_WATCHER_ACTIVE.store(false, Ordering::Release);
                                wake_island();
                            });
                        } else {
                            PTT_WATCHER_ACTIVE.store(false, Ordering::Release);
                        }
                    }
                } else {
                    RUNTIME.with(|cell| {
                        if let Some(rt) = cell.borrow_mut().as_mut() {
                            rt.last_tick = Instant::now();
                            unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
                            let _ = rt.cmd_tx.send(IslandCommand::ToggleVoice);
                        }
                    });
                }
            } else if id == HOTKEY_DRAWER {
                let is_drawer = RUNTIME.with(|cell| {
                    cell.borrow()
                        .as_ref()
                        .is_some_and(|rt| rt.state.read().phase == IslandPhase::Drawer)
                });
                if is_drawer {
                    unsafe { close_drawer_and_restore(hwnd, true) };
                } else {
                    unsafe { open_drawer_now(hwnd, None) };
                }
            } else if id == HOTKEY_LIVE {
                RUNTIME.with(|cell| {
                    if let Some(rt) = cell.borrow_mut().as_mut() {
                        rt.last_tick = Instant::now();
                        unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
                        let _ = rt.cmd_tx.send(IslandCommand::ToggleLiveMode);
                    }
                });
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let lx = (lparam.0 & 0xFFFF) as i16 as f32;
            let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
            let hover_changed = RUNTIME.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let Some(rt) = borrow.as_mut() else {
                    return false;
                };
                if !rt.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    rt.tracking_mouse = true;
                }
                let phase = rt.state.read().phase;
                let next_hover = rt.hits.hit_test(lx / rt.dpi_scale, ly / rt.dpi_scale, phase);
                if next_hover != rt.hover {
                    rt.hover = next_hover;
                    rt.last_key = None;
                    return true;
                }
                false
            });
            if hover_changed {
                unsafe { tick_and_present(hwnd, true) };
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE_MSG => {
            let hover_changed = RUNTIME.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let Some(rt) = borrow.as_mut() else {
                    return false;
                };
                rt.tracking_mouse = false;
                if rt.hover != HoverTarget::None {
                    rt.hover = HoverTarget::None;
                    rt.last_key = None;
                    return true;
                }
                false
            });
            if hover_changed {
                unsafe { tick_and_present(hwnd, true) };
            }
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_SETCURSOR => {
            let interactive = RUNTIME.with(|cell| {
                let borrow = cell.borrow();
                let Some(rt) = borrow.as_ref() else {
                    return false;
                };
                let mut pt = POINT::default();
                unsafe {
                    if GetCursorPos(&mut pt).is_err() || !ScreenToClient(hwnd, &mut pt).as_bool() {
                        return false;
                    }
                }
                let phase = rt.state.read().phase;
                let hit = rt
                    .hits
                    .hit_test(pt.x as f32 / rt.dpi_scale, pt.y as f32 / rt.dpi_scale, phase);
                HitRegions::is_interactive(hit)
            });
            if let Ok(cur) =
                unsafe { LoadCursorW(None, if interactive { IDC_HAND } else { IDC_ARROW }) }
            {
                unsafe { SetCursor(cur) };
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as f32;
            let scrolled = RUNTIME.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let Some(rt) = borrow.as_mut() else {
                    return false;
                };
                if rt.hits.max_scroll <= 0.5 {
                    return false;
                }
                let next = (rt.answer_scroll_y - (delta / 120.0) * 42.0)
                    .clamp(0.0, rt.hits.max_scroll);
                if (next - rt.answer_scroll_y).abs() > 0.1 {
                    rt.answer_scroll_y = next;
                    rt.last_key = None;
                    return true;
                }
                false
            });
            if scrolled {
                unsafe { tick_and_present(hwnd, true) };
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let lx = (lparam.0 & 0xFFFF) as i16 as f32;
            let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;

            enum ClickAction {
                None,
                Send(IslandCommand),
                CopyAnswer(String),
                OpenDrawer,
                CloseDrawer,
                SwitchDrawerToVoice,
            }

            let action = RUNTIME.with(|cell| {
                let borrow = cell.borrow();
                let Some(rt) = borrow.as_ref() else {
                    return ClickAction::None;
                };
                let snap_r = rt.state.read();
                let phase = snap_r.phase;
                let answer_text = snap_r.answer_text.clone();
                drop(snap_r);
                let hit = rt.hits.hit_test(lx / rt.dpi_scale, ly / rt.dpi_scale, phase);
                match hit {
                    HoverTarget::ConfirmApprove => {
                        ClickAction::Send(IslandCommand::ApprovePending)
                    }
                    HoverTarget::ConfirmCancel => ClickAction::Send(IslandCommand::CancelPending),
                    HoverTarget::Copy => ClickAction::CopyAnswer(answer_text),
                    HoverTarget::Capsule
                        if matches!(
                            phase,
                            IslandPhase::Ambient
                                | IslandPhase::Answer
                                | IslandPhase::Working
                                | IslandPhase::Yielded
                        ) =>
                    {
                        // Clicking the Notch in Ambient, Answer, or Working opens the sleek top
                        // typing Drawer immediately for instant prompt, reply, or live steering!
                        ClickAction::OpenDrawer
                    }
                    HoverTarget::Stop => ClickAction::Send(IslandCommand::StopTask),
                    HoverTarget::Close => {
                        if phase == IslandPhase::Drawer {
                            ClickAction::CloseDrawer
                        } else {
                            ClickAction::Send(IslandCommand::CloseToAmbient)
                        }
                    }
                    HoverTarget::Mode => ClickAction::Send(IslandCommand::CycleActionMode),
                    HoverTarget::Lang => ClickAction::Send(IslandCommand::CycleLanguage),
                    HoverTarget::Voice => {
                        if phase == IslandPhase::Drawer {
                            ClickAction::SwitchDrawerToVoice
                        } else {
                            ClickAction::Send(IslandCommand::ToggleVoice)
                        }
                    }
                    _ => ClickAction::None,
                }
            });

            match action {
                ClickAction::None => {}
                ClickAction::CopyAnswer(text) => {
                    if copy_text_to_clipboard(hwnd, &text) {
                        RUNTIME.with(|cell| {
                            if let Some(rt) = cell.borrow_mut().as_mut() {
                                rt.copied_until = Some(
                                    Instant::now() + Duration::from_millis(COPY_FEEDBACK_MS),
                                );
                                rt.last_tick = Instant::now();
                                rt.last_key = None;
                                unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
                            }
                        });
                        unsafe { tick_and_present(hwnd, true) };
                    }
                }
                ClickAction::Send(cmd) => {
                    RUNTIME.with(|cell| {
                        if let Some(rt) = cell.borrow_mut().as_mut() {
                            rt.last_tick = Instant::now();
                            rt.last_key = None;
                            unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
                            let _ = rt.cmd_tx.send(cmd);
                        }
                    });
                    unsafe { tick_and_present(hwnd, true) };
                }
                ClickAction::OpenDrawer => {
                    unsafe { open_drawer_now(hwnd, None) };
                }
                ClickAction::CloseDrawer => {
                    unsafe { close_drawer_and_restore(hwnd, true) };
                }
                ClickAction::SwitchDrawerToVoice => {
                    unsafe { close_drawer_and_restore(hwnd, false) };
                    RUNTIME.with(|cell| {
                        if let Some(rt) = cell.borrow_mut().as_mut() {
                            let _ = rt.cmd_tx.send(IslandCommand::ToggleVoice);
                        }
                    });
                }
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            // Right-clicking the Notch opens YourJarvis Studio!
            RUNTIME.with(|cell| {
                if let Some(rt) = cell.borrow_mut().as_mut() {
                    unsafe { capture_target_hwnd(hwnd, &rt.state) };
                    if rt.focus_enabled {
                        rt.focus_enabled = false;
                        rt.drawer_was_activated = false;
                        rt.drawer_released = true;
                        unsafe { set_focusable(hwnd, false) };
                    }
                    let _ = rt.cmd_tx.send(IslandCommand::OpenStudio);
                }
            });
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            let (in_drawer, has_pending_confirm) = RUNTIME.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .map(|rt| {
                        let s = rt.state.read();
                        (
                            s.phase == IslandPhase::Drawer,
                            s.pending_confirmation.is_some(),
                        )
                    })
                    .unwrap_or((false, false))
            });
            if has_pending_confirm && !in_drawer && (vk == VK_RETURN.0 || vk == VK_ESCAPE.0) {
                let cmd = if vk == VK_RETURN.0 {
                    IslandCommand::ApprovePending
                } else {
                    IslandCommand::CancelPending
                };
                RUNTIME.with(|cell| {
                    if let Some(rt) = cell.borrow_mut().as_mut() {
                        rt.last_tick = Instant::now();
                        rt.last_key = None;
                        unsafe { set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE) };
                        let _ = rt.cmd_tx.send(cmd);
                    }
                });
                unsafe { tick_and_present(hwnd, true) };
            } else if vk == VK_ESCAPE.0 {
                if in_drawer {
                    unsafe { close_drawer_and_restore(hwnd, true) };
                } else {
                    RUNTIME.with(|cell| {
                        if let Some(rt) = cell.borrow().as_ref() {
                            let _ = rt.cmd_tx.send(IslandCommand::CloseToAmbient);
                        }
                    });
                }
            } else if vk == VK_RETURN.0 && in_drawer {
                unsafe { submit_drawer_and_restore(hwnd) };
            } else if vk == VK_BACK.0 && in_drawer {
                let ctrl = is_ctrl_down();
                RUNTIME.with(|cell| {
                    if let Some(rt) = cell.borrow_mut().as_mut() {
                        rt.state.update(|s| {
                            if ctrl {
                                while s.input_draft.ends_with(char::is_whitespace) {
                                    s.input_draft.pop();
                                }
                                while let Some(c) = s.input_draft.chars().next_back() {
                                    if c.is_whitespace() {
                                        break;
                                    }
                                    s.input_draft.pop();
                                }
                            } else {
                                s.input_draft.pop();
                            }
                        });
                        rt.last_key = None;
                    }
                });
                unsafe { tick_and_present(hwnd, true) };
            }
            LRESULT(0)
        }
        WM_CHAR => {
            let unit = wparam.0 as u16;
            let updated = RUNTIME.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let Some(rt) = borrow.as_mut() else {
                    return false;
                };
                if rt.state.read().phase != IslandPhase::Drawer {
                    rt.pending_high_surrogate = None;
                    return false;
                }
                // Handle Ctrl+U (clear line).
                if unit == 0x15 {
                    rt.state.update(|s| s.input_draft.clear());
                    rt.last_key = None;
                    return true;
                }
                // Assemble UTF-16 surrogate pairs cleanly.
                let ch = if (0xD800..=0xDBFF).contains(&unit) {
                    rt.pending_high_surrogate = Some(unit);
                    return false;
                } else if (0xDC00..=0xDFFF).contains(&unit) {
                    let Some(hi) = rt.pending_high_surrogate.take() else {
                        return false;
                    };
                    let cp = 0x10000 + (((hi as u32 - 0xD800) << 10) | (unit as u32 - 0xDC00));
                    char::from_u32(cp)
                } else {
                    rt.pending_high_surrogate = None;
                    char::from_u32(unit as u32)
                };
                if let Some(c) = ch
                    && !c.is_control()
                {
                    rt.state.update(|s| {
                        if s.input_draft.chars().count() < 240 {
                            s.input_draft.push(c);
                        }
                    });
                    rt.last_key = None;
                    return true;
                }
                false
            });
            if updated {
                unsafe { tick_and_present(hwnd, true) };
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 & 0xFFFF) as f32 / 96.0).max(1.0);
            RUNTIME.with(|cell| {
                if let Some(rt) = cell.borrow_mut().as_mut() {
                    rt.dpi_scale = new_dpi;
                    rt.last_key = None;
                }
            });
            unsafe { tick_and_present(hwnd, true) };
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            RUNTIME.with(|cell| {
                if let Some(rt) = cell.borrow_mut().as_mut() {
                    rt.dpi_scale = (unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0).max(1.0);
                    rt.last_key = None;
                }
            });
            unsafe { tick_and_present(hwnd, true) };
            LRESULT(0)
        }
        WM_TRAY => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP {
                unsafe { handle_tray_menu(hwnd) };
            } else if ev == WM_LBUTTONUP {
                RUNTIME.with(|cell| {
                    if let Some(rt) = cell.borrow().as_ref() {
                        unsafe { capture_target_hwnd(hwnd, &rt.state) };
                        let _ = rt.cmd_tx.send(IslandCommand::OpenStudio);
                    }
                });
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        m if m == taskbar_created_msg() => {
            unsafe { add_tray_icon(hwnd) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn add_tray_icon(hwnd: HWND) {
    unsafe {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: LoadIconW(
                GetModuleHandleW(None).unwrap_or_default(),
                PCWSTR(1usize as *const u16),
            )
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default(),
            ..Default::default()
        };
        let tip = "Novcept · Click Notch to command · Right-click for Studio";
        for (dst, src) in nid.szTip.iter_mut().zip(tip.encode_utf16()) {
            *dst = src;
        }
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    unsafe {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// Displays the system tray context menu without losing track of the user's prior foreground app.
unsafe fn handle_tray_menu(hwnd: HWND) {
    unsafe {
        let pre_menu_fg = GetForegroundWindow();
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, MENU_STUDIO, w!("Open Novcept Studio"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_LIVE, w!("Toggle Live Mode (Alt+Shift+L)"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_VOICE, w!("Toggle Voice (Alt+Shift+J)"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_DRAWER, w!("Quick Command (Alt+Shift+K)"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Quit Novcept"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Required by Win32 so clicking outside dismisses the tray popup menu cleanly.
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);

        let valid_prev = if pre_menu_fg != hwnd && !pre_menu_fg.0.is_null() {
            Some(pre_menu_fg)
        } else {
            None
        };

        match picked.0 as usize {
            MENU_STUDIO => {
                RUNTIME.with(|cell| {
                    if let Some(rt) = cell.borrow().as_ref() {
                        if let Some(prev) = valid_prev {
                            rt.state.update(|s| s.target_hwnd = prev.0 as isize);
                        }
                        let _ = rt.cmd_tx.send(IslandCommand::OpenStudio);
                    }
                });
            }
            MENU_LIVE => {
                if let Some(prev) = valid_prev {
                    restore_foreground(hwnd, prev.0 as isize);
                }
                RUNTIME.with(|cell| {
                    if let Some(rt) = cell.borrow_mut().as_mut() {
                        rt.last_tick = Instant::now();
                        set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE);
                        let _ = rt.cmd_tx.send(IslandCommand::ToggleLiveMode);
                    }
                });
            }
            MENU_VOICE => {
                if let Some(prev) = valid_prev {
                    restore_foreground(hwnd, prev.0 as isize);
                }
                RUNTIME.with(|cell| {
                    if let Some(rt) = cell.borrow_mut().as_mut() {
                        rt.last_tick = Instant::now();
                        set_timer_rate(hwnd, rt, FRAME_MS_ACTIVE);
                        let _ = rt.cmd_tx.send(IslandCommand::ToggleVoice);
                    }
                });
            }
            MENU_DRAWER => {
                open_drawer_now(hwnd, valid_prev);
            }
            MENU_QUIT => {
                RUNTIME.with(|cell| {
                    if let Some(rt) = cell.borrow().as_ref() {
                        let _ = rt.cmd_tx.send(IslandCommand::Quit);
                    }
                });
                let _ = DestroyWindow(hwnd);
            }
            _ => {
                if let Some(prev) = valid_prev {
                    restore_foreground(hwnd, prev.0 as isize);
                }
            }
        }
    }
}
