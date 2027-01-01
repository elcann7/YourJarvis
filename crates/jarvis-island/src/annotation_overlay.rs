//! Full-screen click-through dynamic annotation overlay (`annotate_screen`):
//! - Draws anti-aliased `tiny-skia` circles, boxes, arrows, underlines, and dynamic
//!   resizable/recolorable `fontdue` text anywhere on screen (zero generic card boilerplate!)
//! - Live updates by `id` (e.g. "make the text bigger and red") without flicker
//! - **0% CPU when empty**: hides window (`SW_HIDE`) and stops timer when no annotations remain
//! - `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`
//!   + `WDA_EXCLUDEFROMCAPTURE` so it never blocks clicks, steals focus, or pollutes screenshots.

use anyhow::Result;
use fontdue::{Font, FontSettings};
use jarvis_core::{InkMotion, ScreenAnnotation, eval_expr};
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
    GetMessageW, GetSystemMetrics, HWND_TOPMOST, KillTimer, MSG, PostMessageW, RegisterClassW,
    SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetTimer, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA,
    UpdateLayeredWindow, WM_APP, WM_DESTROY, WM_TIMER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

const TIMER_ANNOT: usize = 12;
const WM_ANNOT_WAKE: u32 = WM_APP + 31;
const WM_ANNOT_QUIT: u32 = WM_APP + 32;

static ANNOT_HWND: AtomicIsize = AtomicIsize::new(0);
static ANNOT_STOP: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone)]
struct LiveAnnotation {
    ann: ScreenAnnotation,
    started_at: Instant,
    expires_at: Instant,
}

fn shared_annotations() -> &'static Mutex<Vec<LiveAnnotation>> {
    static LIST: OnceLock<Mutex<Vec<LiveAnnotation>>> = OnceLock::new();
    LIST.get_or_init(|| Mutex::new(Vec::new()))
}

/// Pushes or updates a live on-screen annotation (if `id` matches an existing one, updates it
/// in-place so live resize/recolor works seamlessly!).
pub fn push_screen_annotation(ann: ScreenAnnotation, clear_previous: bool) {
    let dur = Duration::from_millis(if ann.duration_ms == 0 {
        12_000
    } else {
        ann.duration_ms.clamp(1_500, 120_000)
    });
    let now = Instant::now();
    let live = LiveAnnotation {
        ann,
        started_at: now,
        expires_at: now + dur,
    };
    {
        let mut g = shared_annotations().lock();
        if clear_previous {
            g.clear();
        }
        if !live.ann.id.is_empty()
            && let Some(slot) = g.iter_mut().find(|a| a.ann.id == live.ann.id)
        {
            *slot = live;
        } else {
            g.push(live);
            if g.len() > 24 {
                let excess = g.len() - 24;
                g.drain(..excess);
            }
        }
    }
    wake_annotation_overlay();
}

/// Clears all active on-screen annotations immediately.
pub fn clear_screen_annotations() {
    shared_annotations().lock().clear();
    wake_annotation_overlay();
}

