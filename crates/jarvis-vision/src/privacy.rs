use std::ffi::c_void;
use std::mem::size_of;

use windows::Win32::Foundation::{BOOL, CloseHandle, HANDLE, HWND, LPARAM, TRUE};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible,
};
use windows::core::PWSTR;

use crate::capture::{CapturedImage, ScreenRect, get_window_bounds_raw};

const REDACT_BASE_RGB: [u8; 3] = [18, 20, 26];
const REDACT_HATCH_RGB: [u8; 3] = [30, 34, 44];

const SENSITIVE_PROCESS_STEMS: &[&str] = &[
    "1password",
    "bitwarden",
    "keepass",
    "keepassxc",
    "dashlane",
    "lastpass",
    "protonpass",
    "proton-pass",
    "enpass",
    "nordpass",
    "roboform",
    "keeperpasswordmanager",
    "authy",
    "consent",
    "credentialuibroker",
    "logonui",
    "ledger live",
    "trezor-suite",
];

const SENSITIVE_TITLE_KEYWORDS: &[&str] = &[
    // Password managers
    "1password",
    "bitwarden",
    "keepass",
    "dashlane",
    "lastpass",
    "proton pass",
    "protonpass",
    "enpass",
    "nordpass",
    "password manager",
    // Windows security / credential / UAC dialogs
    "windows security",
    "user account control",
    "credential manager",
    "enter network credentials",
    "windows hello",
    "making sure it's you",
    // Private browsing & banking / crypto heuristics
    "inprivate",
    "incognito",
    "private browsing",
    "private window",
    "online banking",
    "internet banking",
    "mobile banking",
    "net banking",
    "e-banking",
    "ebanking",
    "kapital bank",
    "pasha bank",
    "leobank",
    "abb mobile",
    "unibank",
    "chase.com",
    "wellsfargo",
    "citibank",
    "revolut",
    "paypal",
    "stripe dashboard",
    "wire transfer",
    "credit card",
    "recovery phrase",
    "seed phrase",
    "metamask",
    "phantom wallet",
    "ledger live",
    "trezor suite",
    "two-factor",
    "authenticator",
];

const SENSITIVE_CLASS_KEYWORDS: &[&str] = &["credential dialog"];

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn is_sensitive_window(
    process_name: &str,
    window_title: &str,
    class_name: &str,
) -> bool {
    let proc_lower = process_name.trim().to_ascii_lowercase();
    let proc_stem = proc_lower.strip_suffix(".exe").unwrap_or(&proc_lower);

    if !proc_stem.is_empty()
        && SENSITIVE_PROCESS_STEMS
            .iter()
            .any(|p| proc_stem == *p || proc_stem.contains(p))
    {
        return true;
    }

    let class_lower = class_name.trim().to_ascii_lowercase();
    if !class_lower.is_empty()
        && SENSITIVE_CLASS_KEYWORDS
            .iter()
            .any(|k| class_lower.contains(k))
    {
        return true;
    }

    let title_lower = window_title.trim().to_ascii_lowercase();
    if !title_lower.is_empty()
        && SENSITIVE_TITLE_KEYWORDS
            .iter()
            .any(|k| title_lower.contains(k))
    {
        return true;
    }

    false
}

fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
        .is_ok()
    };
    ok && cloaked != 0
}

fn read_window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

fn read_window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let copied = unsafe { GetClassNameW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..copied as usize])
}

fn read_process_basename(hwnd: HWND) -> String {
    let mut pid: u32 = 0;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return String::new();
    }

    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return String::new();
    };
    if handle.0.is_null() {
        return String::new();
    }
    let _guard = HandleGuard(handle);

    let mut buf = vec![0u16; 512];
    let mut size = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok()
    };
    if !ok || size == 0 {
        return String::new();
    }

    let full = String::from_utf16_lossy(&buf[..size as usize]);
    full.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

unsafe extern "system" fn enum_sensitive_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let results = unsafe { &mut *(lparam.0 as *mut Vec<ScreenRect>) };

    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    if !visible {
        return TRUE;
    }
    let minimized = unsafe { IsIconic(hwnd).as_bool() };
    if minimized || is_window_cloaked(hwnd) {
        return TRUE;
    }

    let Some(bounds) = get_window_bounds_raw(hwnd) else {
        return TRUE;
    };

    let title = read_window_title(hwnd);
    let class_name = read_window_class(hwnd);
    let proc_name = read_process_basename(hwnd);

    if is_sensitive_window(&proc_name, &title, &class_name) {
        tracing::debug!(
            process = %proc_name,
            left = bounds.left,
            top = bounds.top,
            width = bounds.width,
            height = bounds.height,
            "privacy shield matched sensitive window"
        );
        results.push(bounds);
    }

    TRUE
}

