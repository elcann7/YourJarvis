use anyhow::{Context, Result};
use parking_lot::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering,
};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Instant;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_F1, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9,
    VK_F10, VK_F11, VK_F12, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MENU, VK_RCONTROL, VK_RMENU,
    VK_RSHIFT, VK_SHIFT, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetMessageW, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED, LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSG,
    MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT,
    WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_XBUTTONDOWN,
};

/// Default physical mouse displacement (in pixels) required to count as intentional user movement.
pub const DEFAULT_MOUSE_JITTER_PX: i32 = 18;

static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();

#[inline]
fn monotonic_ms() -> u64 {
    let origin = MONOTONIC_EPOCH.get_or_init(Instant::now);
    // Offset by +1 so 0 remains the sentinel for "no physical human input observed yet".
    (origin.elapsed().as_millis() as u64).saturating_add(1)
}

/// Lock-free state shared with the Win32 low-level hook callbacks.
///
/// Using pure atomics ensures hook callbacks never block or allocate, avoiding Windows'
/// `LowLevelHooksTimeout` penalty.
struct HookAtomics {
    yielded: AtomicBool,
    agent_acting: AtomicBool,
    last_human_tick_ms: AtomicU64,
    anchor_set: AtomicBool,
    anchor_x: AtomicI32,
    anchor_y: AtomicI32,
    jitter_threshold_sq: AtomicI64,
}

impl HookAtomics {
    const fn new() -> Self {
        let t = DEFAULT_MOUSE_JITTER_PX as i64;
        Self {
            yielded: AtomicBool::new(false),
            agent_acting: AtomicBool::new(false),
            last_human_tick_ms: AtomicU64::new(0),
            anchor_set: AtomicBool::new(false),
            anchor_x: AtomicI32::new(0),
            anchor_y: AtomicI32::new(0),
            jitter_threshold_sq: AtomicI64::new(t * t),
        }
    }

    fn reset_yield(&self) {
        self.yielded.store(false, Ordering::Release);
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_ok() {
            self.anchor_x.store(pt.x, Ordering::Relaxed);
            self.anchor_y.store(pt.y, Ordering::Relaxed);
            self.anchor_set.store(true, Ordering::Release);
        } else {
            self.anchor_set.store(false, Ordering::Release);
        }
    }

    fn mark_human_input(&self) {
        let now = monotonic_ms();
        self.last_human_tick_ms.store(now, Ordering::Release);
        // Benson-grade Scoped UserYield: ONLY flag a mouse/keyboard takeover when the agent
        // is actively performing physical desktop input (never while thinking, answering,
        // opening apps/URLs, animating, or running hidden shell commands!).
        if self.agent_acting.load(Ordering::Acquire) {
            self.yielded.store(true, Ordering::Release);
        }
    }
}

static HOOK_STATE: HookAtomics = HookAtomics::new();

#[inline]
pub(crate) fn is_injected_mouse(flags: u32) -> bool {
    (flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)) != 0
}

#[inline]
pub(crate) fn is_injected_keyboard(flags: u32) -> bool {
    (flags & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0)) != 0
}

const MOD_MASK_ALT: u8 = 1;
const MOD_MASK_CTRL: u8 = 2;
const MOD_MASK_SHIFT: u8 = 4;

// Configured Voice hotkey + Notch Drawer hotkey (`Alt+Shift+K`) excluded from UserYield so
// pressing Push-to-Talk (`F8`, `F9`, `Alt+Shift+J`, etc.) while the agent is working NEVER
// triggers a false "Paused — resumes 1.2s after you stop" pause!
static IGNORED_VOICE_VK: AtomicU16 = AtomicU16::new(b'J' as u16);
static IGNORED_VOICE_MODS: AtomicU8 = AtomicU8::new(MOD_MASK_ALT | MOD_MASK_SHIFT);
static IGNORED_NOTCH_VK: AtomicU16 = AtomicU16::new(b'K' as u16);
static IGNORED_NOTCH_MODS: AtomicU8 = AtomicU8::new(MOD_MASK_ALT | MOD_MASK_SHIFT);

