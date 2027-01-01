//! 120 Hz click-through animated virtual cursor overlay:
//! - Pure anti-aliased `tiny-skia` cubic-bezier rounded matte-black dart cursor (~22 px, silky
//!   smooth edges at any DPI/angle/stretch — zero JPEG raster blur!)
//! - Matching procedural rounded Grab Hand during drags/strokes
//! - Velocity tilt + elastic squash/stretch + click bounce & soft ripple ring
//! - Sleek floating pure-black speech bubble (`cursor_say`) beside the AI cursor (Skydive style)
//!
//! Uses `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//! and `WDA_EXCLUDEFROMCAPTURE` so it never blocks clicks, steals focus, or appears in screenshots.

use anyhow::Result;
use fontdue::{Font, FontSettings};
use jarvis_core::Spring1D;
use parking_lot::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform,
};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC,
    HGDIOBJ, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, HWND_TOPMOST, KillTimer, MSG, PostMessageW, RegisterClassW, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetTimer,
    SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA,
    UpdateLayeredWindow, WM_APP, WM_DESTROY, WM_TIMER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

const OVERLAY_W: i32 = 420;
const OVERLAY_H: i32 = 160;
const TIP_X: f32 = 52.0;
const TIP_Y: f32 = 44.0;
const TICK_MS: u32 = 8; // ~120 Hz
const TIMER_CURSOR: usize = 9;
const WM_CURSOR_WAKE: u32 = WM_APP + 21;
const WM_CURSOR_QUIT: u32 = WM_APP + 22;

static OVERLAY_ENABLED: AtomicBool = AtomicBool::new(true);
static OVERLAY_HWND: AtomicIsize = AtomicIsize::new(0);
static OVERLAY_STOP: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorKind {
    Pointer,
    Grab,
}

#[derive(Debug)]
struct CursorCmdState {
    target_x: f32,
    target_y: f32,
    has_target: bool,
    kind: CursorKind,
    click_seq: u64,
    drag_until: Option<Instant>,
    bubble_text: String,
    bubble_until: Option<Instant>,
    last_event_at: Instant,
    hidden_requested: bool,
}

impl Default for CursorCmdState {
    fn default() -> Self {
        Self {
            target_x: 0.0,
            target_y: 0.0,
            has_target: false,
            kind: CursorKind::Pointer,
            click_seq: 0,
            drag_until: None,
            bubble_text: String::new(),
            bubble_until: None,
            last_event_at: Instant::now(),
            hidden_requested: true,
        }
    }
}

fn shared_cmd() -> &'static Mutex<CursorCmdState> {
    static CMD: OnceLock<Mutex<CursorCmdState>> = OnceLock::new();
    CMD.get_or_init(|| Mutex::new(CursorCmdState::default()))
}

fn load_ui_font() -> Option<Font> {
    for path in [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\calibri.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = Font::from_bytes(bytes, FontSettings::default())
        {
            return Some(font);
        }
    }
    None
}

pub fn set_virtual_cursor_enabled(enabled: bool) {
    OVERLAY_ENABLED.store(enabled, Ordering::Release);
    if !enabled {
        cursor_hide();
    }
}

pub fn cursor_move_to(x: i32, y: i32) {
    if !OVERLAY_ENABLED.load(Ordering::Acquire) {
        return;
    }
    {
        let mut g = shared_cmd().lock();
        g.target_x = x as f32;
        g.target_y = y as f32;
        g.has_target = true;
        g.hidden_requested = false;
        g.last_event_at = Instant::now();
    }
    wake_cursor_overlay();
}

pub fn cursor_click_at(x: i32, y: i32) {
    if !OVERLAY_ENABLED.load(Ordering::Acquire) {
        return;
    }
    {
        let mut g = shared_cmd().lock();
        g.target_x = x as f32;
        g.target_y = y as f32;
        g.has_target = true;
        g.kind = CursorKind::Pointer;
        g.click_seq = g.click_seq.wrapping_add(1);
        g.hidden_requested = false;
        g.last_event_at = Instant::now();
    }
    wake_cursor_overlay();
}