fn wake_annotation_overlay() {
    let raw = ANNOT_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_ANNOT_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn shutdown_annotation_overlay() {
    ANNOT_STOP.store(true, Ordering::Release);
    let raw = ANNOT_HWND.load(Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_ANNOT_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn run_annotation_overlay_thread() -> Result<JoinHandle<()>> {
    ANNOT_STOP.store(false, Ordering::Release);
    let handle = std::thread::Builder::new()
        .name("yourjarvis-annotations".into())
        .spawn(|| {
            let _ = run_annot_loop();
        })?;
    Ok(handle)
}

/// Selects the chalk/annotation font family for `text`:
/// - Returns `"Segoe UI"` if `text` contains any non-ASCII character (such as Azerbaijani
///   `ə`, `Ə`, `ğ`, `Ğ`, `ş`, `Ş`, `ç`, `Ç`, `ö`, `Ö`, `ü`, `Ü`, `ı`, `İ`), because
///   `Segoe Print` on Windows lacks full Extended-Latin glyph coverage and renders tofu boxes.
/// - Returns `"Segoe Print"` for pure ASCII chalkboard drawings and formulas.
pub fn select_chalk_font_family(text: &str) -> &'static str {
    if text.chars().any(|c| !c.is_ascii()) {
        "Segoe UI"
    } else {
        "Segoe Print"
    }
}

/// Null-terminated UTF-16 wide-string equivalent of [`select_chalk_font_family`] for Win32 APIs.
pub fn select_chalk_font_family_wide(text: &str) -> Vec<u16> {
    select_chalk_font_family(text)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

fn pick_chalk_font<'a>(
    text: &str,
    chalk_font: Option<&'a Font>,
    ui_font: Option<&'a Font>,
) -> Option<&'a Font> {
    if select_chalk_font_family(text) == "Segoe UI" {
        ui_font.or(chalk_font)
    } else {
        chalk_font.or(ui_font)
    }
}

fn load_annot_font() -> Option<Font> {
    for path in [
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = Font::from_bytes(bytes, FontSettings::default())
        {
            return Some(font);
        }
    }
    None
}

fn load_chalk_font() -> Option<Font> {
    for path in [
        r"C:\Windows\Fonts\segoeprb.ttf",
        r"C:\Windows\Fonts\segoepr.ttf",
        r"C:\Windows\Fonts\comicbd.ttf",
        r"C:\Windows\Fonts\segoeuib.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = Font::from_bytes(bytes, FontSettings::default())
        {
            return Some(font);
        }
    }
    None
}

fn parse_color_rgba(raw: &str) -> [u8; 4] {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6
            && let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            )
        {
            return [r, g, b, 240];
        }
        if hex.len() == 3
            && let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..1], 16),
                u8::from_str_radix(&hex[1..2], 16),
                u8::from_str_radix(&hex[2..3], 16),
            )
        {
            return [r * 17, g * 17, b * 17, 240];
        }
    }
    match s.as_str() {
        "red" | "qirmizi" | "qırmızı" => [244, 63, 94, 245],
        "green" | "yasil" | "yaşıl" | "emerald" => [52, 211, 153, 245],
        "yellow" | "sari" | "sarı" | "amber" | "gold" => [250, 204, 21, 245],
        "blue" | "mavi" | "goy" | "göy" => [96, 165, 250, 245],
        "cyan" | "sky" => [56, 189, 248, 245],
        "orange" | "narinci" | "narıncı" => [251, 146, 60, 245],
        "purple" | "violet" | "benovseyi" => [192, 132, 252, 245],
        "black" | "qara" => [14, 15, 20, 242],
        "dark" | "tund" | "tünd" | "charcoal" | "slate" | "night" => [20, 22, 28, 238],
        "gray" | "grey" | "boz" | "zinc" => [48, 52, 62, 238],
        "white" | "ag" | "ağ" | "light" | "frost" => [248, 250, 252, 244],
        _ => [20, 22, 28, 238],
    }
}

fn parse_fg_color_rgba(raw: &str) -> [u8; 4] {
    if raw.trim().is_empty() {
        return [248, 250, 252, 250];
    }
    parse_color_rgba(raw)
}

struct AnnotDib {
    w: i32,
    h: i32,
    mem_dc: HDC,
    hbmp: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
}

impl AnnotDib {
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
                w,
                h,
                mem_dc,
                hbmp,
                old_obj,
                bits: ptr as *mut u8,
            })
        }
    }

    unsafe fn present(&self, hwnd: HWND, rgba_premul: &[u8]) {
        let len = (self.w * self.h * 4) as usize;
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
            let pt_dst = POINT { x: 0, y: 0 };
            let sz = SIZE {
                cx: self.w,
                cy: self.h,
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

impl Drop for AnnotDib {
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

struct AnnotRuntime {
    visible: bool,
    timer_ms: u32,
    font: Option<Font>,
    chalk_font: Option<Font>,
    frame: Pixmap,
    dib: AnnotDib,
}

thread_local! {
    static ANNOT_RT: std::cell::RefCell<Option<AnnotRuntime>> = const { std::cell::RefCell::new(None) };
}

static UNICODE_FALLBACK_FONT: OnceLock<Option<Font>> = OnceLock::new();

fn fallback_unicode_font() -> Option<&'static Font> {
    UNICODE_FALLBACK_FONT
        .get_or_init(|| {
            for path in [
                r"C:\Windows\Fonts\segoeuib.ttf",
                r"C:\Windows\Fonts\segoeui.ttf",
                r"C:\Windows\Fonts\arial.ttf",
            ] {
                if let Ok(bytes) = std::fs::read(path)
                    && let Ok(font) = Font::from_bytes(bytes, FontSettings::default())
                {
                    return Some(font);
                }
            }
            None
        })
        .as_ref()
}

#[inline]
fn glyph_font<'a>(primary: &'a Font, ch: char) -> &'a Font {
    if primary.lookup_glyph_index(ch) != 0 {
        primary
    } else if let Some(fb) = fallback_unicode_font()
        && fb.lookup_glyph_index(ch) != 0
    {
        fb
    } else {
        primary
    }
}

