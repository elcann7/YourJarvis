use std::ffi::c_void;
use std::mem::size_of;
use std::sync::OnceLock;
use std::time::Duration;

static CAPTURE_EXCLUDE_HOOK: OnceLock<fn(bool)> = OnceLock::new();

/// Registers a host callback invoked right before/after AI screen captures (`true` = exclude
/// Novcept's own overlays for 1 DWM frame; `false` = restore visibility for user OBS/PrintScreen).
pub fn set_capture_exclude_hook(hook: fn(bool)) {
    let _ = CAPTURE_EXCLUDE_HOOK.set(hook);
}

struct CaptureExcludeGuard(Option<fn(bool)>);

impl CaptureExcludeGuard {
    fn enter() -> Self {
        if let Some(&hook) = CAPTURE_EXCLUDE_HOOK.get() {
            hook(true);
            std::thread::sleep(Duration::from_millis(16));
            Self(Some(hook))
        } else {
            Self(None)
        }
    }
}

impl Drop for CaptureExcludeGuard {
    fn drop(&mut self) {
        if let Some(hook) = self.0 {
            hook(false);
        }
    }
}

use anyhow::{Context, Result, bail};
use image::ExtendedColorType;
use image::codecs::jpeg::JpegEncoder;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, GetMonitorInfoW, HALFTONE, HBITMAP,
    HDC, HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, MonitorFromWindow, ReleaseDC, SRCCOPY, SelectObject, SetBrushOrgEx,
    SetStretchBltMode, StretchBlt,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowRect, IsZoomed, SM_CXSCREEN, SM_CYSCREEN,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl ScreenRect {
    pub const fn new(left: i32, top: i32, width: i32, height: i32) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }

    pub const fn from_ltrb(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        let width = right.saturating_sub(left);
        let height = bottom.saturating_sub(top);
        Self {
            left,
            top,
            width: if width > 0 { width } else { 0 },
            height: if height > 0 { height } else { 0 },
        }
    }

    pub const fn right(&self) -> i32 {
        self.left.saturating_add(self.width)
    }

    pub const fn bottom(&self) -> i32 {
        self.top.saturating_add(self.height)
    }

    pub const fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    pub fn intersect(&self, other: ScreenRect) -> Option<ScreenRect> {
        if self.is_empty() || other.is_empty() {
            return None;
        }
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= left || bottom <= top {
            None
        } else {
            Some(ScreenRect::from_ltrb(left, top, right, bottom))
        }
    }
}

#[derive(Debug, Clone)]
pub struct CapturedImage {
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub src_width: i32,
    pub src_height: i32,
}

impl CapturedImage {
    pub const fn bounds(&self) -> ScreenRect {
        ScreenRect {
            left: self.origin_x,
            top: self.origin_y,
            width: self.src_width,
            height: self.src_height,
        }
    }

    pub fn encode_jpeg(&self, quality: u8) -> Result<Vec<u8>> {
        if self.width == 0 || self.height == 0 {
            bail!(
                "cannot encode empty image ({}x{})",
                self.width,
                self.height
            );
        }
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|px| px.checked_mul(3))
            .context("image buffer dimensions overflow")?;
        if self.rgb.len() < expected {
            bail!(
                "rgb buffer too small: got {}, expected at least {}",
                self.rgb.len(),
                expected
            );
        }

        let mut out = Vec::with_capacity(expected / 4);
        let clamped_quality = quality.clamp(1, 100);
        let mut encoder = JpegEncoder::new_with_quality(&mut out, clamped_quality);
        encoder
            .encode(
                &self.rgb[..expected],
                self.width,
                self.height,
                ExtendedColorType::Rgb8,
            )
            .context("JPEG encoding failed")?;
        Ok(out)
    }
}

/// Returns the primary display rectangle using `GetSystemMetrics`.
pub fn primary_screen_rect() -> ScreenRect {
    let (w, h) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
        )
    };
    ScreenRect {
        left: 0,
        top: 0,
        width: w.max(0),
        height: h.max(0),
    }
}

/// Pure helper for clamping raw window bounds (including negative maximized DWM borders
/// such as `(-8, -8)`) to the target monitor's work/display bounds.
pub(crate) fn clamp_window_rect_to_monitor(
    raw: ScreenRect,
    monitor_rect: ScreenRect,
    work_rect: ScreenRect,
    is_maximized: bool,
) -> Option<ScreenRect> {
    if raw.is_empty() {
        return None;
    }
    let clip = if is_maximized && !work_rect.is_empty() {
        work_rect
    } else if !monitor_rect.is_empty() {
        monitor_rect
    } else {
        return Some(raw);
    };
    raw.intersect(clip)
}