fn parse_yield_hotkey_spec(spec: &str) -> Option<(u8, u16)> {
    let mut mods = 0u8;
    let mut vk: Option<u16> = None;
    for raw in spec.split('+') {
        let tok = raw.trim().to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        match tok.as_str() {
            "alt" | "option" => mods |= MOD_MASK_ALT,
            "ctrl" | "control" => mods |= MOD_MASK_CTRL,
            "shift" => mods |= MOD_MASK_SHIFT,
            "space" => vk = Some(VK_SPACE.0),
            "f1" => vk = Some(VK_F1.0),
            "f2" => vk = Some(VK_F2.0),
            "f3" => vk = Some(VK_F3.0),
            "f4" => vk = Some(VK_F4.0),
            "f5" => vk = Some(VK_F5.0),
            "f6" => vk = Some(VK_F6.0),
            "f7" => vk = Some(VK_F7.0),
            "f8" => vk = Some(VK_F8.0),
            "f9" => vk = Some(VK_F9.0),
            "f10" => vk = Some(VK_F10.0),
            "f11" => vk = Some(VK_F11.0),
            "f12" => vk = Some(VK_F12.0),
            single if single.len() == 1 => {
                let b = single.as_bytes()[0];
                if b.is_ascii_alphanumeric() {
                    vk = Some(b.to_ascii_uppercase() as u16);
                } else {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some((mods, vk?))
}

/// Registers the user's configured voice toggle / Push-to-Talk hotkey so pressing it while
/// YourJarvis is executing never triggers `UserYield` pause.
pub fn set_ignored_voice_hotkey(spec: &str) {
    if let Some((mods, vk)) = parse_yield_hotkey_spec(spec) {
        IGNORED_VOICE_VK.store(vk, Ordering::Release);
        IGNORED_VOICE_MODS.store(mods, Ordering::Release);
    }
}

#[inline]
fn current_mod_mask() -> u8 {
    let mut m = 0u8;
    unsafe {
        if (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0 {
            m |= MOD_MASK_ALT;
        }
        if (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 {
            m |= MOD_MASK_CTRL;
        }
        if (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 {
            m |= MOD_MASK_SHIFT;
        }
    }
    m
}

#[inline]
pub(crate) fn is_ignored_yield_key_with_mods(vk: u16, active_mods: u8) -> bool {
    let key = windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(vk);
    if matches!(
        key,
        VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
            | VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
    ) {
        return true;
    }

    let voice_vk = IGNORED_VOICE_VK.load(Ordering::Acquire);
    let voice_mods = IGNORED_VOICE_MODS.load(Ordering::Acquire);
    if voice_vk != 0 && vk == voice_vk && (voice_mods == 0 || (active_mods & voice_mods) == voice_mods)
    {
        return true;
    }

    let notch_vk = IGNORED_NOTCH_VK.load(Ordering::Acquire);
    let notch_mods = IGNORED_NOTCH_MODS.load(Ordering::Acquire);
    if notch_vk != 0 && vk == notch_vk && (notch_mods == 0 || (active_mods & notch_mods) == notch_mods)
    {
        return true;
    }

    false
}

#[inline]
pub(crate) fn is_ignored_yield_key(vk: u16) -> bool {
    is_ignored_yield_key_with_mods(vk, current_mod_mask())
}

#[inline]
pub(crate) fn exceeds_jitter_sq(anchor: (i32, i32), current: (i32, i32), threshold_sq: i64) -> bool {
    let dx = (current.0 as i64) - (anchor.0 as i64);
    let dy = (current.1 as i64) - (anchor.1 as i64);
    dx * dx + dy * dy >= threshold_sq
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if is_injected_mouse(info.flags) {
            // Keep anchor synchronized with synthetic pointer moves so a 1px hardware sensor
            // micro-jitter right after a synthetic click never falsely triggers UserYield.
            HOOK_STATE.anchor_x.store(info.pt.x, Ordering::Relaxed);
            HOOK_STATE.anchor_y.store(info.pt.y, Ordering::Relaxed);
            HOOK_STATE.anchor_set.store(true, Ordering::Release);
        } else {
            let msg = wparam.0 as u32;
            match msg {
                WM_MOUSEMOVE => {
                    if !HOOK_STATE.anchor_set.load(Ordering::Acquire) {
                        HOOK_STATE.anchor_x.store(info.pt.x, Ordering::Relaxed);
                        HOOK_STATE.anchor_y.store(info.pt.y, Ordering::Relaxed);
                        HOOK_STATE.anchor_set.store(true, Ordering::Release);
                    } else {
                        let ax = HOOK_STATE.anchor_x.load(Ordering::Relaxed);
                        let ay = HOOK_STATE.anchor_y.load(Ordering::Relaxed);
                        let thresh_sq = HOOK_STATE.jitter_threshold_sq.load(Ordering::Relaxed);
                        if exceeds_jitter_sq((ax, ay), (info.pt.x, info.pt.y), thresh_sq) {
                            HOOK_STATE.anchor_x.store(info.pt.x, Ordering::Relaxed);
                            HOOK_STATE.anchor_y.store(info.pt.y, Ordering::Relaxed);
                            HOOK_STATE.mark_human_input();
                        }
                    }
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                    HOOK_STATE.anchor_x.store(info.pt.x, Ordering::Relaxed);
                    HOOK_STATE.anchor_y.store(info.pt.y, Ordering::Relaxed);
                    HOOK_STATE.anchor_set.store(true, Ordering::Release);
                    HOOK_STATE.mark_human_input();
                }
                _ => {}
            }
        }
    }

    unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) }
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && lparam.0 != 0 {
        let msg = wparam.0 as u32;
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if !is_injected_keyboard(info.flags.0) && !is_ignored_yield_key(info.vkCode as u16) {
                HOOK_STATE.mark_human_input();
            }
        }
    }

    unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) }
}

/// Monitors physical mouse and keyboard input via Win32 `WH_MOUSE_LL` and `WH_KEYBOARD_LL`
/// hooks while ignoring synthetic injected events, allowing automation to yield immediately
/// when the human takes control.
pub struct UserYieldMonitor {
    thread_id: AtomicU32,
    shut_down: AtomicBool,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl UserYieldMonitor {
    /// Convenience alias for [`Self::start`].
    pub fn new() -> Result<Self> {
        Self::start()
    }

    /// Starts the background Win32 hook thread with the default 14 px jitter threshold.
    pub fn start() -> Result<Self> {
        Self::with_jitter_threshold(DEFAULT_MOUSE_JITTER_PX)
    }

    /// Starts the background Win32 hook thread with a custom mouse jitter threshold in pixels.
    pub fn with_jitter_threshold(jitter_px: i32) -> Result<Self> {
        // Pre-initialize the monotonic epoch before installing hooks so callbacks only read.
        let _ = MONOTONIC_EPOCH.get_or_init(Instant::now);

        let clamped = jitter_px.max(1) as i64;
        HOOK_STATE
            .jitter_threshold_sq
            .store(clamped * clamped, Ordering::Release);
        HOOK_STATE.reset_yield();

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32>>(1);

        let handle = thread::Builder::new()
            .name("jarvis-user-yield".into())
            .spawn(move || {
                let tid = unsafe { GetCurrentThreadId() };

                // Force creation of this thread's message queue before installing hooks
                // so PostThreadMessageW(WM_QUIT) from shutdown() can never race.
                let mut init_msg = MSG::default();
                unsafe {
                    let _ = PeekMessageW(&mut init_msg, HWND::default(), 0, 0, PM_NOREMOVE);
                }

                let mouse_hook = match unsafe {
                    SetWindowsHookExW(
                        WH_MOUSE_LL,
                        Some(low_level_mouse_proc),
                        HINSTANCE::default(),
                        0,
                    )
                } {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::Error::from(e)
                            .context("Failed to install WH_MOUSE_LL hook")));
                        return;
                    }
                };

                let kb_hook = match unsafe {
                    SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(low_level_keyboard_proc),
                        HINSTANCE::default(),
                        0,
                    )
                } {
                    Ok(h) => h,
                    Err(e) => {
                        unsafe {
                            let _ = UnhookWindowsHookEx(mouse_hook);
                        }
                        let _ = ready_tx.send(Err(anyhow::Error::from(e)
                            .context("Failed to install WH_KEYBOARD_LL hook")));
                        return;
                    }
                };

                let _ = ready_tx.send(Ok(tid));

                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) }.0 > 0 {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                unsafe {
                    let _ = UnhookWindowsHookEx(kb_hook);
                    let _ = UnhookWindowsHookEx(mouse_hook);
                }
            })
            .context("Failed to spawn jarvis-user-yield hook thread")?;

        let tid = match ready_rx.recv() {
            Ok(Ok(tid)) => tid,
            Ok(Err(e)) => {
                let _ = handle.join();
                return Err(e);
            }
            Err(_) => {
                let _ = handle.join();
                anyhow::bail!("UserYieldMonitor hook thread terminated before initialization");
            }
        };

        tracing::debug!(thread_id = tid, jitter_px = clamped, "UserYieldMonitor started");

        Ok(Self {
            thread_id: AtomicU32::new(tid),
            shut_down: AtomicBool::new(false),
            join_handle: Mutex::new(Some(handle)),
        })
    }

    /// Returns `true` if physical human input has been detected since startup or the last
    /// [`Self::reset_yield`] call.
    pub fn is_yielded(&self) -> bool {
        HOOK_STATE.yielded.load(Ordering::Acquire)
    }

    /// Returns milliseconds elapsed since the most recent physical human input event,
    /// or `u64::MAX` if no physical input has been observed yet.
    pub fn last_human_input_ms_ago(&self) -> u64 {
        let last = HOOK_STATE.last_human_tick_ms.load(Ordering::Acquire);
        if last == 0 {
            return u64::MAX;
        }
        monotonic_ms().saturating_sub(last)
    }

    /// Clears the yielded flag and re-anchors the cursor position to the current pointer location.
    pub fn reset_yield(&self) {
        HOOK_STATE.reset_yield();
    }

    /// Sets whether the agent is currently performing physical mouse/keyboard input.
    /// When `false`, human mouse movement never triggers `UserYield`.
    pub fn set_agent_acting(&self, acting: bool) {
        if acting {
            HOOK_STATE.reset_yield();
        }
        HOOK_STATE.agent_acting.store(acting, Ordering::Release);
    }

    /// RAII guard that arms `UserYield` ONLY for the duration of a physical input step
    /// and disarms it immediately on drop.
    pub fn begin_agent_acting(&self) -> AgentActingGuard {
        self.set_agent_acting(true);
        AgentActingGuard
    }

    /// Signals the Win32 hook thread to exit, unhooks `WH_MOUSE_LL`/`WH_KEYBOARD_LL`,
    /// and waits for the thread to finish cleanly. Safe to call multiple times.
    pub fn shutdown(&self) {
        if self.shut_down.swap(true, Ordering::AcqRel) {
            return;
        }

        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }

        if let Some(handle) = self.join_handle.lock().take() {
            let _ = handle.join();
        }
        tracing::debug!(thread_id = tid, "UserYieldMonitor shut down cleanly");
    }
}