fn draw_colored_text(
    frame: &mut Pixmap,
    font: &Font,
    text: &str,
    px_size: f32,
    x: f32,
    y_top: f32,
    rgba: [u8; 4],
    with_outline: bool,
) {
    let w = frame.width() as i32;
    let h = frame.height() as i32;
    let data = frame.data_mut();
    let alpha_scale = rgba[3] as f32 / 255.0;

    // Pass 1: subtle shadow outline ONLY for bare floating text (zero ugly outline inside cards!).
    if with_outline {
        for (ox, oy) in [(-1, 0), (1, 0), (0, -1), (0, 1), (0, 2)] {
            let mut pen_x = x + ox as f32;
            for ch in text.chars() {
                let f = glyph_font(font, ch);
                let (metrics, bitmap) = f.rasterize(ch, px_size);
                let gx0 = (pen_x + metrics.xmin as f32).round() as i32;
                let gy0 = (y_top + oy as f32 + (px_size * 0.85) - metrics.height as f32
                    - metrics.ymin as f32)
                    .round() as i32;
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
                        let cov =
                            (bitmap[by * metrics.width + bx] as f32 / 255.0) * 0.55 * alpha_scale;
                        if cov <= 0.01 {
                            continue;
                        }
                        let idx = ((py * w + px) * 4) as usize;
                        let inv = 1.0 - cov;
                        data[idx] = (8.0 * cov + data[idx] as f32 * inv).round().min(255.0) as u8;
                        data[idx + 1] =
                            (10.0 * cov + data[idx + 1] as f32 * inv).round().min(255.0) as u8;
                        data[idx + 2] =
                            (14.0 * cov + data[idx + 2] as f32 * inv).round().min(255.0) as u8;
                        data[idx + 3] =
                            (255.0 * cov + data[idx + 3] as f32 * inv).round().min(255.0) as u8;
                    }
                }
                pen_x += metrics.advance_width;
            }
        }
    }

    // Pass 2: crisp anti-aliased glyph (premultiplied-safe alpha blend)
    let mut pen_x = x;
    for ch in text.chars() {
        let f = glyph_font(font, ch);
        let (metrics, bitmap) = f.rasterize(ch, px_size);
        let gx0 = (pen_x + metrics.xmin as f32).round() as i32;
        let gy0 = (y_top + (px_size * 0.85) - metrics.height as f32 - metrics.ymin as f32).round()
            as i32;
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
                let cov = (bitmap[by * metrics.width + bx] as f32 / 255.0) * alpha_scale;
                if cov <= 0.01 {
                    continue;
                }
                let idx = ((py * w + px) * 4) as usize;
                let inv = 1.0 - cov;
                data[idx] =
                    (rgba[0] as f32 * cov + data[idx] as f32 * inv).round().min(255.0) as u8;
                data[idx + 1] =
                    (rgba[1] as f32 * cov + data[idx + 1] as f32 * inv).round().min(255.0) as u8;
                data[idx + 2] =
                    (rgba[2] as f32 * cov + data[idx + 2] as f32 * inv).round().min(255.0) as u8;
                data[idx + 3] =
                    (255.0 * cov + data[idx + 3] as f32 * inv).round().min(255.0) as u8;
            }
        }
        pen_x += metrics.advance_width;
    }
}

fn stroke_rounded_rect_rgba(
    frame: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    rgba: [u8; 4],
    width: f32,
) {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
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
        p.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
        p.anti_alias = true;
        let st = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        frame.stroke_path(&path, &p, &st, Transform::identity(), None);
    }
}

fn fill_rounded_rect_rgba(
    frame: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    rgba: [u8; 4],
) {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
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
        p.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
        p.anti_alias = true;
        frame.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
}

fn measure_text_width(font: &Font, text: &str, px_size: f32) -> f32 {
    text.chars()
        .map(|c| glyph_font(font, c).metrics(c, px_size).advance_width)
        .sum()
}

/// Word-wraps text cleanly to fit inside `max_w` pixels (up to `max_lines`), preserving explicit `\n`.
fn wrap_text_to_width(
    font: &Font,
    text: &str,
    px_size: f32,
    max_w: f32,
    max_lines: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut current = String::new();
        for word in trimmed.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if measure_text_width(font, &candidate, px_size) <= max_w || current.is_empty() {
                current = candidate;
            } else {
                out.push(current);
                if out.len() >= max_lines {
                    return out;
                }
                current = word.to_string();
            }
        }
        if !current.is_empty() {
            out.push(current);
            if out.len() >= max_lines {
                return out;
            }
        }
    }
    out
}

fn render_hand_drawn_segment(
    pb: &mut PathBuilder,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    bow: f32,
) {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len = dx.hypot(dy).max(1.0);
    let nx = -dy / len;
    let ny = dx / len;
    let mx = (x1 + x2) * 0.5 + nx * bow;
    let my = (y1 + y2) * 0.5 + ny * bow;
    pb.move_to(x1, y1);
    pb.quad_to(mx, my, x2, y2);
}