pub(crate) fn get_window_bounds_raw(hwnd: HWND) -> Option<ScreenRect> {
    let mut rect = RECT::default();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
        .is_ok()
    };

    if !dwm_ok && unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return None;
    }

    let sr = ScreenRect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom);
    if sr.is_empty() { None } else { Some(sr) }
}

/// Resolves adaptive resolution presets (`"96p"` .. `"720p"`) to `(max_w, max_h, jpeg_quality)`.
pub fn resolve_adaptive_preset(resolution: Option<&str>) -> (u32, u32, u8) {
    match resolution
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("96p") => (170, 96, 60),
        Some("144p") => (256, 144, 62),
        Some("240p") => (426, 240, 64),
        Some("360p") => (640, 360, 66),
        Some("480p") => (854, 480, 70),
        Some("720p") => (1280, 720, 76),
        _ => (640, 360, 66),
    }
}

/// Returns the monitor-clamped screen bounds for an explicit Win32 `hwnd` (`hwnd != 0`).
pub fn window_rect_for_hwnd(hwnd_raw: isize) -> Option<ScreenRect> {
    if hwnd_raw == 0 {
        return None;
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let raw = get_window_bounds_raw(hwnd)?;
    let is_maximized = unsafe { IsZoomed(hwnd).as_bool() };
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if !hmon.0.is_null() {
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
            let mon = ScreenRect::from_ltrb(
                mi.rcMonitor.left,
                mi.rcMonitor.top,
                mi.rcMonitor.right,
                mi.rcMonitor.bottom,
            );
            let work = ScreenRect::from_ltrb(
                mi.rcWork.left,
                mi.rcWork.top,
                mi.rcWork.right,
                mi.rcWork.bottom,
            );
            return clamp_window_rect_to_monitor(raw, mon, work, is_maximized);
        }
    }
    Some(raw)
}

/// Returns the primary monitor's usable desktop work area (`rcWork`, excluding the Windows
/// Taskbar at any DPI scaling or dock edge). Falls back to `primary_screen_rect()` if unavailable.
pub fn primary_work_area_rect() -> ScreenRect {
    let hmon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    if !hmon.0.is_null() {
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
            let work = ScreenRect::from_ltrb(
                mi.rcWork.left,
                mi.rcWork.top,
                mi.rcWork.right,
                mi.rcWork.bottom,
            );
            if !work.is_empty() {
                return work;
            }
        }
    }
    primary_screen_rect()
}

/// Returns `(hwnd_isize, clamped_rect)` for the current foreground window.
/// Clamps negative maximized DWM borders (e.g. `(-8, -8)`) cleanly to the monitor's
/// work or display bounds via `MonitorFromWindow` + `GetMonitorInfoW`.
pub fn foreground_window_rect() -> Option<(isize, ScreenRect)> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }

    let raw = get_window_bounds_raw(hwnd)?;
    let is_maximized = unsafe { IsZoomed(hwnd).as_bool() };

    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let clamped = if !hmon.0.is_null() {
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
            let mon = ScreenRect::from_ltrb(
                mi.rcMonitor.left,
                mi.rcMonitor.top,
                mi.rcMonitor.right,
                mi.rcMonitor.bottom,
            );
            let work = ScreenRect::from_ltrb(
                mi.rcWork.left,
                mi.rcWork.top,
                mi.rcWork.right,
                mi.rcWork.bottom,
            );
            clamp_window_rect_to_monitor(raw, mon, work, is_maximized)?
        } else {
            raw
        }
    } else {
        raw
    };

    Some((hwnd.0 as isize, clamped))
}

struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = ReleaseDC(HWND::default(), self.0);
            }
        }
    }
}

struct MemDcGuard(HDC);

impl Drop for MemDcGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

struct SelectedObjectGuard {
    hdc: HDC,
    old: HGDIOBJ,
}

impl Drop for SelectedObjectGuard {
    fn drop(&mut self) {
        if !self.hdc.0.is_null() && !self.old.0.is_null() {
            unsafe {
                let _ = SelectObject(self.hdc, self.old);
            }
        }
    }
}

