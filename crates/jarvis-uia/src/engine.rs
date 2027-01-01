use crate::types::{UiElement, UiRect, UiSnapshot};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::time::Instant;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, POINT, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationInvokePattern, IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
    TreeScope_Element, TreeScope_Subtree, UIA_AppBarControlTypeId, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId, UIA_CONTROLTYPE_ID,
    UIA_CalendarControlTypeId, UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId,
    UIA_ControlTypePropertyId, UIA_CustomControlTypeId, UIA_DataGridControlTypeId,
    UIA_DataItemControlTypeId, UIA_DocumentControlTypeId, UIA_EditControlTypeId,
    UIA_GroupControlTypeId, UIA_HasKeyboardFocusPropertyId, UIA_HeaderControlTypeId,
    UIA_HeaderItemControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId,
    UIA_InvokePatternId, UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId,
    UIA_IsPasswordPropertyId, UIA_ListControlTypeId, UIA_ListItemControlTypeId,
    UIA_MenuBarControlTypeId, UIA_MenuControlTypeId, UIA_MenuItemControlTypeId,
    UIA_NamePropertyId, UIA_PaneControlTypeId, UIA_ProgressBarControlTypeId,
    UIA_RadioButtonControlTypeId, UIA_ScrollBarControlTypeId, UIA_SelectionItemPatternId,
    UIA_SemanticZoomControlTypeId, UIA_SeparatorControlTypeId, UIA_SliderControlTypeId,
    UIA_SpinnerControlTypeId, UIA_SplitButtonControlTypeId, UIA_StatusBarControlTypeId,
    UIA_TabControlTypeId, UIA_TabItemControlTypeId, UIA_TableControlTypeId,
    UIA_TextControlTypeId, UIA_ThumbControlTypeId, UIA_TitleBarControlTypeId,
    UIA_TogglePatternId, UIA_ToolBarControlTypeId, UIA_ToolTipControlTypeId,
    UIA_TreeControlTypeId, UIA_TreeItemControlTypeId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
};
use windows_core::PWSTR;

/// RAII guard for COM initialization on the current thread.
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_mta() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread is already initialized in STA (e.g. UI thread); UIA still works,
            // and we must NOT call CoUninitialize on drop.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(windows_core::Error::from(hr)).context("CoInitializeEx(COINIT_MULTITHREADED) failed")
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// RAII guard for Win32 `HANDLE`.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Captures a cached UI Automation snapshot of the current foreground window.
///
/// Walks the cached Control View subtree efficiently in breadth-first order up to
/// `max_elements`, skipping offscreen or empty non-interactive nodes while still
/// collecting `password_rects` for any visible password element.
pub fn capture_foreground_snapshot(max_elements: usize) -> Result<UiSnapshot> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        bail!("No active foreground window available");
    }
    capture_window_snapshot(hwnd.0 as isize, max_elements)
}