pub fn cursor_drag_to(x: i32, y: i32, hold_ms: u64) {
    if !OVERLAY_ENABLED.load(Ordering::Acquire) {
        return;
    }
    {
        let mut g = shared_cmd().lock();
        g.target_x = x as f32;
        g.target_y = y as f32;
        g.has_target = true;
        g.kind = CursorKind::Grab;
        g.drag_until = Some(Instant::now() + Duration::from_millis(hold_ms.clamp(120, 2000)));
        g.hidden_requested = false;
        g.last_event_at = Instant::now();
    }
    wake_cursor_overlay();
}

/// Shows a sleek floating black rounded speech bubble beside the AI cursor (Skydive style).
pub fn cursor_say(text: &str) {
    if !OVERLAY_ENABLED.load(Ordering::Acquire) {
        return;
    }
    let clean: String = text.trim().chars().take(120).collect();
    if clean.is_empty() {
        return;
    }
    {
        let mut g = shared_cmd().lock();
        if !g.has_target {
            g.target_x = 960.0;
            g.target_y = 220.0;
            g.has_target = true;
        }
        g.bubble_text = clean;
        g.bubble_until = Some(Instant::now() + Duration::from_millis(3800));
        g.hidden_requested = false;
        g.last_event_at = Instant::now();
    }
    wake_cursor_overlay();
}

pub fn cursor_hide() {
    {
        let mut g = shared_cmd().lock();
        g.hidden_requested = true;
        g.drag_until = None;
        g.bubble_until = None;
    }
    wake_cursor_overlay();
}

