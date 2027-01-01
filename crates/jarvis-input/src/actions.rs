use anyhow::{Result, bail};
use std::mem::size_of;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

/// Callback `(x, y, kind)` where `kind`: `0` = move, `1` = click, `2` = drag/grab.
pub type CursorHookFn = fn(i32, i32, u8);
/// Callback `set_transparent(bool)` invoked when a click targets the top Notch band (`y <= 110`)
/// so browser tabs behind the Notch are ALWAYS clickable without the Notch stealing the click!
pub type NotchDodgeHookFn = fn(bool);

static CURSOR_HOOK: AtomicUsize = AtomicUsize::new(0);
static NOTCH_DODGE_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Registers a global listener invoked immediately on synthetic mouse moves/clicks/drags
/// so the 120 Hz virtual cursor overlay animates every action with zero added latency.
pub fn set_cursor_hook(hook: CursorHookFn) {
    CURSOR_HOOK.store(hook as usize, Ordering::Release);
}

/// Registers a callback that temporarily makes the top Notch click-through whenever a synthetic
/// pointer action targets the top bezel zone (`y <= 110`, e.g. Opera/Chrome/Edge browser tabs).
pub fn set_notch_dodge_hook(hook: NotchDodgeHookFn) {
    NOTCH_DODGE_HOOK.store(hook as usize, Ordering::Release);
}

struct NotchDodgeGuard(bool);

impl NotchDodgeGuard {
    fn for_point(_x: i32, y: i32) -> Self {
        if y <= 110 {
            let raw = NOTCH_DODGE_HOOK.load(Ordering::Acquire);
            if raw != 0 {
                let f: NotchDodgeHookFn = unsafe { std::mem::transmute(raw) };
                f(true);
                thread::sleep(Duration::from_millis(8));
                return Self(true);
            }
        }
        Self(false)
    }
}

impl Drop for NotchDodgeGuard {
    fn drop(&mut self) {
        if self.0 {
            let raw = NOTCH_DODGE_HOOK.load(Ordering::Acquire);
            if raw != 0 {
                let f: NotchDodgeHookFn = unsafe { std::mem::transmute(raw) };
                f(false);
            }
        }
    }
}

#[inline]
fn notify_cursor(x: i32, y: i32, kind: u8) {
    let raw = CURSOR_HOOK.load(Ordering::Acquire);
    if raw != 0 {
        let f: CursorHookFn = unsafe { std::mem::transmute(raw) };
        f(x, y, kind);
    }
}

/// Animates the 120 Hz AI virtual cursor to `(x, y)` with a click ripple without touching the
/// physical Windows cursor (used when UIA `InvokePattern` succeeds with zero pointer warp).
pub fn notify_virtual_click(x: i32, y: i32) {
    notify_cursor(x, y, 1);
}
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW,
    SendInput, VIRTUAL_KEY, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_HOME, VK_INSERT, VK_LEFT,
    VK_LWIN, VK_NEXT, VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RWIN, VK_SHIFT,
    VK_TAB, VK_UP, VK_VOLUME_MUTE,
};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, WHEEL_DELTA,
};

/// Normalizes a physical screen coordinate `(x, y)` onto the Win32 `MOUSEEVENTF_ABSOLUTE |
/// MOUSEEVENTF_VIRTUALDESK` range `[0, 65535]` given virtual desktop origin `(vx, vy)`
/// and dimensions `(vw, vh)`.
pub fn normalize_virtual_coords(
    x: i32,
    y: i32,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> (i32, i32) {
    let norm_axis = |pos: i32, origin: i32, size: i32| -> i32 {
        if size <= 1 {
            return 0;
        }
        let rel = (pos as i64) - (origin as i64);
        if rel <= 0 {
            return 0;
        }
        if rel >= (size as i64) - 1 {
            return 65535;
        }
        // Pixel-center mapping keeps both win32k truncation and rounding aligned to `pos`.
        let scaled = (rel * 65536 + 32768) / (size as i64);
        scaled.clamp(0, 65535) as i32
    };

    (norm_axis(x, vx, vw), norm_axis(y, vy, vh))
}

fn current_virtual_desktop_metrics() -> (i32, i32, i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        (vx, vy, vw, vh)
    }
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_inputs(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        bail!(
            "SendInput injected {} of {} events (possibly blocked by UIPI or desktop lock)",
            sent,
            inputs.len()
        );
    }
    Ok(())
}