fn render_ink_motion(
    frame: &mut Pixmap,
    chalk_font: Option<&Font>,
    ui_font: Option<&Font>,
    ann: &ScreenAnnotation,
    motion: &InkMotion,
    elapsed_s: f64,
) {
    let frame_w = frame.width() as f32;
    let frame_h = frame.height() as f32;
    let title_h = if motion.title.trim().is_empty() { 18.0 } else { 42.0 };
    let pad = 16.0;
    let card_w = (motion.width + pad * 2.0).min(frame_w - 40.0);
    let card_h = (motion.height + title_h + pad).min(frame_h - 40.0);
    let x0 = (ann.x as f32 - card_w * 0.5).clamp(20.0, (frame_w - card_w - 20.0).max(20.0));
    let y0 = (ann.y as f32 - card_h * 0.5).clamp(20.0, (frame_h - card_h - 20.0).max(20.0));

    // Sleek dark chalkboard sheet with soft elevation shadow.
    fill_rounded_rect_rgba(frame, x0, y0 + 8.0, card_w, card_h, 20.0, [0, 0, 0, 96]);
    fill_rounded_rect_rgba(frame, x0, y0, card_w, card_h, 20.0, [18, 20, 26, 242]);
    stroke_rounded_rect_rgba(frame, x0, y0, card_w, card_h, 20.0, [255, 255, 255, 34], 1.25);

    if !motion.title.trim().is_empty()
        && let Some(f) = pick_chalk_font(&motion.title, chalk_font, ui_font)
    {
        let tw = measure_text_width(f, &motion.title, 20.0);
        draw_colored_text(
            frame,
            f,
            &motion.title,
            20.0,
            x0 + (card_w - tw) * 0.5,
            y0 + 12.0,
            [248, 250, 252, 245],
            false,
        );
    }

    let ox = x0 + pad;
    let oy = y0 + title_h;
    let t = elapsed_s.rem_euclid(motion.seconds.max(0.5));
    let base_env = motion.eval_values(t);

    for part in &motion.parts {
        let count = if part.times == 0 { 1 } else { part.times.min(24) };
        let rgba = if part.color.trim().is_empty() {
            [241, 245, 249, 242]
        } else {
            parse_color_rgba(&part.color)
        };
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
        paint.anti_alias = true;
        let stroke = Stroke {
            width: 2.8,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };

        for idx in 0..count {
            let mut env = base_env.clone();
            env.insert("i".into(), idx as f64);

            if !part.show.trim().is_empty() {
                let vis = eval_expr(&part.show, &env).unwrap_or(0.0);
                if vis == 0.0 {
                    continue;
                }
            }

            let kind = part.kind.trim().to_ascii_lowercase();
            match kind.as_str() {
                "circle" | "oval" => {
                    let Some(cx) = eval_expr(&part.x, &env) else { continue };
                    let Some(cy) = eval_expr(&part.y, &env) else { continue };
                    let d = eval_expr(&part.width, &env).unwrap_or(24.0).abs().clamp(2.0, 480.0);
                    let h = eval_expr(&part.height, &env).unwrap_or(d).abs().clamp(2.0, 480.0);
                    let rx = (d * 0.5) as f32;
                    let ry = (h * 0.5) as f32;
                    let px = ox + cx as f32;
                    let py = oy + cy as f32;
                    let mut pb = PathBuilder::new();
                    if (rx - ry).abs() < 0.5 {
                        pb.push_circle(px, py, rx);
                    } else if let Some(rect) = tiny_skia::Rect::from_xywh(px - rx, py - ry, rx * 2.0, ry * 2.0) {
                        pb.push_oval(rect);
                    }
                    if let Some(p) = pb.finish() {
                        if part.fill {
                            frame.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
                        } else {
                            frame.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
                        }
                    }
                }
                "box" | "rect" => {
                    let Some(x) = eval_expr(&part.x, &env) else { continue };
                    let Some(y) = eval_expr(&part.y, &env) else { continue };
                    let w = eval_expr(&part.width, &env).unwrap_or(60.0).abs().clamp(2.0, 700.0) as f32;
                    let h = eval_expr(&part.height, &env).unwrap_or(40.0).abs().clamp(2.0, 600.0) as f32;
                    if part.fill {
                        fill_rounded_rect_rgba(frame, ox + x as f32, oy + y as f32, w, h, 8.0, rgba);
                    } else {
                        stroke_rounded_rect_rgba(frame, ox + x as f32, oy + y as f32, w, h, 8.0, rgba, 2.6);
                    }
                }
                "line" | "arrow" => {
                    let Some(x1) = eval_expr(&part.x, &env) else { continue };
                    let Some(y1) = eval_expr(&part.y, &env) else { continue };
                    let Some(x2) = eval_expr(&part.end_x, &env) else { continue };
                    let Some(y2) = eval_expr(&part.end_y, &env) else { continue };
                    let (sx1, sy1, sx2, sy2) = (ox + x1 as f32, oy + y1 as f32, ox + x2 as f32, oy + y2 as f32);
                    let mut pb = PathBuilder::new();
                    pb.move_to(sx1, sy1);
                    pb.line_to(sx2, sy2);
                    if kind == "arrow" {
                        let ang = (sy2 - sy1).atan2(sx2 - sx1);
                        let head = 12.0;
                        let a1 = ang + std::f32::consts::FRAC_PI_6 * 5.0;
                        let a2 = ang - std::f32::consts::FRAC_PI_6 * 5.0;
                        pb.move_to(sx2, sy2);
                        pb.line_to(sx2 + head * a1.cos(), sy2 + head * a1.sin());
                        pb.move_to(sx2, sy2);
                        pb.line_to(sx2 + head * a2.cos(), sy2 + head * a2.sin());
                    }
                    if let Some(p) = pb.finish() {
                        frame.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
                    }
                }
                "curve" => {
                    let mut pb = PathBuilder::new();
                    let steps = 28;
                    let mut started = false;
                    for s in 0..=steps {
                        env.insert("u".into(), s as f64 / steps as f64);
                        if let (Some(cx), Some(cy)) = (eval_expr(&part.x, &env), eval_expr(&part.y, &env)) {
                            let px = ox + cx as f32;
                            let py = oy + cy as f32;
                            if !started {
                                pb.move_to(px, py);
                                started = true;
                            } else {
                                pb.line_to(px, py);
                            }
                        }
                    }
                    if part.fill && started {
                        pb.close();
                    }
                    if let Some(p) = pb.finish() {
                        if part.fill {
                            frame.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
                        } else {
                            frame.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
                        }
                    }
                }
                "label" | "text" => {
                    let Some(cx) = eval_expr(&part.x, &env) else { continue };
                    let Some(cy) = eval_expr(&part.y, &env) else { continue };
                    let txt = InkMotion::format_label(&part.label, &env);
                    if !txt.trim().is_empty()
                        && let Some(f) = pick_chalk_font(&txt, chalk_font, ui_font)
                    {
                        let sz = 17.0;
                        let tw = measure_text_width(f, &txt, sz);
                        draw_colored_text(
                            frame,
                            f,
                            &txt,
                            sz,
                            ox + cx as f32 - tw * 0.5,
                            oy + cy as f32 - sz * 0.5,
                            rgba,
                            false,
                        );
                    }
                }
                _ => {}
            }
        }
    }
}