/// Captures a cached UI Automation snapshot of a specific Win32 `hwnd` (or falls back to
/// `GetForegroundWindow()` if `target_hwnd == 0`). Rejects YourJarvis's own process windows
/// so the agent never inspects or targets its own Studio/Notch UI.
pub fn capture_window_snapshot(target_hwnd: isize, max_elements: usize) -> Result<UiSnapshot> {
    let started = Instant::now();
    let _com = ComGuard::init_mta()?;

    let fg = unsafe { GetForegroundWindow() };
    let my_pid = unsafe { GetCurrentProcessId() };
    let is_self_hwnd = |h: HWND| -> bool {
        if h.0.is_null() {
            return true;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        pid == 0 || pid == my_pid
    };

    let explicit = if target_hwnd != 0 {
        HWND(target_hwnd as *mut std::ffi::c_void)
    } else {
        HWND::default()
    };

    let hwnd = if !is_self_hwnd(fg) {
        fg
    } else if !is_self_hwnd(explicit) {
        explicit
    } else {
        bail!("No non-YourJarvis target window available");
    };

    let window_title = read_window_title(hwnd);
    let process_name = read_process_basename(hwnd);

    let automation: IUIAutomation = unsafe {
        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
            .context("Failed to instantiate CUIAutomation")?
    };

    let control_view = unsafe {
        automation
            .ControlViewCondition()
            .context("Failed to acquire ControlViewCondition")?
    };

    let cache_req = build_cache_request(&automation, TreeScope_Subtree, Some(&control_view))?;

    let root = unsafe {
        automation
            .ElementFromHandleBuildCache(hwnd, &cache_req)
            .context("ElementFromHandleBuildCache failed for foreground HWND")?
    };

    let mut elements = Vec::with_capacity(max_elements.min(256));
    let mut tabs = Vec::new();
    let mut password_rects = Vec::new();
    let visit_budget = max_elements.saturating_mul(14).clamp(1200, 3200);

    walk_cached_tree(
        &root,
        max_elements,
        visit_budget,
        &mut elements,
        &mut tabs,
        &mut password_rects,
    );

    // Fallback: some providers do not populate GetCachedChildren on the root HWND wrapper;
    // retry via FindAllBuildCache if we got zero elements.
    if elements.is_empty() && max_elements > 0 {
        let flat_cache_req = build_cache_request(&automation, TreeScope_Element, None)?;
        if let Ok(array) =
            unsafe { root.FindAllBuildCache(TreeScope_Subtree, &control_view, &flat_cache_req) }
        {
            let count = unsafe { array.Length().unwrap_or(0) }.max(0);
            let limit = (count as usize).min(visit_budget);
            for idx in 0..limit {
                if let Ok(el) = unsafe { array.GetElement(idx as i32) } {
                    record_cached_element(
                        &el,
                        max_elements,
                        &mut elements,
                        &mut tabs,
                        &mut password_rects,
                    );
                }
            }
        }
    }

    let capture_ms = started.elapsed().as_millis() as u64;

    tracing::debug!(
        hwnd = hwnd.0 as isize,
        process = %process_name,
        elements = elements.len(),
        tabs = tabs.len(),
        passwords = password_rects.len(),
        capture_ms,
        "Captured foreground UIA snapshot"
    );

    Ok(UiSnapshot {
        hwnd: hwnd.0 as isize,
        window_title,
        process_name,
        elements,
        tabs,
        password_rects,
        capture_ms,
    })
}

/// Captures only visible browser `TabItem`s from a specific window handle (fast shallow walk).
pub fn capture_window_tabs(hwnd_raw: isize) -> Vec<crate::types::BrowserTab> {
    if hwnd_raw == 0 {
        return Vec::new();
    }
    let Ok(_com) = ComGuard::init_mta() else {
        return Vec::new();
    };
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    let Ok(automation): Result<IUIAutomation, _> =
        (unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) })
    else {
        return Vec::new();
    };
    let Ok(cond) = (unsafe {
        automation.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &windows_core::VARIANT::from(UIA_TabItemControlTypeId.0),
        )
    }) else {
        return Vec::new();
    };
    let Ok(cache_req) = build_cache_request(&automation, TreeScope_Element, None) else {
        return Vec::new();
    };
    let Ok(root) = (unsafe { automation.ElementFromHandle(hwnd) }) else {
        return Vec::new();
    };
    let Ok(arr) = (unsafe { root.FindAllBuildCache(TreeScope_Subtree, &cond, &cache_req) }) else {
        return Vec::new();
    };
    let count = unsafe { arr.Length().unwrap_or(0) }.clamp(0, 64);
    let mut tabs = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(el) = (unsafe { arr.GetElement(idx) }) else {
            continue;
        };
        let off = unsafe { el.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) };
        if off {
            continue;
        }
        let Ok(r) = (unsafe { el.CachedBoundingRectangle() }) else {
            continue;
        };
        let rect = UiRect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        };
        if !rect.is_valid() {
            continue;
        }
        let title = unsafe { el.CachedName().map(|s| s.to_string()).unwrap_or_default() }
            .trim()
            .to_string();
        if title.is_empty() {
            continue;
        }
        let is_selected = unsafe {
            el.CachedHasKeyboardFocus()
                .map(|b| b.as_bool())
                .unwrap_or(false)
        };
        tabs.push(crate::types::BrowserTab {
            title,
            rect,
            is_selected,
        });
    }
    tabs
}