/// RAII guard returned by [`UserYieldMonitor::begin_agent_acting`].
pub struct AgentActingGuard;

impl Drop for AgentActingGuard {
    fn drop(&mut self) {
        HOOK_STATE.agent_acting.store(false, Ordering::Release);
    }
}

impl Drop for UserYieldMonitor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_threshold_checks_euclidean_distance() {
        let thresh_sq = (DEFAULT_MOUSE_JITTER_PX as i64).pow(2); // 324
        assert!(!exceeds_jitter_sq((100, 100), (100, 100), thresh_sq));
        assert!(!exceeds_jitter_sq((100, 100), (117, 100), thresh_sq));
        assert!(!exceeds_jitter_sq((100, 100), (112, 112), thresh_sq)); // 144+144 = 288 < 324
        assert!(exceeds_jitter_sq((100, 100), (118, 100), thresh_sq)); // 324 >= 324
        assert!(exceeds_jitter_sq((100, 100), (113, 113), thresh_sq)); // 338 >= 324
        assert!(exceeds_jitter_sq((100, 100), (82, 100), thresh_sq));
    }

    #[test]
    fn injected_flags_and_ignored_modifiers_work() {
        assert!(is_injected_mouse(LLMHF_INJECTED));
        assert!(is_injected_mouse(LLMHF_LOWER_IL_INJECTED));
        assert!(!is_injected_mouse(0));

        assert!(is_injected_keyboard(LLKHF_INJECTED.0));
        assert!(is_injected_keyboard(LLKHF_LOWER_IL_INJECTED.0));
        assert!(!is_injected_keyboard(0));

        assert!(is_ignored_yield_key_with_mods(VK_SHIFT.0, 0));
        assert!(is_ignored_yield_key_with_mods(VK_LSHIFT.0, 0));
        assert!(is_ignored_yield_key_with_mods(VK_RSHIFT.0, 0));
        assert!(is_ignored_yield_key_with_mods(VK_MENU.0, 0));
        assert!(is_ignored_yield_key_with_mods(VK_LMENU.0, 0));
        assert!(is_ignored_yield_key_with_mods(VK_RMENU.0, 0));
        assert!(is_ignored_yield_key_with_mods(VK_CONTROL.0, 0));

        // Pressing F8 Push-to-Talk must NOT trigger UserYield.
        set_ignored_voice_hotkey("F8");
        assert!(is_ignored_yield_key_with_mods(VK_F8.0, 0));
        assert!(!is_ignored_yield_key_with_mods(VK_F9.0, 0));

        // Modifier-chord hotkeys ignore only when the chord modifiers are held.
        set_ignored_voice_hotkey("Alt+Shift+J");
        assert!(is_ignored_yield_key_with_mods(
            b'J' as u16,
            MOD_MASK_ALT | MOD_MASK_SHIFT
        ));
        assert!(!is_ignored_yield_key_with_mods(b'J' as u16, 0));

        // Notch drawer shortcut Alt+Shift+K is also excluded.
        assert!(is_ignored_yield_key_with_mods(
            b'K' as u16,
            MOD_MASK_ALT | MOD_MASK_SHIFT
        ));
        assert!(!is_ignored_yield_key_with_mods(b'K' as u16, 0));

        assert!(!is_ignored_yield_key_with_mods(b'A' as u16, 0));
        assert!(!is_ignored_yield_key_with_mods(
            windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE.0,
            0
        ));
    }

    #[test]
    fn monitor_starts_resets_and_shuts_down_cleanly() {
        let monitor = UserYieldMonitor::start().expect("hooks should install in desktop session");
        assert!(!monitor.is_yielded());
        monitor.reset_yield();
        assert!(!monitor.is_yielded());
        monitor.shutdown();
        // Second shutdown is a safe no-op.
        monitor.shutdown();
    }
}