fn abs_move_input(x: i32, y: i32) -> INPUT {
    let (vx, vy, vw, vh) = current_virtual_desktop_metrics();
    let (nx, ny) = normalize_virtual_coords(x, y, vx, vy, vw, vh);
    mouse_input(
        nx,
        ny,
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )
}

/// Moves the mouse pointer to absolute virtual-desktop coordinates `(x, y)`.
pub fn move_mouse(x: i32, y: i32) -> Result<()> {
    send_inputs(&[abs_move_input(x, y)])
}

/// Returns the user's current physical Windows cursor position `(x, y)`.
pub fn get_physical_cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.ok().map(|()| (pt.x, pt.y))
}

/// Performs a native OS OLE drag-and-drop across same or different windows without touching the
/// clipboard: presses left button at `(from_x, from_y)`, nudges 10px to initiate drag, invokes
/// `on_mid_drag` (e.g. bringing target window forward), glides smoothly to `(to_x, to_y)`,
/// releases cleanly, and restores the user's physical cursor.
pub fn drag_drop_with_hook(
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    on_mid_drag: impl FnOnce(),
) -> Result<()> {
    let mut orig = POINT::default();
    let have_orig = unsafe { GetCursorPos(&mut orig) }.is_ok();

    notify_cursor(from_x, from_y, 2);
    send_inputs(&[abs_move_input(from_x, from_y), mouse_input(0, 0, 0, MOUSEEVENTF_LEFTDOWN)])?;
    thread::sleep(Duration::from_millis(60));
    // Nudge 10px so Explorer / Win32 OLE drag threshold triggers reliably.
    send_inputs(&[abs_move_input(from_x + 10, from_y + 4)])?;
    thread::sleep(Duration::from_millis(60));

    on_mid_drag();
    thread::sleep(Duration::from_millis(90));

    let steps = 16;
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let cx = (from_x as f64 + (to_x - from_x) as f64 * t).round() as i32;
        let cy = (from_y as f64 + (to_y - from_y) as f64 * t).round() as i32;
        notify_cursor(cx, cy, 2);
        send_inputs(&[abs_move_input(cx, cy)])?;
        thread::sleep(Duration::from_millis(8));
    }
    thread::sleep(Duration::from_millis(45));
    if have_orig {
        send_inputs(&[
            mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP),
            abs_move_input(orig.x, orig.y),
        ])?;
    } else {
        send_inputs(&[mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP)])?;
    }
    Ok(())
}