fn build_cache_request(
    automation: &IUIAutomation,
    scope: windows::Win32::UI::Accessibility::TreeScope,
    tree_filter: Option<&windows::Win32::UI::Accessibility::IUIAutomationCondition>,
) -> Result<IUIAutomationCacheRequest> {
    let req = unsafe {
        automation
            .CreateCacheRequest()
            .context("Failed to create IUIAutomationCacheRequest")?
    };

    let props = [
        UIA_NamePropertyId,
        UIA_ControlTypePropertyId,
        UIA_AutomationIdPropertyId,
        UIA_BoundingRectanglePropertyId,
        UIA_IsEnabledPropertyId,
        UIA_IsOffscreenPropertyId,
        UIA_IsPasswordPropertyId,
        UIA_HasKeyboardFocusPropertyId,
    ];

    for prop in props {
        unsafe {
            req.AddProperty(prop)
                .with_context(|| format!("Failed to add UIA cache property {:?}", prop))?;
        }
    }

    unsafe {
        req.SetTreeScope(scope)
            .context("Failed to set TreeScope on cache request")?;
        if let Some(filter) = tree_filter {
            req.SetTreeFilter(filter)
                .context("Failed to set TreeFilter on cache request")?;
        }
    }

    Ok(req)
}

fn walk_cached_tree(
    root: &IUIAutomationElement,
    max_elements: usize,
    visit_budget: usize,
    elements: &mut Vec<UiElement>,
    tabs: &mut Vec<crate::types::BrowserTab>,
    password_rects: &mut Vec<UiRect>,
) {
    let mut queue = VecDeque::new();
    queue.push_back(root.clone());

    let mut visited = 0usize;
    while let Some(node) = queue.pop_front() {
        if visited >= visit_budget {
            break;
        }
        visited += 1;

        record_cached_element(&node, max_elements, elements, tabs, password_rects);

        if let Ok(children) = unsafe { node.GetCachedChildren() } {
            let count = unsafe { children.Length().unwrap_or(0) }.max(0);
            for idx in 0..count {
                if visited + queue.len() >= visit_budget {
                    break;
                }
                if let Ok(child) = unsafe { children.GetElement(idx) } {
                    queue.push_back(child);
                }
            }
        }
    }
}

fn record_cached_element(
    node: &IUIAutomationElement,
    max_elements: usize,
    elements: &mut Vec<UiElement>,
    tabs: &mut Vec<crate::types::BrowserTab>,
    password_rects: &mut Vec<UiRect>,
) {
    let is_offscreen = unsafe { node.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) };
    if is_offscreen {
        return;
    }

    let rect = match unsafe { node.CachedBoundingRectangle() } {
        Ok(r) => UiRect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        },
        Err(_) => return,
    };

    if !rect.is_valid() {
        return;
    }

    let is_password = unsafe { node.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false) };
    if is_password && !password_rects.contains(&rect) {
        password_rects.push(rect);
    }

    let control_type = unsafe {
        node.CachedControlType()
            .unwrap_or(UIA_CustomControlTypeId)
    };
    let role = control_type_to_role(control_type);

    let name = unsafe { node.CachedName().map(|s| s.to_string()).unwrap_or_default() };
    let name = name.trim().to_string();

    let has_focus = unsafe {
        node.CachedHasKeyboardFocus()
            .map(|b| b.as_bool())
            .unwrap_or(false)
    };

    if role == "TabItem" && !name.is_empty() && tabs.len() < 40 {
        tabs.push(crate::types::BrowserTab {
            title: name.clone(),
            rect,
            is_selected: has_focus,
        });
    }

    if elements.len() >= max_elements {
        return;
    }

    let automation_id = unsafe {
        node.CachedAutomationId()
            .map(|s| s.to_string())
            .unwrap_or_default()
    };
    let automation_id = automation_id.trim().to_string();

    let interactive = is_interactive_role(role);
    // Drop pure layout containers (Pane/Group/Window/Custom/Document/Separator) so interactive
    // controls & meaningful visible text labels fill the DOM budget cleanly.
    if is_container_role(role) && !is_password {
        return;
    }
    if !interactive && !is_password && name.is_empty() {
        return;
    }
    if !interactive && !is_password && !matches!(role, "Text" | "Header" | "HeaderItem" | "Menu" | "ToolTip") {
        return;
    }

    let is_enabled = unsafe { node.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true) };
    if !is_enabled && !matches!(role, "Text" | "Header") {
        return;
    }

    let id = format!("e{}", elements.len() + 1);
    elements.push(UiElement {
        id,
        name,
        role: role.to_string(),
        automation_id,
        rect,
        is_enabled,
        is_password,
        has_focus,
    });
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