fn render_annotation(
    frame: &mut Pixmap,
    font: Option<&Font>,
    chalk_font: Option<&Font>,
    ann: &ScreenAnnotation,
    elapsed_s: f64,
) {
    if let Some(ref motion) = ann.motion {
        render_ink_motion(frame, chalk_font, font, ann, motion, elapsed_s);
        return;
    }
    let rgba = parse_fg_color_rgba(&ann.color);
    let mut stroke_paint = Paint::default();
    stroke_paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
    stroke_paint.anti_alias = true;

    let mut shadow_paint = Paint::default();
    shadow_paint.set_color(Color::from_rgba8(8, 10, 14, 150));
    shadow_paint.anti_alias = true;

    let stroke = Stroke {
        width: 3.5,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    let shadow_stroke = Stroke {
        width: 6.0,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };

    let kind = ann.kind.trim().to_ascii_lowercase();
    let is_center = !ann.anchor.eq_ignore_ascii_case("topleft")
        && !ann.anchor.eq_ignore_ascii_case("top_left");

    match kind.as_str() {
        "circle" => {
            let r = (ann.w.max(ann.h) as f32 * 0.5).clamp(16.0, 420.0);
            // Hand-drawn chalk circle with subtle organic wobble (deterministic).
            let mut pb = PathBuilder::new();
            let segs = 36;
            for i in 0..=segs {
                let th = (i as f32 / segs as f32) * std::f32::consts::TAU * 1.03;
                let wobble = 1.0 + 0.024 * (th * 3.0 + 0.7).sin() + 0.014 * (th * 5.0).cos();
                let px = ann.x as f32 + r * wobble * th.cos();
                let py = ann.y as f32 + r * wobble * th.sin();
                if i == 0 {
                    pb.move_to(px, py);
                } else {
                    pb.line_to(px, py);
                }
            }
            if let Some(p) = pb.finish() {
                frame.stroke_path(&p, &shadow_paint, &shadow_stroke, Transform::identity(), None);
                frame.stroke_path(&p, &stroke_paint, &stroke, Transform::identity(), None);
            }
            if !ann.text.is_empty()
                && let Some(f) = pick_chalk_font(&ann.text, chalk_font, font)
            {
                let sz = if ann.font_size > 8.0 { ann.font_size.clamp(12.0, 96.0) } else { 22.0 };
                let tw = measure_text_width(f, &ann.text, sz);
                draw_colored_text(frame, f, &ann.text, sz, ann.x as f32 - tw * 0.5, ann.y as f32 - r - sz - 8.0, rgba, true);
            }
        }
        "box" | "rect" | "highlight" | "card" => {
            let sz = if ann.font_size > 8.0 { ann.font_size.clamp(12.0, 96.0) } else { 22.0 };
            let pad = if ann.padding > 0.0 { ann.padding } else { 22.0 };
            let frame_w = frame.width() as f32;
            let frame_h = frame.height() as f32;
            let max_text_w = if kind == "card" {
                ((ann.w as f32).max(420.0) - pad * 2.0).clamp(220.0, (frame_w * 0.42).max(320.0))
            } else {
                (frame_w * 0.65).max(320.0)
            };
            let lines: Vec<String> = if let Some(f) = font {
                wrap_text_to_width(f, &ann.text, sz, max_text_w, 6)
            } else {
                ann.text.lines().take(6).map(|s| s.to_string()).collect()
            };
            let line_h = sz * 1.32;
            let text_w = if let Some(f) = font {
                lines.iter().map(|l| measure_text_width(f, l, sz)).fold(0.0f32, f32::max)
            } else {
                0.0
            };
            let text_h = lines.len() as f32 * line_h;

            // Auto-grow card so text NEVER overflows, and clamp inside monitor bounds!
            let min_w = if lines.is_empty() { 80.0 } else { text_w + pad * 2.0 };
            let min_h = if lines.is_empty() { 40.0 } else { text_h + pad * 2.0 };
            let bw = if kind == "card" && !lines.is_empty() {
                min_w.max((ann.w as f32).min(max_text_w + pad * 2.0)).min(frame_w - 40.0)
            } else {
                (ann.w as f32).max(min_w).min(frame_w - 40.0)
            };
            let bh = (ann.h as f32).max(min_h).min(frame_h - 40.0);
            let raw_x0 = if is_center { ann.x as f32 - bw * 0.5 } else { ann.x as f32 };
            let raw_y0 = if is_center { ann.y as f32 - bh * 0.5 } else { ann.y as f32 };
            let margin = 20.0;
            let x0 = raw_x0.clamp(margin, (frame_w - bw - margin).max(margin));
            let y0 = raw_y0.clamp(margin, (frame_h - bh - margin).max(margin));
            let rad = if ann.border_radius > 0.0 { ann.border_radius } else { 18.0 };
            let has_bg = !ann.bg_color.trim().is_empty() || kind == "card";
            if has_bg {
                let mut bg = if ann.bg_color.trim().is_empty() {
                    [20, 22, 28, 240]
                } else {
                    parse_color_rgba(&ann.bg_color)
                };
                bg[3] = 240;
                let border = if bg[0] > 180 && bg[1] > 180 && bg[2] > 180 {
                    [0, 0, 0, 28]
                } else {
                    [255, 255, 255, 42]
                };
                fill_rounded_rect_rgba(frame, x0, y0 + 6.0, bw, bh, rad, [0, 0, 0, 88]);
                fill_rounded_rect_rgba(frame, x0, y0, bw, bh, rad, bg);
                stroke_rounded_rect_rgba(frame, x0, y0, bw, bh, rad, border, 1.25);
            } else {
                fill_rounded_rect_rgba(frame, x0, y0, bw, bh, rad, [rgba[0], rgba[1], rgba[2], 32]);
                stroke_rounded_rect_rgba(frame, x0, y0, bw, bh, rad, rgba, 3.0);
            }
            if !lines.is_empty()
                && let Some(f) = font
            {
                let ty0 = y0 + (bh - text_h) * 0.5 + (line_h - sz) * 0.15;
                let multi_line = lines.len() > 1;
                for (i, line) in lines.iter().enumerate() {
                    let tw = measure_text_width(f, line, sz);
                    let tx = if multi_line {
                        x0 + pad
                    } else {
                        x0 + (bw - tw) * 0.5
                    };
                    draw_colored_text(frame, f, line, sz, tx, ty0 + (i as f32) * line_h, rgba, !has_bg);
                }
            }
        }
        "arrow" => {
            let x1 = ann.x as f32;
            let y1 = ann.y as f32;
            let x2 = if ann.x2 != 0 || ann.y2 != 0 { ann.x2 as f32 } else { x1 + 120.0 };
            let y2 = if ann.x2 != 0 || ann.y2 != 0 { ann.y2 as f32 } else { y1 + 40.0 };
            let len = (x2 - x1).hypot(y2 - y1).max(1.0);
            let bow = (len * 0.09).clamp(6.0, 26.0);
            let angle = (y2 - y1).atan2(x2 - x1);
            let head = 17.0;
            let a1 = angle + std::f32::consts::FRAC_PI_6 * 5.0;
            let a2 = angle - std::f32::consts::FRAC_PI_6 * 5.0;

            let mut pb = PathBuilder::new();
            render_hand_drawn_segment(&mut pb, x1, y1, x2, y2, bow);
            render_hand_drawn_segment(&mut pb, x2, y2, x2 + head * a1.cos(), y2 + head * a1.sin(), 2.0);
            render_hand_drawn_segment(&mut pb, x2, y2, x2 + head * a2.cos(), y2 + head * a2.sin(), -2.0);
            if let Some(p) = pb.finish() {
                frame.stroke_path(&p, &shadow_paint, &shadow_stroke, Transform::identity(), None);
                frame.stroke_path(&p, &stroke_paint, &stroke, Transform::identity(), None);
            }
            if !ann.text.is_empty()
                && let Some(f) = pick_chalk_font(&ann.text, chalk_font, font)
            {
                let sz = if ann.font_size > 8.0 { ann.font_size.clamp(12.0, 96.0) } else { 22.0 };
                draw_colored_text(frame, f, &ann.text, sz, x1, (y1 - sz - 6.0).max(8.0), rgba, true);
            }
        }
        "underline" => {
            let w = ann.w.max(80) as f32;
            let mut pb = PathBuilder::new();
            render_hand_drawn_segment(&mut pb, ann.x as f32, ann.y as f32, ann.x as f32 + w, ann.y as f32, 3.2);
            if let Some(p) = pb.finish() {
                frame.stroke_path(&p, &shadow_paint, &shadow_stroke, Transform::identity(), None);
                frame.stroke_path(&p, &stroke_paint, &stroke, Transform::identity(), None);
            }
        }
        _ => {
            if !ann.text.is_empty()
                && let Some(f) = font
            {
                let sz = if ann.font_size > 8.0 {
                    ann.font_size.clamp(14.0, 96.0)
                } else {
                    28.0
                };
                let lines: Vec<&str> = ann.text.lines().take(6).collect();
                let line_h = sz * 1.24;
                let max_lw = lines
                    .iter()
                    .map(|l| measure_text_width(f, l, sz))
                    .fold(0.0f32, f32::max);
                let total_h = lines.len() as f32 * line_h;
                let pad = if ann.padding > 0.0 { ann.padding } else { 22.0 };
                let has_card = !ann.bg_color.trim().is_empty();

                let box_w = max_lw + pad * 2.0;
                let box_h = total_h + pad * 2.0;
                let bx = if is_center { ann.x as f32 - box_w * 0.5 } else { ann.x as f32 };
                let by = if is_center { ann.y as f32 - box_h * 0.5 } else { ann.y as f32 };

                if has_card {
                    let mut bg = parse_color_rgba(&ann.bg_color);
                    bg[3] = 238;
                    let border = if bg[0] > 180 && bg[1] > 180 && bg[2] > 180 {
                        [0, 0, 0, 26]
                    } else {
                        [255, 255, 255, 36]
                    };
                    let rad = if ann.border_radius > 0.0 { ann.border_radius } else { 18.0 };
                    fill_rounded_rect_rgba(frame, bx, by + 6.0, box_w, box_h, rad, [0, 0, 0, 82]);
                    fill_rounded_rect_rgba(frame, bx, by, box_w, box_h, rad, bg);
                    stroke_rounded_rect_rgba(frame, bx, by, box_w, box_h, rad, border, 1.25);
                }

                for (i, line) in lines.iter().enumerate() {
                    let lw = measure_text_width(f, line, sz);
                    let lx = if is_center {
                        bx + (box_w - lw) * 0.5
                    } else {
                        bx + pad
                    };
                    let ly = by + pad + (i as f32) * line_h;
                    draw_colored_text(frame, f, line, sz, lx, ly, rgba, !has_card);
                }
            }
        }
    }
}

fn repaint_annotations(hwnd: HWND) {
    let now = Instant::now();
    let active: Vec<(ScreenAnnotation, f64)> = {
        let mut g = shared_annotations().lock();
        g.retain(|a| a.expires_at > now);
        g.iter()
            .map(|a| (a.ann.clone(), now.saturating_duration_since(a.started_at).as_secs_f64()))
            .collect()
    };

    ANNOT_RT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(rt) = borrow.as_mut() else {
            return;
        };
        if active.is_empty() {
            if rt.visible {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                rt.visible = false;
            }
            if rt.timer_ms != 0 {
                unsafe {
                    let _ = KillTimer(hwnd, TIMER_ANNOT);
                }
                rt.timer_ms = 0;
            }
            return;
        }

        let has_motion = active.iter().any(|(a, _)| a.motion.is_some());
        rt.frame.fill(Color::TRANSPARENT);
        for (ann, elapsed_s) in &active {
            render_annotation(
                &mut rt.frame,
                rt.font.as_ref(),
                rt.chalk_font.as_ref(),
                ann,
                *elapsed_s,
            );
        }
        unsafe {
            rt.dib.present(hwnd, rt.frame.data());
            if !rt.visible {
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                rt.visible = true;
            }
            let desired_ms = if has_motion { 16 } else { 500 };
            if rt.timer_ms != desired_ms {
                let _ = SetTimer(hwnd, TIMER_ANNOT, desired_ms, None);
                rt.timer_ms = desired_ms;
            }
        }
    });
}

