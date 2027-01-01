pub mod engine;
pub mod shortlist;
pub mod types;

pub use engine::{
    FocusedElementInfo, capture_foreground_snapshot, capture_window_snapshot, capture_window_tabs,
    find_element_by_name, format_compact_dom, get_focused_element_info, try_invoke_element_at,
};
pub use shortlist::{fold_bilingual, shortlist_top_k};
pub use types::{BrowserTab, UiElement, UiRect, UiSnapshot};