fn read_process_basename(hwnd: HWND) -> String {
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return String::new();
    }

    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => OwnedHandle(h),
        Err(_) => return String::new(),
    };

    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    if ok.is_err() || len == 0 {
        return String::new();
    }

    let full_path = String::from_utf16_lossy(&buf[..len as usize]);
    extract_exe_basename(&full_path).to_string()
}

pub(crate) fn extract_exe_basename(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

pub(crate) fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "Button"
            | "Edit"
            | "Hyperlink"
            | "TabItem"
            | "MenuItem"
            | "CheckBox"
            | "RadioButton"
            | "ComboBox"
            | "ListItem"
            | "TreeItem"
            | "Slider"
            | "SplitButton"
            | "DataItem"
            | "Spinner"
    )
}

fn is_container_role(role: &str) -> bool {
    matches!(
        role,
        "Window"
            | "Pane"
            | "Group"
            | "Document"
            | "TitleBar"
            | "Separator"
            | "ScrollBar"
            | "Thumb"
            | "Custom"
            | "Image"
            | "List"
            | "Tree"
            | "ToolBar"
            | "Tab"
            | "Table"
            | "StatusBar"
            | "MenuBar"
    )
}

/// Formats the full visible UIA tree compactly (unfiltered by language keywords!) so the AI
/// model sees all visible inputs, buttons, links, tabs, and visible text/error labels clearly.
pub fn format_compact_dom(snap: &UiSnapshot, max_items: usize) -> String {
    let mut interactive: Vec<&UiElement> = Vec::new();
    let mut texts: Vec<&UiElement> = Vec::new();

    for el in &snap.elements {
        if el.is_password {
            continue;
        }
        if is_interactive_role(&el.role) {
            interactive.push(el);
        } else if !el.name.is_empty() {
            texts.push(el);
        }
    }

    // Prioritize focused & input/button/menu controls first, then links/items, then compact text labels.
    interactive.sort_by_key(|el| {
        let prio = if el.has_focus {
            0
        } else {
            match el.role.as_str() {
                "Edit" | "ComboBox" => 1,
                "Button" | "SplitButton" | "MenuItem" => 2,
                "CheckBox" | "RadioButton" | "Slider" => 3,
                "Hyperlink" | "ListItem" | "TreeItem" | "DataItem" => 4,
                "TabItem" => 5,
                _ => 6,
            }
        };
        (prio, el.rect.top, el.rect.left)
    });

    let mut out = String::with_capacity(2048);
    let mut emitted = 0usize;
    let text_budget = (max_items / 5).clamp(8, 22);
    let interactive_budget = max_items.saturating_sub(text_budget);

    for el in interactive.into_iter().take(interactive_budget) {
        let (cx, cy) = el.rect.center();
        let short_role = compact_role_tag(&el.role);
        let label = if !el.name.is_empty() {
            truncate_uia_label(&el.name, 64)
        } else if !el.automation_id.is_empty() {
            truncate_uia_label(&el.automation_id, 40)
        } else {
            continue;
        };
        let focus = if el.has_focus { " [focus]" } else { "" };
        out.push_str(&format!(
            "{} {} \"{}\" ({},{}){}\n",
            el.id, short_role, label, cx, cy, focus
        ));
        emitted += 1;
    }

    let mut seen_text: std::collections::HashSet<String> = std::collections::HashSet::new();
    for el in texts {
        if emitted >= max_items {
            break;
        }
        let clean = truncate_uia_label(&el.name, 72);
        if clean.len() < 2 || !seen_text.insert(clean.to_ascii_lowercase()) {
            continue;
        }
        let (cx, cy) = el.rect.center();
        out.push_str(&format!("{} txt \"{}\" ({},{})\n", el.id, clean, cx, cy));
        emitted += 1;
    }

    out
}