/// Performs an atomic sub-frame (~6 ms) primary left click at `(x, y)` and snaps the physical
/// Windows cursor straight back to the user's position in the same kernel `SendInput` batch, so
/// Electron/WebView/WinUI focus transitions register reliably while the user's pointer stays put.
pub fn click_at(x: i32, y: i32) -> Result<()> {
    click_button_at(x, y, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
}

/// Performs an atomic sub-frame right-click (context menu) at `(x, y)` and restores the user's
/// physical cursor immediately.
pub fn right_click_at(x: i32, y: i32) -> Result<()> {
    click_button_at(x, y, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
}

/// Performs an atomic sub-frame middle-click (e.g. open link in new tab / close tab) at `(x, y)`
/// and restores the user's physical cursor immediately.
pub fn middle_click_at(x: i32, y: i32) -> Result<()> {
    click_button_at(x, y, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP)
}

fn click_button_at(
    x: i32,
    y: i32,
    down_flag: MOUSE_EVENT_FLAGS,
    up_flag: MOUSE_EVENT_FLAGS,
) -> Result<()> {
    let _dodge = NotchDodgeGuard::for_point(x, y);
    let mut orig = POINT::default();
    let have_orig = unsafe { GetCursorPos(&mut orig) }.is_ok();
    let should_restore = have_orig && ((orig.x - x).abs() > 2 || (orig.y - y).abs() > 2);

    notify_cursor(x, y, 1);
    send_inputs(&[abs_move_input(x, y), mouse_input(0, 0, 0, down_flag)])?;
    thread::sleep(Duration::from_millis(6));
    if should_restore {
        send_inputs(&[mouse_input(0, 0, 0, up_flag), abs_move_input(orig.x, orig.y)])?;
    } else {
        send_inputs(&[mouse_input(0, 0, 0, up_flag)])?;
    }
    Ok(())
}

/// Moves the cursor to `(x, y)` and rests there so CSS `:hover` overlays (WhatsApp message action
/// chevrons, tooltips, dropdown menus) reveal cleanly for subsequent steps.
pub fn hover_at(x: i32, y: i32) -> Result<()> {
    notify_cursor(x, y, 0);
    move_mouse(x, y)?;
    thread::sleep(Duration::from_millis(35));
    Ok(())
}

/// Presses and holds a mouse button (`left|right|middle`) at `(x, y)` for `duration_ms`
/// (e.g. 800 ms Long Press buttons, charge attacks, radial menus), then releases cleanly and
/// restores the user's physical cursor.
pub fn hold_click_at(x: i32, y: i32, duration_ms: u64, button: &str) -> Result<()> {
    let (down_flag, up_flag) = match button.trim().to_ascii_lowercase().as_str() {
        "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
    };
    let mut orig = POINT::default();
    let have_orig = unsafe { GetCursorPos(&mut orig) }.is_ok();
    let should_restore = have_orig && ((orig.x - x).abs() > 2 || (orig.y - y).abs() > 2);

    notify_cursor(x, y, 2);
    send_inputs(&[abs_move_input(x, y), mouse_input(0, 0, 0, down_flag)])?;
    thread::sleep(Duration::from_millis(duration_ms.clamp(50, 15_000)));
    if should_restore {
        send_inputs(&[mouse_input(0, 0, 0, up_flag), abs_move_input(orig.x, orig.y)])?;
    } else {
        send_inputs(&[mouse_input(0, 0, 0, up_flag)])?;
    }
    Ok(())
}

/// Presses and holds a keyboard key/combo for `duration_ms` (e.g. ducking in Chrome Dino,
/// walking forward in games, push-to-talk keys), then releases in reverse order.
pub fn hold_key_combo(vks: &[u16], duration_ms: u64) -> Result<()> {
    if vks.is_empty() {
        return Ok(());
    }
    let downs: Vec<INPUT> = vks
        .iter()
        .map(|&vk| key_input(VIRTUAL_KEY(vk), 0, KEYBD_EVENT_FLAGS(0)))
        .collect();
    send_inputs(&downs)?;
    thread::sleep(Duration::from_millis(duration_ms.clamp(50, 15_000)));
    let ups: Vec<INPUT> = vks
        .iter()
        .rev()
        .map(|&vk| key_input(VIRTUAL_KEY(vk), 0, KEYEVENTF_KEYUP))
        .collect();
    send_inputs(&ups)?;
    Ok(())
}

/// Performs an atomic sub-frame double-click at `(x, y)` and restores the user's physical cursor.
pub fn double_click_at(x: i32, y: i32) -> Result<()> {
    let _dodge = NotchDodgeGuard::for_point(x, y);
    let mut orig = POINT::default();
    let have_orig = unsafe { GetCursorPos(&mut orig) }.is_ok();
    let should_restore = have_orig && ((orig.x - x).abs() > 2 || (orig.y - y).abs() > 2);

    notify_cursor(x, y, 1);
    send_inputs(&[
        abs_move_input(x, y),
        mouse_input(0, 0, 0, MOUSEEVENTF_LEFTDOWN),
    ])?;
    thread::sleep(Duration::from_millis(6));
    if should_restore {
        send_inputs(&[
            mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP),
            abs_move_input(orig.x, orig.y),
        ])?;
    } else {
        send_inputs(&[mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP)])?;
    }
    thread::sleep(Duration::from_millis(24));
    notify_cursor(x, y, 1);
    send_inputs(&[
        abs_move_input(x, y),
        mouse_input(0, 0, 0, MOUSEEVENTF_LEFTDOWN),
    ])?;
    thread::sleep(Duration::from_millis(6));
    if should_restore {
        send_inputs(&[
            mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP),
            abs_move_input(orig.x, orig.y),
        ])?;
    } else {
        send_inputs(&[mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP)])?;
    }
    Ok(())
}