fn run_annot_loop() -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        let class_name = w!("YourJarvisAnnotationOverlayClass");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(annot_wnd_proc),
            hInstance: hinst,
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let scr_w = GetSystemMetrics(SM_CXSCREEN).max(640);
        let scr_h = GetSystemMetrics(SM_CYSCREEN).max(480);

        let ex_style = WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(
            ex_style,
            class_name,
            w!("YourJarvis Annotations"),
            WS_POPUP,
            0,
            0,
            scr_w,
            scr_h,
            HWND::default(),
            None,
            hinst,
            None,
        )?;
        if hwnd.0.is_null() {
            return Ok(());
        }
        crate::register_overlay_hwnd(hwnd.0 as isize);

        let Some(dib) = AnnotDib::new(scr_w, scr_h) else {
            let _ = DestroyWindow(hwnd);
            return Ok(());
        };
        let Some(frame) = Pixmap::new(scr_w as u32, scr_h as u32) else {
            let _ = DestroyWindow(hwnd);
            return Ok(());
        };

        ANNOT_RT.with(|c| {
            *c.borrow_mut() = Some(AnnotRuntime {
                visible: false,
                timer_ms: 0,
                font: load_annot_font(),
                chalk_font: load_chalk_font(),
                frame,
                dib,
            });
        });

        ANNOT_HWND.store(hwnd.0 as isize, Ordering::Release);
        if ANNOT_STOP.load(Ordering::Acquire) {
            let _ = PostMessageW(hwnd, WM_ANNOT_QUIT, WPARAM(0), LPARAM(0));
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        ANNOT_HWND.store(0, Ordering::Release);
        let _ = KillTimer(hwnd, TIMER_ANNOT);
        ANNOT_RT.with(|c| *c.borrow_mut() = None);
    }
    Ok(())
}