fn contains_whole_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

/// Finds the best matching visible UIA element by human-readable `name` (exact -> whole-word
/// prefix/contains). Strictly enforces word boundaries so negated labels like `"Kaydetme"`
/// (Don't Save) NEVER accidentally match `"Kaydet"` (Save)!
pub fn find_element_by_name<'a>(snap: &'a UiSnapshot, query: &str) -> Option<&'a UiElement> {
    let q = crate::shortlist::fold_bilingual(query);
    if q.is_empty() {
        return None;
    }
    let mut best: Option<(i32, &'a UiElement)> = None;
    for el in &snap.elements {
        if !el.is_enabled || el.is_password || el.name.is_empty() {
            continue;
        }
        let name_fold = crate::shortlist::fold_bilingual(&el.name);
        let mut score = if name_fold == q {
            1000
        } else if contains_whole_word(&name_fold, &q) {
            if name_fold.starts_with(&q) { 860 } else { 720 }
        } else if q.len() >= 4
            && name_fold.len() >= 3
            && contains_whole_word(&q, &name_fold)
            && !q.starts_with("dont ")
            && !q.starts_with("do not ")
            && !q.starts_with("not ")
        {
            520
        } else if name_fold.starts_with(&q) && q.len() >= 4 {
            // Allow prefix match only when query is a real prefix of a longer compound label
            // (e.g. "Sign" -> "Sign In"), never the reverse!
            600
        } else {
            continue;
        };
        if is_interactive_role(&el.role) {
            score += 120;
        }
        if el.has_focus {
            score += 30;
        }
        score -= (el.name.len().min(80)) as i32;
        if best.is_none_or(|(b, _)| score > b) {
            best = Some((score, el));
        }
    }
    best.map(|(_, el)| el)
}

fn compact_role_tag(role: &str) -> &'static str {
    match role {
        "Button" | "SplitButton" => "btn",
        "Edit" => "edit",
        "Hyperlink" => "link",
        "TabItem" => "tab",
        "MenuItem" => "menu",
        "CheckBox" => "chk",
        "RadioButton" => "radio",
        "ComboBox" => "combo",
        "ListItem" | "DataItem" => "item",
        "TreeItem" => "tree",
        "Slider" => "slider",
        _ => "ctrl",
    }
}

fn truncate_uia_label(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(max_chars).collect();
    if collapsed.chars().count() > max_chars {
        out.push('…');
    }
    out.replace('"', "'")
}