/// Centripetal Catmull-Rom spline subdivision (`alpha = 0.5`): turns sparse LLM control points
/// into silky, organic, artist-grade micro-curves with **0 extra tokens** and zero overshoot.
///
/// Automatically preserves crisp 90-degree axis-aligned polygons (rectangles/boxes) and 2-point
/// straight lines so geometric shapes stay sharp while organic silhouettes curve smoothly.
pub fn catmull_rom_smooth(points: &[(i32, i32)], subdivisions: usize) -> Vec<(i32, i32)> {
    if points.len() < 3 || subdivisions <= 1 {
        return points.to_vec();
    }
    // Preserve crisp axis-aligned rectangles/boxes without rounding their corners.
    let all_axis_aligned = points
        .windows(2)
        .all(|w| (w[0].0 - w[1].0).abs() <= 2 || (w[0].1 - w[1].1).abs() <= 2);
    if all_axis_aligned && points.len() <= 6 {
        return points.to_vec();
    }

    let closed = {
        let first = points[0];
        let last = *points.last().unwrap();
        ((first.0 - last.0).abs() <= 4) && ((first.1 - last.1).abs() <= 4) && points.len() >= 4
    };

    let mut padded: Vec<(f64, f64)> = Vec::with_capacity(points.len() + 2);
    if closed {
        let prev = points[points.len() - 2];
        padded.push((prev.0 as f64, prev.1 as f64));
    } else {
        // Reflected virtual start tangent
        let p0 = points[0];
        let p1 = points[1];
        padded.push(((2 * p0.0 - p1.0) as f64, (2 * p0.1 - p1.1) as f64));
    }
    for &(x, y) in points {
        padded.push((x as f64, y as f64));
    }
    if closed {
        let next = points[1];
        padded.push((next.0 as f64, next.1 as f64));
    } else {
        let pn = points[points.len() - 1];
        let pn1 = points[points.len() - 2];
        padded.push(((2 * pn.0 - pn1.0) as f64, (2 * pn.1 - pn1.1) as f64));
    }

    let mut out: Vec<(i32, i32)> = Vec::with_capacity(points.len() * subdivisions);
    for i in 1..(padded.len() - 2) {
        let p0 = padded[i - 1];
        let p1 = padded[i];
        let p2 = padded[i + 1];
        let p3 = padded[i + 2];

        let dist_alpha = |a: (f64, f64), b: (f64, f64)| -> f64 {
            let d = (b.0 - a.0).hypot(b.1 - a.1);
            d.max(1e-3).sqrt() // alpha = 0.5 (centripetal: no cusps or overshoot!)
        };
        let t0 = 0.0;
        let t1 = t0 + dist_alpha(p0, p1);
        let t2 = t1 + dist_alpha(p1, p2);
        let t3 = t2 + dist_alpha(p2, p3);

        for s in 0..subdivisions {
            let t = t1 + (t2 - t1) * (s as f64 / subdivisions as f64);
            let lerp = |a: (f64, f64), b: (f64, f64), ta: f64, tb: f64| -> (f64, f64) {
                let den = (tb - ta).max(1e-6);
                let wa = (tb - t) / den;
                let wb = (t - ta) / den;
                (wa * a.0 + wb * b.0, wa * a.1 + wb * b.1)
            };
            let a1 = lerp(p0, p1, t0, t1);
            let a2 = lerp(p1, p2, t1, t2);
            let a3 = lerp(p2, p3, t2, t3);
            let b1 = lerp(a1, a2, t0, t2);
            let b2 = lerp(a2, a3, t1, t3);
            let c = lerp(b1, b2, t1, t2);
            let pt = (c.0.round() as i32, c.1.round() as i32);
            if out.last().copied() != Some(pt) {
                out.push(pt);
            }
        }
    }
    if let Some(&last) = points.last()
        && out.last().copied() != Some(last)
    {
        out.push(last);
    }
    out
}