/// Captures `rect` into a top-down 32-bit BGRA DIB stretched to exact `(dst_w, dst_h)`.
pub(crate) fn capture_region_bgra_exact(
    rect: ScreenRect,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>> {
    if rect.width <= 0 || rect.height <= 0 {
        bail!(
            "capture rect must have positive dimensions, got {}x{}",
            rect.width,
            rect.height
        );
    }
    if dst_w == 0 || dst_h == 0 {
        bail!(
            "target dimensions must be positive, got {}x{}",
            dst_w,
            dst_h
        );
    }

    let pixel_count = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .context("capture target dimensions overflow")?;
    let byte_len = pixel_count
        .checked_mul(4)
        .context("capture byte size overflow")?;

    unsafe {
        let screen_dc = GetDC(HWND::default());
        if screen_dc.0.is_null() {
            bail!("GetDC(NULL) returned null device context");
        }
        let _screen_guard = ScreenDcGuard(screen_dc);

        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.0.is_null() {
            bail!("CreateCompatibleDC failed");
        }
        let _mem_guard = MemDcGuard(mem_dc);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: dst_w as i32,
                biHeight: -(dst_h as i32), // negative height = top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [Default::default()],
        };

        let mut bits_ptr: *mut c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(
            mem_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            HANDLE::default(),
            0,
        )
        .context("CreateDIBSection failed")?;
        if hbmp.0.is_null() || bits_ptr.is_null() {
            bail!("CreateDIBSection returned null bitmap or pixel pointer");
        }
        let _bmp_guard = BitmapGuard(hbmp);

        let old_obj = SelectObject(mem_dc, HGDIOBJ(hbmp.0));
        if old_obj.0.is_null() {
            bail!("SelectObject failed for capture DIB");
        }
        let _select_guard = SelectedObjectGuard {
            hdc: mem_dc,
            old: old_obj,
        };

        if dst_w as i32 == rect.width && dst_h as i32 == rect.height {
            BitBlt(
                mem_dc,
                0,
                0,
                dst_w as i32,
                dst_h as i32,
                screen_dc,
                rect.left,
                rect.top,
                SRCCOPY,
            )
            .context("BitBlt failed")?;
        } else {
            let _ = SetStretchBltMode(mem_dc, HALFTONE);
            let _ = SetBrushOrgEx(mem_dc, 0, 0, None);
            let ok = StretchBlt(
                mem_dc,
                0,
                0,
                dst_w as i32,
                dst_h as i32,
                screen_dc,
                rect.left,
                rect.top,
                rect.width,
                rect.height,
                SRCCOPY,
            )
            .as_bool();
            if !ok {
                bail!("StretchBlt failed");
            }
        }

        let _ = GdiFlush();

        let src_slice = std::slice::from_raw_parts(bits_ptr.cast::<u8>(), byte_len);
        Ok(src_slice.to_vec())
    }
}

pub(crate) fn fit_dimensions(src_w: i32, src_h: i32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = src_w.max(1) as u32;
    let sh = src_h.max(1) as u32;
    if sw <= max_w && sh <= max_h {
        return (sw, sh);
    }
    let scale = f64::min(max_w as f64 / sw as f64, max_h as f64 / sh as f64);
    let dw = ((sw as f64 * scale).round() as u32).clamp(1, max_w);
    let dh = ((sh as f64 * scale).round() as u32).clamp(1, max_h);
    (dw, dh)
}

#[inline]
pub(crate) fn bgra_to_luma(b: u8, g: u8, r: u8) -> u8 {
    // Integer BT.601 luma approximation: (77*R + 150*G + 29*B) >> 8
    (((77u32 * r as u32) + (150u32 * g as u32) + (29u32 * b as u32)) >> 8) as u8
}

/// Captures a screen region into a tightly packed RGB24 buffer scaled to fit within `max_w x max_h`.
pub fn capture_region_rgb(rect: ScreenRect, max_w: u32, max_h: u32) -> Result<CapturedImage> {
    if rect.width <= 0 || rect.height <= 0 {
        bail!(
            "capture_region_rgb requires positive rect, got {}x{}",
            rect.width,
            rect.height
        );
    }
    if max_w == 0 || max_h == 0 {
        bail!(
            "capture_region_rgb requires positive max bounds, got {}x{}",
            max_w,
            max_h
        );
    }

    let (dst_w, dst_h) = fit_dimensions(rect.width, rect.height, max_w, max_h);
    let _exclude_guard = CaptureExcludeGuard::enter();
    let bgra = capture_region_bgra_exact(rect, dst_w, dst_h)?;
    drop(_exclude_guard);
    let pixel_count = (dst_w as usize) * (dst_h as usize);
    let mut rgb = vec![0u8; pixel_count * 3];

    for (src, dst) in bgra.chunks_exact(4).zip(rgb.chunks_exact_mut(3)) {
        dst[0] = src[2]; // R
        dst[1] = src[1]; // G
        dst[2] = src[0]; // B
    }

    Ok(CapturedImage {
        rgb,
        width: dst_w,
        height: dst_h,
        origin_x: rect.left,
        origin_y: rect.top,
        src_width: rect.width,
        src_height: rect.height,
    })
}