/// Enumerates visible top-level windows whose process name, class, or title matches
/// sensitive categories (password managers, Windows security/credential/UAC dialogs,
/// private browsing, and banking/wallet heuristics).
pub fn enumerate_sensitive_window_rects() -> Vec<ScreenRect> {
    let mut rects = Vec::new();
    let ptr = (&mut rects as *mut Vec<ScreenRect>) as isize;
    unsafe {
        let _ = EnumWindows(Some(enum_sensitive_windows_proc), LPARAM(ptr));
    }
    rects
}

/// Maps each screen-space sensitive rectangle into `img`'s scaled RGB buffer and paints
/// a dark privacy redaction box (`rgb(18, 20, 26)` with a subtle diagonal hatch).
///
/// Returns how many input rectangles overlapped `img` and were masked.
pub fn redact_rects_in_image(img: &mut CapturedImage, sensitive_screen_rects: &[ScreenRect]) -> usize {
    if img.width == 0 || img.height == 0 || img.src_width <= 0 || img.src_height <= 0 {
        return 0;
    }
    let Some(expected_len) = (img.width as usize)
        .checked_mul(img.height as usize)
        .and_then(|px| px.checked_mul(3))
    else {
        return 0;
    };
    if img.rgb.len() < expected_len {
        return 0;
    }

    let img_bounds = img.bounds();
    let scale_x = img.width as f64 / img.src_width as f64;
    let scale_y = img.height as f64 / img.src_height as f64;
    let stride = (img.width as usize) * 3;
    let mut masked_count = 0usize;

    for &sr in sensitive_screen_rects {
        let Some(overlap) = img_bounds.intersect(sr) else {
            continue;
        };

        let mut px0 = (((overlap.left - img.origin_x) as f64) * scale_x)
            .floor()
            .max(0.0) as u32;
        let mut py0 = (((overlap.top - img.origin_y) as f64) * scale_y)
            .floor()
            .max(0.0) as u32;
        let mut px1 = (((overlap.right() - img.origin_x) as f64) * scale_x)
            .ceil()
            .min(img.width as f64) as u32;
        let mut py1 = (((overlap.bottom() - img.origin_y) as f64) * scale_y)
            .ceil()
            .min(img.height as f64) as u32;

        px0 = px0.min(img.width - 1);
        py0 = py0.min(img.height - 1);
        px1 = px1.max(px0 + 1).min(img.width);
        py1 = py1.max(py0 + 1).min(img.height);

        for y in py0..py1 {
            let dy = y - py0;
            let row_off = (y as usize) * stride;
            for x in px0..px1 {
                let dx = x - px0;
                let color = if (dx + dy) % 10 == 5 {
                    REDACT_HATCH_RGB
                } else {
                    REDACT_BASE_RGB
                };
                let off = row_off + (x as usize) * 3;
                img.rgb[off] = color[0];
                img.rgb[off + 1] = color[1];
                img.rgb[off + 2] = color[2];
            }
        }

        masked_count += 1;
    }

    if masked_count > 0 {
        tracing::trace!(masked_count, "privacy shield redacted regions");
    }

    masked_count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_image(
        width: u32,
        height: u32,
        origin_x: i32,
        origin_y: i32,
        src_width: i32,
        src_height: i32,
        rgb_fill: [u8; 3],
    ) -> CapturedImage {
        let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
        for _ in 0..(width as usize * height as usize) {
            rgb.extend_from_slice(&rgb_fill);
        }
        CapturedImage {
            rgb,
            width,
            height,
            origin_x,
            origin_y,
            src_width,
            src_height,
        }
    }

    fn pixel_at(img: &CapturedImage, x: u32, y: u32) -> [u8; 3] {
        let off = ((y as usize) * (img.width as usize) + (x as usize)) * 3;
        [img.rgb[off], img.rgb[off + 1], img.rgb[off + 2]]
    }

    #[test]
    fn sensitive_window_classifier_covers_all_categories() {
        assert!(is_sensitive_window("1Password.exe", "Vault", ""));
        assert!(is_sensitive_window("Bitwarden.exe", "Bitwarden", ""));
        assert!(is_sensitive_window("KeePassXC.exe", "Personal.kdbx", ""));
        assert!(is_sensitive_window("Dashlane.exe", "", ""));
        assert!(is_sensitive_window("LastPass.exe", "", ""));
        assert!(is_sensitive_window("ProtonPass.exe", "", ""));
        assert!(is_sensitive_window("Enpass.exe", "", ""));
        assert!(is_sensitive_window("consent.exe", "User Account Control", ""));
        assert!(is_sensitive_window(
            "CredentialUIBroker.exe",
            "Windows Security",
            "Credential Dialog Xaml Host"
        ));
        assert!(is_sensitive_window(
            "chrome.exe",
            "My Online Banking - Google Chrome",
            "Chrome_WidgetWin_1"
        ));
        assert!(is_sensitive_window(
            "msedge.exe",
            "New Tab - InPrivate - Microsoft Edge",
            ""
        ));

        // Benign windows should NOT be flagged
        assert!(!is_sensitive_window("code.exe", "privacy.rs - YourJarvis", ""));
        assert!(!is_sensitive_window("notepad.exe", "notes.txt - Notepad", ""));
        assert!(!is_sensitive_window("chrome.exe", "Rust Docs - Google Chrome", ""));
    }

    #[test]
    fn redact_rects_scales_coordinates_and_paints_base_plus_hatch() {
        // Screen region: (100, 200) size 1000x500, scaled 0.5x to 500x250 image
        let mut img = solid_image(500, 250, 100, 200, 1000, 500, [240, 240, 240]);

        let rects = [
            // Inside image: maps to image x=[50..150), y=[25..75)
            ScreenRect::new(200, 250, 200, 100),
            // Completely outside image: must NOT be counted
            ScreenRect::new(2000, 2000, 100, 100),
            // Partially overlapping right edge: screen x=[1050..1200) -> image x=[475..500)
            ScreenRect::new(1050, 300, 150, 100),
        ];

        let masked = redact_rects_in_image(&mut img, &rects);
        assert_eq!(masked, 2);

        // Outside redacted region stays untouched
        assert_eq!(pixel_at(&img, 10, 10), [240, 240, 240]);
        assert_eq!(pixel_at(&img, 49, 25), [240, 240, 240]);

        // Inside first redacted region: base pixel and hatch pixel both present
        assert_eq!(pixel_at(&img, 50, 25), REDACT_BASE_RGB); // dx=0, dy=0 -> base
        assert_eq!(pixel_at(&img, 55, 25), REDACT_HATCH_RGB); // dx=5, dy=0 -> hatch

        let mut base_hits = 0usize;
        let mut hatch_hits = 0usize;
        for y in 25..75 {
            for x in 50..150 {
                let p = pixel_at(&img, x, y);
                if p == REDACT_BASE_RGB {
                    base_hits += 1;
                } else if p == REDACT_HATCH_RGB {
                    hatch_hits += 1;
                } else {
                    panic!("unexpected pixel {p:?} inside redacted rect at ({x}, {y})");
                }
            }
        }
        assert!(base_hits > hatch_hits && hatch_hits > 0);

        // Partially overlapping edge region is properly clipped and painted
        assert_eq!(pixel_at(&img, 475, 50), REDACT_BASE_RGB);
        assert_eq!(pixel_at(&img, 499, 99), REDACT_BASE_RGB);
        assert_eq!(pixel_at(&img, 474, 50), [240, 240, 240]);
    }

    #[test]
    fn redact_rects_masks_subpixel_password_field_at_least_one_pixel() {
        let mut img = solid_image(100, 100, 0, 0, 1000, 1000, [255, 255, 255]);
        let tiny = [ScreenRect::new(502, 502, 2, 2)];
        let masked = redact_rects_in_image(&mut img, &tiny);
        assert_eq!(masked, 1);
        assert_eq!(pixel_at(&img, 50, 50), REDACT_BASE_RGB);
    }

    #[test]
    fn redact_rects_supports_negative_multimonitor_origins() {
        // Left secondary monitor at x=[-1920..0), y=[0..1080), scaled 0.25x to 480x270
        let mut img = solid_image(480, 270, -1920, 0, 1920, 1080, [200, 200, 200]);
        let pwd_field = [ScreenRect::new(-1520, 400, 400, 80)]; // image x=[100..200), y=[100..120)
        assert_eq!(redact_rects_in_image(&mut img, &pwd_field), 1);
        assert_eq!(pixel_at(&img, 100, 100), REDACT_BASE_RGB);
        assert_eq!(pixel_at(&img, 99, 100), [200, 200, 200]);
        assert_eq!(pixel_at(&img, 200, 100), [200, 200, 200]);
    }
}