/// Smoothly drags with the primary mouse button held down along a polyline of screen points
/// (automatically applying Centripetal Catmull-Rom curve smoothing for multi-point organic strokes)
/// and restores the user's real cursor position immediately after release.
pub fn drag_path(points: &[(i32, i32)], step_delay_ms: u64) -> Result<()> {
    drag_path_smooth(points, step_delay_ms, true)
}

pub fn drag_path_smooth(points: &[(i32, i32)], step_delay_ms: u64, smooth: bool) -> Result<()> {
    if points.len() < 2 {
        return Ok(());
    }
    let curve_pts: Vec<(i32, i32)> = if smooth && points.len() >= 3 {
        catmull_rom_smooth(points, 6)
    } else {
        points.to_vec()
    };

    let mut orig = POINT::default();
    let have_orig = unsafe { GetCursorPos(&mut orig) }.is_ok();

    let is_ui_drag = points.len() == 2;
    let delay = Duration::from_millis(if is_ui_drag {
        step_delay_ms.max(9).clamp(9, 40)
    } else {
        step_delay_ms.clamp(2, 40)
    });
    let (sx, sy) = curve_pts[0];
    notify_cursor(sx, sy, 2);
    move_mouse(sx, sy)?;
    thread::sleep(Duration::from_millis(if is_ui_drag { 25 } else { 8 }));
    send_inputs(&[mouse_input(0, 0, 0, MOUSEEVENTF_LEFTDOWN)])?;
    // Electron / React DnD (Discord server rail, browser tabs, sliders) requires a ~140ms hold
    // after mouse-down before moving so the drag gesture actually latches!
    thread::sleep(Duration::from_millis(if is_ui_drag { 140 } else { 6 }));

    let res = (|| -> Result<()> {
        for pair in curve_pts.windows(2) {
            let (x0, y0) = pair[0];
            let (x1, y1) = pair[1];
            let dist = (((x1 - x0) as f32).hypot((y1 - y0) as f32)).max(1.0);
            let steps = ((dist / 8.0).ceil() as usize).clamp(1, 32);
            for s in 1..=steps {
                let t = s as f32 / steps as f32;
                let ix = (x0 as f32 + (x1 - x0) as f32 * t).round() as i32;
                let iy = (y0 as f32 + (y1 - y0) as f32 * t).round() as i32;
                move_mouse(ix, iy)?;
                if s == steps || s % 4 == 0 {
                    notify_cursor(ix, iy, 2);
                }
                thread::sleep(delay);
            }
        }
        if is_ui_drag {
            thread::sleep(Duration::from_millis(80));
        }
        Ok(())
    })();

    if have_orig {
        let _ = send_inputs(&[
            mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP),
            abs_move_input(orig.x, orig.y),
        ]);
    } else {
        let _ = send_inputs(&[mouse_input(0, 0, 0, MOUSEEVENTF_LEFTUP)]);
    }
    res
}

/// Scrolls the mouse wheel vertically by `delta_notches` (`< 0` scrolls down, `> 0` scrolls up).
pub fn scroll_vertical(delta_notches: i32) -> Result<()> {
    if delta_notches == 0 {
        return Ok(());
    }
    let wheel_amount = delta_notches.saturating_mul(WHEEL_DELTA as i32) as u32;
    let ev = mouse_input(0, 0, wheel_amount, MOUSEEVENTF_WHEEL);
    send_inputs(&[ev])
}