/// Ultra-fast tiny `16x16` capture averaging RGB for 240Hz reaction/color reflexes.
pub fn sample_region_avg_rgb(rect: ScreenRect) -> Result<(u8, u8, u8)> {
    if rect.width <= 0 || rect.height <= 0 {
        bail!(
            "sample_region_avg_rgb requires positive rect, got {}x{}",
            rect.width,
            rect.height
        );
    }

    let sample_w = (rect.width as u32).min(16);
    let sample_h = (rect.height as u32).min(16);
    let bgra = capture_region_bgra_exact(rect, sample_w, sample_h)?;
    let count = (sample_w as u64) * (sample_h as u64);

    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    for px in bgra.chunks_exact(4) {
        sum_b += px[0] as u64;
        sum_g += px[1] as u64;
        sum_r += px[2] as u64;
    }

    Ok((
        (sum_r / count) as u8,
        (sum_g / count) as u8,
        (sum_b / count) as u8,
    ))
}

/// Ultra-fast `cols x rows` average luma vector for 60Hz sequence/memory flash detection.
/// Values are returned in row-major order (`row * cols + col`).
pub fn capture_grid_luma(rect: ScreenRect, cols: usize, rows: usize) -> Result<Vec<u8>> {
    if rect.width <= 0 || rect.height <= 0 {
        bail!(
            "capture_grid_luma requires positive rect, got {}x{}",
            rect.width,
            rect.height
        );
    }
    if cols == 0 || rows == 0 {
        bail!(
            "capture_grid_luma requires non-zero grid dimensions, got {}x{}",
            cols,
            rows
        );
    }

    // Oversample each grid cell up to 8x8 pixels so area-averaged luma resists thin borders/noise
    // while keeping total capture tiny (e.g., 3x3 grid -> 24x24 DIB).
    let cell_w = ((rect.width as usize) / cols).clamp(1, 8);
    let cell_h = ((rect.height as usize) / rows).clamp(1, 8);
    let dst_w = (cols * cell_w) as u32;
    let dst_h = (rows * cell_h) as u32;

    let bgra = capture_region_bgra_exact(rect, dst_w, dst_h)?;
    let stride = (dst_w as usize) * 4;
    let cell_pixels = (cell_w * cell_h) as u32;

    let mut out = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        let y_start = r * cell_h;
        for c in 0..cols {
            let x_start = c * cell_w;
            let mut sum = 0u32;
            for dy in 0..cell_h {
                let row_offset = (y_start + dy) * stride;
                for dx in 0..cell_w {
                    let off = row_offset + (x_start + dx) * 4;
                    sum += bgra_to_luma(bgra[off], bgra[off + 1], bgra[off + 2]) as u32;
                }
            }
            out.push((sum / cell_pixels) as u8);
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_maximized_negative_dwm_borders() {
        let raw = ScreenRect::from_ltrb(-8, -8, 1928, 1048);
        let mon = ScreenRect::new(0, 0, 1920, 1080);
        let work = ScreenRect::new(0, 0, 1920, 1040);

        let clamped = clamp_window_rect_to_monitor(raw, mon, work, true).unwrap();
        assert_eq!(clamped, ScreenRect::new(0, 0, 1920, 1040));

        // Fullscreen (non-zoomed) clamps to monitor display bounds, preserving taskbar coverage.
        let fullscreen = ScreenRect::from_ltrb(-4, -4, 1924, 1084);
        let clamped_fs = clamp_window_rect_to_monitor(fullscreen, mon, work, false).unwrap();
        assert_eq!(clamped_fs, ScreenRect::new(0, 0, 1920, 1080));
    }

    #[test]
    fn fit_dimensions_preserves_aspect_ratio() {
        assert_eq!(fit_dimensions(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(fit_dimensions(800, 600, 1280, 720), (800, 600));
        assert_eq!(fit_dimensions(2000, 1000, 500, 500), (500, 250));
    }

    #[test]
    fn encode_jpeg_produces_valid_jpeg_bytes() {
        let img = CapturedImage {
            rgb: vec![120u8; 32 * 24 * 3],
            width: 32,
            height: 24,
            origin_x: 0,
            origin_y: 0,
            src_width: 32,
            src_height: 24,
        };
        let bytes = img.encode_jpeg(85).expect("jpeg encoding should succeed");
        assert!(bytes.len() > 20);
        // JPEG SOI marker 0xFF 0xD8 and EOI marker 0xFF 0xD9
        assert_eq!(&bytes[0..2], &[0xFF, 0xD8]);
        assert_eq!(&bytes[bytes.len() - 2..], &[0xFF, 0xD9]);
    }

    #[test]
    fn encode_jpeg_rejects_invalid_buffers() {
        let empty = CapturedImage {
            rgb: Vec::new(),
            width: 0,
            height: 10,
            origin_x: 0,
            origin_y: 0,
            src_width: 0,
            src_height: 10,
        };
        assert!(empty.encode_jpeg(80).is_err());

        let short = CapturedImage {
            rgb: vec![0u8; 10],
            width: 10,
            height: 10,
            origin_x: 0,
            origin_y: 0,
            src_width: 10,
            src_height: 10,
        };
        assert!(short.encode_jpeg(80).is_err());
    }
}