#[allow(non_upper_case_globals)]
pub(crate) fn control_type_to_role(id: UIA_CONTROLTYPE_ID) -> &'static str {
    match id {
        UIA_ButtonControlTypeId => "Button",
        UIA_EditControlTypeId => "Edit",
        UIA_HyperlinkControlTypeId => "Hyperlink",
        UIA_TabItemControlTypeId => "TabItem",
        UIA_MenuItemControlTypeId => "MenuItem",
        UIA_CheckBoxControlTypeId => "CheckBox",
        UIA_RadioButtonControlTypeId => "RadioButton",
        UIA_ComboBoxControlTypeId => "ComboBox",
        UIA_ListItemControlTypeId => "ListItem",
        UIA_TreeItemControlTypeId => "TreeItem",
        UIA_SliderControlTypeId => "Slider",
        UIA_SplitButtonControlTypeId => "SplitButton",
        UIA_DataItemControlTypeId => "DataItem",
        UIA_DocumentControlTypeId => "Document",
        UIA_TextControlTypeId => "Text",
        UIA_ImageControlTypeId => "Image",
        UIA_ListControlTypeId => "List",
        UIA_TreeControlTypeId => "Tree",
        UIA_MenuControlTypeId => "Menu",
        UIA_MenuBarControlTypeId => "MenuBar",
        UIA_PaneControlTypeId => "Pane",
        UIA_GroupControlTypeId => "Group",
        UIA_WindowControlTypeId => "Window",
        UIA_ToolBarControlTypeId => "ToolBar",
        UIA_TabControlTypeId => "Tab",
        UIA_ScrollBarControlTypeId => "ScrollBar",
        UIA_ProgressBarControlTypeId => "ProgressBar",
        UIA_StatusBarControlTypeId => "StatusBar",
        UIA_HeaderControlTypeId => "Header",
        UIA_HeaderItemControlTypeId => "HeaderItem",
        UIA_TableControlTypeId => "Table",
        UIA_DataGridControlTypeId => "DataGrid",
        UIA_TitleBarControlTypeId => "TitleBar",
        UIA_ToolTipControlTypeId => "ToolTip",
        UIA_CalendarControlTypeId => "Calendar",
        UIA_SpinnerControlTypeId => "Spinner",
        UIA_ThumbControlTypeId => "Thumb",
        UIA_AppBarControlTypeId => "AppBar",
        UIA_SemanticZoomControlTypeId => "SemanticZoom",
        UIA_SeparatorControlTypeId => "Separator",
        UIA_CustomControlTypeId => "Custom",
        _ => "Unknown",
    }
}

/// Attempts a zero-cursor-warp native Windows UIA activation (`InvokePattern`, `TogglePattern`,
/// or `SelectionItemPattern`) for a safe clickable control at physical screen coordinate `(x, y)`.
///
/// Returns `true` if the control was natively activated without moving the user's real mouse
/// pointer even 1 pixel; returns `false` for web canvases, text inputs, games, or controls that
/// do not expose an activation pattern so the caller can fall back to atomic `SendInput`.
#[allow(non_upper_case_globals)]
pub fn try_invoke_element_at(x: i32, y: i32) -> bool {
    let Ok(_com) = ComGuard::init_mta() else {
        return false;
    };
    let uia: IUIAutomation = match unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) } {
        Ok(u) => u,
        Err(_) => return false,
    };
    let elem = match unsafe { uia.ElementFromPoint(POINT { x, y }) } {
        Ok(e) => e,
        Err(_) => return false,
    };

    let Ok(ctrl_type) = (unsafe { elem.CurrentControlType() }) else {
        return false;
    };
    let safe_invokable = matches!(
        ctrl_type,
        UIA_ButtonControlTypeId
            | UIA_MenuItemControlTypeId
            | UIA_SplitButtonControlTypeId
            | UIA_CheckBoxControlTypeId
            | UIA_RadioButtonControlTypeId
            | UIA_TabItemControlTypeId
    );
    if !safe_invokable {
        return false;
    }

    if let Ok(inv) =
        unsafe { elem.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
        && unsafe { inv.Invoke() }.is_ok()
    {
        return true;
    }
    if let Ok(tog) =
        unsafe { elem.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) }
        && unsafe { tog.Toggle() }.is_ok()
    {
        return true;
    }
    if let Ok(sel) = unsafe {
        elem.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
    } && unsafe { sel.Select() }.is_ok()
    {
        return true;
    }
    false
}

/// Lightweight UIA inspection result for the currently keyboard-focused control (~2–4ms).
#[derive(Debug, Clone)]
pub struct FocusedElementInfo {
    pub role: String,
    pub name: String,
    /// `true` when the focused control is a real text input (`Edit`, `Document`, `ComboBox`).
    pub is_editable: bool,
    /// `true` when the focused control is a generic web/Electron container (`Group`, `Custom`)
    /// that might host a `contenteditable` input box (requires visual diff verification after paste).
    pub is_ambiguous_web_container: bool,
    pub rect: Option<UiRect>,
}