/// Scrolls vertically inside a specific scrollable pane/coordinate `(x, y)` (e.g. WhatsApp chat
/// list vs message area, split panes) and restores the user's physical cursor atomically.
pub fn scroll_at(x: i32, y: i32, delta_notches: i32) -> Result<()> {
    if delta_notches == 0 {
        return Ok(());
    }
    let mut orig = POINT::default();
    let have_orig = unsafe { GetCursorPos(&mut orig) }.is_ok();
    let should_restore = have_orig && ((orig.x - x).abs() > 2 || (orig.y - y).abs() > 2);
    let wheel_amount = delta_notches.saturating_mul(WHEEL_DELTA as i32) as u32;

    notify_cursor(x, y, 0);
    // Electron/Chromium apps (Antigravity, Discord, Opera) drop WM_MOUSEWHEEL when batched
    // in the same 0ms SendInput call as cursor move + restore; settle cursor 15ms first!
    send_inputs(&[abs_move_input(x, y)])?;
    thread::sleep(Duration::from_millis(15));
    send_inputs(&[mouse_input(0, 0, wheel_amount, MOUSEEVENTF_WHEEL)])?;
    if should_restore {
        thread::sleep(Duration::from_millis(8));
        let _ = send_inputs(&[abs_move_input(orig.x, orig.y)]);
    }
    Ok(())
}

/// Types arbitrary Unicode text (Azerbaijani, Turkish, Russian, English, emoji) using
/// Win32 `KEYEVENTF_UNICODE` UTF-16 code units with gentle per-character pacing so Win11 XAML
/// controls (like Notepad) never drop or repeat non-ASCII characters.
pub fn type_unicode(text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }

    let char_count = text.chars().count();
    let pace_ms = if char_count <= 120 { 4 } else { 3 };
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            send_combo(&[VK_RETURN.0])?;
            thread::sleep(Duration::from_millis(8));
            continue;
        }
        if ch == '\n' {
            send_combo(&[VK_RETURN.0])?;
            thread::sleep(Duration::from_millis(8));
            continue;
        }

        let mut utf16 = [0u16; 2];
        let mut pair = Vec::with_capacity(4);
        for unit in ch.encode_utf16(&mut utf16).iter().copied() {
            pair.push(key_input(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE));
            pair.push(key_input(
                VIRTUAL_KEY(0),
                unit,
                KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
            ));
        }
        send_inputs(&pair)?;
        if pace_ms > 0 {
            thread::sleep(Duration::from_millis(pace_ms));
        }
    }

    Ok(())
}

#[inline]
fn vk_to_scancode(vk: u16) -> u16 {
    unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 }
}

fn is_extended_vk(vk: u16) -> bool {
    let key = VIRTUAL_KEY(vk);
    matches!(
        key,
        VK_INSERT
            | VK_DELETE
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_LEFT
            | VK_UP
            | VK_RIGHT
            | VK_DOWN
            | VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    )
}