extern "system" fn annot_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ANNOT_WAKE | WM_TIMER => {
            repaint_annotations(hwnd);
            LRESULT(0)
        }
        WM_ANNOT_QUIT => unsafe {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        },
        WM_DESTROY => unsafe {
            windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0);
            LRESULT(0)
        },
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_chalk_font_family_handles_azerbaijani_and_ascii() {
        assert_eq!(select_chalk_font_family("Salam dünya əƏ"), "Segoe UI");
        assert_eq!(select_chalk_font_family("F = m * a"), "Segoe Print");

        for az in [
            "ə", "Ə", "ğ", "Ğ", "ş", "Ş", "ç", "Ç", "ö", "Ö", "ü", "Ü", "ı", "İ",
            "Qüvvə = kütlə * təcil",
        ] {
            assert_eq!(
                select_chalk_font_family(az),
                "Segoe UI",
                "expected Segoe UI for `{az}`"
            );
        }

        for ascii in ["", "E = mc^2", "v(t) = v0 + a*t", "Step 1 -> Click OK"] {
            assert_eq!(
                select_chalk_font_family(ascii),
                "Segoe Print",
                "expected Segoe Print for `{ascii}`"
            );
        }

        let wide_ui = select_chalk_font_family_wide("Salam dünya əƏ");
        assert_eq!(wide_ui.last(), Some(&0u16));
        assert_eq!(
            String::from_utf16(&wide_ui[..wide_ui.len() - 1]).unwrap(),
            "Segoe UI"
        );

        let wide_chalk = select_chalk_font_family_wide("F = m * a");
        assert_eq!(wide_chalk.last(), Some(&0u16));
        assert_eq!(
            String::from_utf16(&wide_chalk[..wide_chalk.len() - 1]).unwrap(),
            "Segoe Print"
        );
    }
}