fn wake_cursor_overlay() {
    let raw = OVERLAY_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_CURSOR_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn shutdown_cursor_overlay() {
    OVERLAY_STOP.store(true, Ordering::Release);
    let raw = OVERLAY_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_CURSOR_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn run_cursor_overlay_thread() -> Result<JoinHandle<()>> {
    OVERLAY_STOP.store(false, Ordering::Release);
    let handle = std::thread::Builder::new()
        .name("yourjarvis-cursor".into())
        .spawn(|| {
            let _ = run_cursor_loop();
        })?;
    Ok(handle)
}

struct CursorDib {
    mem_dc: HDC,
    hbmp: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
}

impl CursorDib {
    unsafe fn new(w: i32, h: i32) -> Option<Self> {
        unsafe {
            let mem_dc = CreateCompatibleDC(HDC::default());
            if mem_dc.is_invalid() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(hbmp) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut ptr, None, 0)
            else {
                let _ = DeleteDC(mem_dc);
                return None;
            };
            if ptr.is_null() {
                let _ = DeleteObject(hbmp);
                let _ = DeleteDC(mem_dc);
                return None;
            }
            let old_obj = SelectObject(mem_dc, hbmp);
            Some(Self {
                mem_dc,
                hbmp,
                old_obj,
                bits: ptr as *mut u8,
            })
        }
    }

    unsafe fn present(&self, hwnd: HWND, rgba_premul: &[u8], win_x: i32, win_y: i32) {
        let len = (OVERLAY_W * OVERLAY_H * 4) as usize;
        if rgba_premul.len() < len {
            return;
        }
        unsafe {
            let dst = std::slice::from_raw_parts_mut(self.bits, len);
            for (d, s) in dst.chunks_exact_mut(4).zip(rgba_premul.chunks_exact(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
            let pt_dst = POINT { x: win_x, y: win_y };
            let sz = SIZE {
                cx: OVERLAY_W,
                cy: OVERLAY_H,
            };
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

impl Drop for CursorDib {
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

struct CursorRuntime {
    spring_x: Spring1D,
    spring_y: Spring1D,
    spring_scale: Spring1D,
    smooth_vx: f32,
    smooth_vy: f32,
    initialized: bool,
    visible: bool,
    timer_on: bool,
    last_tick: Instant,
    last_click_seq: u64,
    ripple_started: Option<Instant>,
    fade: f32,
    font: Option<Font>,
    frame: Pixmap,
    dib: CursorDib,
}

/// Draws a razor-sharp ~22 px anti-aliased rounded Skydive dart cursor (pure cubic-bezier vector!).
/// Origin `(0, 0)` is the exact tip hotspot.
fn draw_smooth_dart(frame: &mut Pixmap, xform: Transform, alpha: f32) {
    // Soft subtle drop shadow for depth on bright backgrounds
    let build_path = || {
        let mut pb = PathBuilder::new();
        pb.move_to(0.0, 2.2);
        pb.cubic_to(-0.2, 0.4, 0.8, -0.3, 2.6, 0.4);
        pb.line_to(18.2, 6.8);
        pb.cubic_to(20.6, 7.8, 20.6, 10.7, 18.2, 11.4);
        pb.line_to(12.2, 13.1);
        pb.cubic_to(11.3, 13.4, 10.6, 14.1, 10.3, 15.0);
        pb.line_to(8.6, 20.6);
        pb.cubic_to(7.9, 22.9, 4.9, 22.8, 4.1, 20.4);
        pb.close();
        pb.finish()
    };

    let Some(path) = build_path() else {
        return;
    };

    let shadow_xf = Transform::from_translate(0.0, 1.4).pre_concat(xform);
    let mut shadow = Paint::default();
    shadow.set_color(Color::from_rgba8(0, 0, 0, (70.0 * alpha).round() as u8));
    shadow.anti_alias = true;
    frame.fill_path(&path, &shadow, FillRule::Winding, shadow_xf, None);

    let mut fill = Paint::default();
    fill.set_color(Color::from_rgba8(16, 18, 24, (250.0 * alpha).round() as u8));
    fill.anti_alias = true;
    frame.fill_path(&path, &fill, FillRule::Winding, xform, None);

    let mut stroke_paint = Paint::default();
    stroke_paint.set_color(Color::from_rgba8(255, 255, 255, (255.0 * alpha).round() as u8));
    stroke_paint.anti_alias = true;
    let stroke = Stroke {
        width: 1.75,
        line_join: LineJoin::Round,
        line_cap: LineCap::Round,
        ..Default::default()
    };
    frame.stroke_path(&path, &stroke_paint, &stroke, xform, None);
}

/// Draws a matching sleek ~22 px matte-black rounded Grab Hand vector with crisp white outline.
fn draw_grab_hand(frame: &mut Pixmap, xform: Transform, alpha: f32) {
    let mut pb = PathBuilder::new();
    pb.move_to(5.0, 12.5);
    pb.cubic_to(3.8, 10.6, 4.8, 7.6, 7.2, 7.6);
    pb.cubic_to(7.8, 5.2, 10.6, 5.0, 11.4, 7.0);
    pb.cubic_to(12.4, 4.6, 15.6, 5.0, 15.9, 7.4);
    pb.cubic_to(17.4, 5.6, 20.0, 6.8, 19.6, 9.6);
    pb.cubic_to(20.6, 12.0, 19.9, 16.8, 17.2, 18.8);
    pb.cubic_to(14.5, 20.8, 9.8, 20.5, 7.4, 18.1);
    pb.cubic_to(5.6, 16.4, 5.8, 14.0, 5.0, 12.5);
    pb.close();

    let Some(path) = pb.finish() else {
        return;
    };

    let mut fill = Paint::default();
    fill.set_color(Color::from_rgba8(18, 20, 27, (250.0 * alpha).round() as u8));
    fill.anti_alias = true;
    frame.fill_path(&path, &fill, FillRule::Winding, xform, None);

    let mut stroke_paint = Paint::default();
    stroke_paint.set_color(Color::from_rgba8(255, 255, 255, (255.0 * alpha).round() as u8));
    stroke_paint.anti_alias = true;
    let stroke = Stroke {
        width: 1.7,
        line_join: LineJoin::Round,
        line_cap: LineCap::Round,
        ..Default::default()
    };
    frame.stroke_path(&path, &stroke_paint, &stroke, xform, None);
}

fn fill_rounded_rect(frame: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
    let r = r.min(w * 0.5).min(h * 0.5);
    let k = 0.5522848 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut p = Paint::default();
        p.set_color(color);
        p.anti_alias = true;
        frame.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
}

fn draw_text_line(frame: &mut Pixmap, font: &Font, text: &str, px_size: f32, x: f32, y_top: f32, alpha: f32) {
    let mut pen_x = x;
    let w = frame.width() as i32;
    let h = frame.height() as i32;
    let data = frame.data_mut();
    for ch in text.chars() {
        let (metrics, bitmap) = font.rasterize(ch, px_size);
        let gx0 = (pen_x + metrics.xmin as f32).round() as i32;
        let gy0 = (y_top + (px_size * 0.85) - metrics.height as f32 - metrics.ymin as f32).round() as i32;
        for by in 0..metrics.height {
            let py = gy0 + by as i32;
            if py < 0 || py >= h {
                continue;
            }
            for bx in 0..metrics.width {
                let px = gx0 + bx as i32;
                if px < 0 || px >= w {
                    continue;
                }
                let cov = (bitmap[by * metrics.width + bx] as f32 / 255.0) * alpha;
                if cov <= 0.01 {
                    continue;
                }
                let idx = ((py * w + px) * 4) as usize;
                let inv = 1.0 - cov;
                data[idx] = (248.0 * cov + data[idx] as f32 * inv).round().min(255.0) as u8;
                data[idx + 1] = (250.0 * cov + data[idx + 1] as f32 * inv).round().min(255.0) as u8;
                data[idx + 2] = (255.0 * cov + data[idx + 2] as f32 * inv).round().min(255.0) as u8;
                data[idx + 3] = (255.0 * cov + data[idx + 3] as f32 * inv).round().min(255.0) as u8;
            }
        }
        pen_x += metrics.advance_width;
    }
}

fn wrap_bubble_lines(font: &Font, text: &str, px_size: f32, max_w: f32) -> Vec<String> {
    let measure = |s: &str| -> f32 {
        s.chars().map(|c| font.metrics(c, px_size).advance_width).sum()
    };
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let candidate = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if measure(&candidate) <= max_w || cur.is_empty() {
            cur = candidate;
        } else {
            lines.push(cur);
            cur = word.to_string();
            if lines.len() >= 3 {
                break;
            }
        }
    }
    if !cur.is_empty() && lines.len() < 3 {
        lines.push(cur);
    }
    lines
}

fn draw_speech_bubble(frame: &mut Pixmap, font: &Font, text: &str, alpha: f32) {
    let px_size = 15.5;
    let lines = wrap_bubble_lines(font, text, px_size, 304.0);
    if lines.is_empty() {
        return;
    }
    let line_w = |s: &str| -> f32 {
        s.chars().map(|c| font.metrics(c, px_size).advance_width).sum()
    };
    let text_w = lines.iter().map(|l| line_w(l)).fold(0.0f32, f32::max);
    let pad_x = 14.0;
    let pad_y = 10.0;
    let dot_space = 16.0;
    let line_h = 20.5;
    let bw = (text_w + pad_x * 2.0 + dot_space).min(342.0);
    let bh = (lines.len() as f32) * line_h + pad_y * 2.0;
    let bx = TIP_X + 20.0;
    let by = TIP_Y + 12.0;

    // Sleek pure-black floating pill (Skydive style)
    fill_rounded_rect(
        frame,
        bx,
        by,
        bw,
        bh,
        12.0,
        Color::from_rgba8(10, 11, 15, (238.0 * alpha).round() as u8),
    );
    // Subtle crisp white dot at end of text row
    let mut pb = PathBuilder::new();
    pb.push_circle(bx + bw - 12.0, by + bh * 0.5, 4.0);
    if let Some(dot) = pb.finish() {
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(245, 247, 255, (245.0 * alpha).round() as u8));
        p.anti_alias = true;
        frame.fill_path(&dot, &p, FillRule::Winding, Transform::identity(), None);
    }

    for (i, line) in lines.iter().enumerate() {
        draw_text_line(
            frame,
            font,
            line,
            px_size,
            bx + pad_x,
            by + pad_y + (i as f32) * line_h,
            alpha,
        );
    }
}

thread_local! {
    static CURSOR_RT: std::cell::RefCell<Option<CursorRuntime>> = const { std::cell::RefCell::new(None) };
}

fn run_cursor_loop() -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        let class_name = w!("YourJarvisCursorOverlayClass");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(cursor_wnd_proc),
            hInstance: hinst,
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let ex_style = WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(
            ex_style,
            class_name,
            w!("YourJarvis Cursor"),
            WS_POPUP,
            0,
            0,
            OVERLAY_W,
            OVERLAY_H,
            HWND::default(),
            None,
            hinst,
            None,
        )?;
        if hwnd.0.is_null() {
            return Ok(());
        }
        crate::register_overlay_hwnd(hwnd.0 as isize);

        let Some(dib) = CursorDib::new(OVERLAY_W, OVERLAY_H) else {
            let _ = DestroyWindow(hwnd);
            return Ok(());
        };
        let Some(frame) = Pixmap::new(OVERLAY_W as u32, OVERLAY_H as u32) else {
            let _ = DestroyWindow(hwnd);
            return Ok(());
        };

        CURSOR_RT.with(|c| {
            *c.borrow_mut() = Some(CursorRuntime {
                spring_x: Spring1D::new(0.0, 28.0),
                spring_y: Spring1D::new(0.0, 28.0),
                spring_scale: Spring1D::new(1.0, 34.0),
                smooth_vx: 0.0,
                smooth_vy: 0.0,
                initialized: false,
                visible: false,
                timer_on: false,
                last_tick: Instant::now(),
                last_click_seq: 0,
                ripple_started: None,
                fade: 0.0,
                font: load_ui_font(),
                frame,
                dib,
            });
        });

        OVERLAY_HWND.store(hwnd.0 as isize, Ordering::Release);
        if OVERLAY_STOP.load(Ordering::Acquire) {
            let _ = PostMessageW(hwnd, WM_CURSOR_QUIT, WPARAM(0), LPARAM(0));
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        OVERLAY_HWND.store(0, Ordering::Release);
        let _ = KillTimer(hwnd, TIMER_CURSOR);
        CURSOR_RT.with(|c| *c.borrow_mut() = None);
    }
    Ok(())
}

unsafe fn tick_cursor(hwnd: HWND) {
    let (tx, ty, has_target, raw_kind, click_seq, drag_until, bubble_text, bubble_until, last_ev, hidden_req) = {
        let g = shared_cmd().lock();
        (
            g.target_x,
            g.target_y,
            g.has_target,
            g.kind,
            g.click_seq,
            g.drag_until,
            g.bubble_text.clone(),
            g.bubble_until,
            g.last_event_at,
            g.hidden_requested,
        )
    };
    let now = Instant::now();
    let kind = if drag_until.is_some_and(|d| now < d) {
        raw_kind
    } else {
        CursorKind::Pointer
    };
    let show_bubble = !bubble_text.is_empty() && bubble_until.is_some_and(|b| now < b);
    let should_show = has_target
        && !hidden_req
        && (show_bubble || now.duration_since(last_ev) < Duration::from_millis(1600));

    CURSOR_RT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(rt) = borrow.as_mut() else {
            return;
        };

        let dt = now
            .duration_since(rt.last_tick)
            .as_secs_f32()
            .clamp(0.001, 0.032);
        rt.last_tick = now;

        if !rt.initialized && has_target {
            rt.spring_x = Spring1D::new(tx, 28.0);
            rt.spring_y = Spring1D::new(ty, 28.0);
            rt.initialized = true;
        }

        let prev_x = rt.spring_x.value;
        let prev_y = rt.spring_y.value;
        rt.spring_x.set_target(tx);
        rt.spring_y.set_target(ty);
        let _ = rt.spring_x.step(dt);
        let _ = rt.spring_y.step(dt);
        let cx = rt.spring_x.value;
        let cy = rt.spring_y.value;

        let raw_vx = (cx - prev_x) / dt;
        let raw_vy = (cy - prev_y) / dt;
        rt.smooth_vx += (raw_vx - rt.smooth_vx) * (1.0 - (-dt * 20.0).exp());
        rt.smooth_vy += (raw_vy - rt.smooth_vy) * (1.0 - (-dt * 20.0).exp());

        if click_seq != rt.last_click_seq {
            rt.last_click_seq = click_seq;
            rt.spring_scale.value = 0.78;
            rt.spring_scale.velocity = 4.2;
            rt.spring_scale.set_target(1.0);
            rt.ripple_started = Some(now);
        }
        let _ = rt.spring_scale.step(dt);
        let scale = rt.spring_scale.value.clamp(0.72, 1.18);

        let fade_target = if should_show { 1.0 } else { 0.0 };
        let fade_rate = if should_show { 18.0 } else { 8.5 };
        rt.fade += (fade_target - rt.fade) * (1.0 - (-dt * fade_rate).exp());

        if rt.fade < 0.02 && !should_show {
            if rt.visible {
                unsafe { let _ = ShowWindow(hwnd, SW_HIDE); }
                rt.visible = false;
            }
            if rt.timer_on {
                unsafe { let _ = KillTimer(hwnd, TIMER_CURSOR); }
                rt.timer_on = false;
            }
            return;
        }

        rt.frame.fill(Color::TRANSPARENT);

        // 1. Expanding soft ripple ring on click
        if let Some(t0) = rt.ripple_started {
            let age = now.duration_since(t0).as_secs_f32();
            if age < 0.34 {
                let p = age / 0.34;
                let eased = 1.0 - (1.0 - p).powi(3);
                let radius = 3.0 + eased * 24.0;
                let alpha = (1.0 - p).powf(1.4) * 0.72 * rt.fade;
                let mut pb = PathBuilder::new();
                pb.push_circle(TIP_X, TIP_Y, radius);
                if let Some(circle) = pb.finish() {
                    let mut rp = Paint::default();
                    rp.set_color(Color::from_rgba8(130, 170, 255, (alpha * 255.0).round() as u8));
                    rp.anti_alias = true;
                    let stroke = Stroke {
                        width: 1.8 * (1.0 - p * 0.4),
                        ..Default::default()
                    };
                    rt.frame.stroke_path(&circle, &rp, &stroke, Transform::identity(), None);
                }
            } else {
                rt.ripple_started = None;
            }
        }

        // 2. Smooth pure-vector Skydive cursor with elastic velocity tilt & squash-stretch
        let speed = rt.smooth_vx.hypot(rt.smooth_vy);
        let stretch = (speed / 2400.0).min(0.18);
        let tilt_deg = (rt.smooth_vx / 1400.0).clamp(-1.0, 1.0) * 14.0;
        let sx = scale * (1.0 - stretch * 0.45);
        let sy = scale * (1.0 + stretch * 0.85);

        if kind == CursorKind::Grab {
            let xform = Transform::from_translate(-12.0, -10.0)
                .post_scale(sx, sy)
                .post_rotate(tilt_deg)
                .post_translate(TIP_X, TIP_Y);
            draw_grab_hand(&mut rt.frame, xform, rt.fade);
        } else {
            let xform = Transform::from_scale(sx, sy)
                .post_rotate(tilt_deg)
                .post_translate(TIP_X, TIP_Y);
            draw_smooth_dart(&mut rt.frame, xform, rt.fade);
        }

        // 3. Sleek floating black speech bubble (Skydive style)
        if show_bubble && let Some(ref font) = rt.font {
            draw_speech_bubble(&mut rt.frame, font, &bubble_text, rt.fade);
        }

        let win_x = (cx - TIP_X).round() as i32;
        let win_y = (cy - TIP_Y).round() as i32;
        unsafe {
            if !rt.visible {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                rt.visible = true;
            }
            rt.dib.present(hwnd, rt.frame.data(), win_x, win_y);
        }
    });
}

unsafe extern "system" fn cursor_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CURSOR_WAKE => {
            CURSOR_RT.with(|cell| {
                if let Some(rt) = cell.borrow_mut().as_mut()
                    && !rt.timer_on
                {
                    rt.last_tick = Instant::now();
                    unsafe {
                        let _ = SetTimer(hwnd, TIMER_CURSOR, TICK_MS, None);
                    }
                    rt.timer_on = true;
                }
            });
            unsafe { tick_cursor(hwnd) };
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CURSOR => {
            unsafe { tick_cursor(hwnd) };
            LRESULT(0)
        }
        WM_CURSOR_QUIT => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