/// Inspects the OS-wide currently keyboard-focused UI Automation element (~2–4ms).
/// Used to prevent blind `Ctrl+V` pastes into non-editable pages (e.g. X Notifications).
#[allow(non_upper_case_globals)]
pub fn get_focused_element_info() -> Option<FocusedElementInfo> {
    let _com = ComGuard::init_mta().ok()?;
    let uia: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()? };
    let elem = unsafe { uia.GetFocusedElement().ok()? };
    let ctrl_type = unsafe { elem.CurrentControlType().ok()? };
    let role = control_type_to_role(ctrl_type).to_string();
    let name = unsafe { elem.CurrentName().ok() }
        .map(|s| s.to_string().trim().to_string())
        .unwrap_or_default();
    let rect = unsafe { elem.CurrentBoundingRectangle().ok() }.and_then(|r| {
        let ur = UiRect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        };
        if ur.is_valid() { Some(ur) } else { None }
    });
    let is_editable = matches!(
        ctrl_type,
        UIA_EditControlTypeId | UIA_DocumentControlTypeId | UIA_ComboBoxControlTypeId
    );
    let is_ambiguous_web_container = matches!(
        ctrl_type,
        UIA_GroupControlTypeId | UIA_CustomControlTypeId
    );
    Some(FocusedElementInfo {
        role,
        name,
        is_editable,
        is_ambiguous_web_container,
        rect,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_exe_basename_from_windows_and_unix_paths() {
        assert_eq!(
            extract_exe_basename(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            "chrome.exe"
        );
        assert_eq!(extract_exe_basename("notepad.exe"), "notepad.exe");
        assert_eq!(extract_exe_basename("/usr/bin/app"), "app");
    }

    #[test]
    fn maps_core_control_types() {
        assert_eq!(control_type_to_role(UIA_ButtonControlTypeId), "Button");
        assert_eq!(control_type_to_role(UIA_EditControlTypeId), "Edit");
        assert_eq!(control_type_to_role(UIA_HyperlinkControlTypeId), "Hyperlink");
        assert_eq!(control_type_to_role(UIA_TabItemControlTypeId), "TabItem");
        assert_eq!(control_type_to_role(UIA_MenuItemControlTypeId), "MenuItem");
    }

    #[test]
    fn find_element_by_name_never_matches_negated_kaydetme_to_kaydet() {
        use crate::types::{UiElement, UiRect, UiSnapshot};

        let make_btn = |id: &str, name: &str, x: i32| UiElement {
            id: id.into(),
            name: name.into(),
            role: "Button".into(),
            automation_id: String::new(),
            rect: UiRect {
                left: x,
                top: 40,
                right: x + 80,
                bottom: 70,
            },
            is_enabled: true,
            is_password: false,
            has_focus: false,
        };

        // Only "Kaydet" (Save) is present — querying "Kaydetme" (Don't Save) MUST return None!
        let snap_only_save = UiSnapshot {
            hwnd: 1,
            window_title: "Not Defteri".into(),
            process_name: "notepad.exe".into(),
            elements: vec![make_btn("e1", "Kaydet", 200)],
            tabs: vec![],
            password_rects: vec![],
            capture_ms: 5,
        };
        assert!(find_element_by_name(&snap_only_save, "Kaydetme").is_none());
        assert!(find_element_by_name(&snap_only_save, "Don't Save").is_none());

        // When both exist, exact match wins cleanly.
        let snap_both = UiSnapshot {
            elements: vec![
                make_btn("e1", "Kaydet", 200),
                make_btn("e2", "Kaydetme", 900),
            ],
            ..snap_only_save
        };
        assert_eq!(
            find_element_by_name(&snap_both, "Kaydetme").map(|e| e.name.as_str()),
            Some("Kaydetme")
        );
    }

    #[test]
    fn live_foreground_snapshot_respects_invariants() {
        if let Ok(snap) = capture_foreground_snapshot(64) {
            assert_ne!(snap.hwnd, 0);
            assert!(snap.elements.len() <= 64);
            for (idx, el) in snap.elements.iter().enumerate() {
                assert_eq!(el.id, format!("e{}", idx + 1));
                assert!(el.rect.is_valid());
                if el.is_password {
                    assert!(snap.password_rects.contains(&el.rect));
                }
            }
        }
    }
}