/// Presses every virtual key in `vks` in order (modifiers first, trigger key last) using real
/// hardware scan codes (`MapVirtualKeyW`) and physical hold timing so both Win11 XAML apps
/// (`Ctrl+V` in Notepad) and browser/native games (`2048` arrow/WASD keys) receive every event.
pub fn send_combo(vks: &[u16]) -> Result<()> {
    if vks.is_empty() {
        return Ok(());
    }

    let make_ev = |vk: u16, up: bool| -> INPUT {
        let mut flags = if up {
            KEYEVENTF_KEYUP
        } else {
            KEYBD_EVENT_FLAGS(0)
        };
        if is_extended_vk(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        key_input(VIRTUAL_KEY(vk), vk_to_scancode(vk), flags)
    };

    if vks.len() == 1 {
        let vk = vks[0];
        send_inputs(&[make_ev(vk, false)])?;
        thread::sleep(Duration::from_millis(22));
        send_inputs(&[make_ev(vk, true)])?;
        return Ok(());
    }

    let (modifiers, trigger) = vks.split_at(vks.len() - 1);
    let trig_vk = trigger[0];

    let mod_downs: Vec<INPUT> = modifiers.iter().map(|&vk| make_ev(vk, false)).collect();
    send_inputs(&mod_downs)?;
    thread::sleep(Duration::from_millis(16));

    let res = (|| -> Result<()> {
        send_inputs(&[make_ev(trig_vk, false)])?;
        thread::sleep(Duration::from_millis(22));
        send_inputs(&[make_ev(trig_vk, true)])?;
        thread::sleep(Duration::from_millis(12));
        Ok(())
    })();

    let mod_ups: Vec<INPUT> = modifiers.iter().rev().map(|&vk| make_ev(vk, true)).collect();
    let _ = send_inputs(&mod_ups);
    res
}

/// Executes a named Tier-0/Tier-1 quick action (`"scroll_down"`, `"scroll_up"`,
/// `"next_tab"`, `"prev_tab"`, `"close_tab"`, `"mute_audio"`).
///
/// Returns `Ok(true)` if the action name was recognized and executed, or `Ok(false)` otherwise.
pub fn execute_quick_action(action: &str) -> Result<bool> {
    match action.trim().to_ascii_lowercase().as_str() {
        "scroll_down" => {
            scroll_vertical(-9)?;
            Ok(true)
        }
        "scroll_up" => {
            scroll_vertical(9)?;
            Ok(true)
        }
        "next_tab" => {
            send_combo(&[VK_CONTROL.0, VK_TAB.0])?;
            Ok(true)
        }
        "prev_tab" => {
            send_combo(&[VK_CONTROL.0, VK_SHIFT.0, VK_TAB.0])?;
            Ok(true)
        }
        "close_tab" => {
            send_combo(&[VK_CONTROL.0, b'W' as u16])?;
            Ok(true)
        }
        "mute_audio" => {
            send_combo(&[VK_VOLUME_MUTE.0])?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_single_monitor_corners_and_center() {
        assert_eq!(normalize_virtual_coords(0, 0, 0, 0, 1920, 1080), (0, 0));
        assert_eq!(
            normalize_virtual_coords(1919, 1079, 0, 0, 1920, 1080),
            (65535, 65535)
        );

        let (cx, cy) = normalize_virtual_coords(960, 540, 0, 0, 1920, 1080);
        // Round-trip back to pixel space under Win32 scaling
        assert_eq!((cx as i64 * 1920) / 65536, 960);
        assert_eq!((cy as i64 * 1080) / 65536, 540);
    }

    #[test]
    fn normalize_multi_monitor_with_negative_left_screen() {
        // Left monitor: [-1920, 0), Primary monitor: [0, 1920), Total virtual width = 3840.
        assert_eq!(
            normalize_virtual_coords(-1920, 0, -1920, 0, 3840, 1080),
            (0, 0)
        );
        assert_eq!(
            normalize_virtual_coords(1919, 1079, -1920, 0, 3840, 1080),
            (65535, 65535)
        );

        // Primary monitor origin (0, 540) lies at the horizontal midpoint of the virtual desktop.
        let (nx, ny) = normalize_virtual_coords(0, 540, -1920, 0, 3840, 1080);
        assert_eq!(-1920 + (nx as i64 * 3840) / 65536, 0);
        assert_eq!((ny as i64 * 1080) / 65536, 540);
    }

    #[test]
    fn normalize_clamps_out_of_bounds_and_degenerate_sizes() {
        assert_eq!(normalize_virtual_coords(-500, -200, 0, 0, 1920, 1080), (0, 0));
        assert_eq!(
            normalize_virtual_coords(9999, 9999, 0, 0, 1920, 1080),
            (65535, 65535)
        );
        assert_eq!(normalize_virtual_coords(100, 100, 0, 0, 0, 0), (0, 0));
        assert_eq!(normalize_virtual_coords(100, 100, 0, 0, 1, 1), (0, 0));
    }

    #[test]
    fn unknown_quick_action_returns_false_without_injecting() {
        assert!(!execute_quick_action("not_a_real_action").unwrap());
        assert!(!execute_quick_action("").unwrap());
    }

    #[test]
    fn catmull_rom_smooths_organic_curves_and_keeps_rectangles_sharp() {
        let curve = [(100, 100), (150, 80), (200, 110), (240, 170)];
        let smoothed = catmull_rom_smooth(&curve, 6);
        assert!(smoothed.len() > curve.len() * 3);
        assert_eq!(smoothed.first().copied(), Some((100, 100)));
        assert_eq!(smoothed.last().copied(), Some((240, 170)));

        // Axis-aligned rectangle corners remain sharp (not rounded into ovals).
        let rect = [(100, 100), (300, 100), (300, 200), (100, 200), (100, 100)];
        assert_eq!(catmull_rom_smooth(&rect, 6), rect.to_vec());
    }
}
