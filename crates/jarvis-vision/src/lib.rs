pub mod capture;
pub mod diff;
pub mod ocr;
pub mod privacy;
pub mod som;

pub use capture::{
    CapturedImage, ScreenRect, capture_grid_luma, capture_region_rgb, foreground_window_rect,
    primary_screen_rect, primary_work_area_rect, resolve_adaptive_preset, sample_region_avg_rgb,
    set_capture_exclude_hook, window_rect_for_hwnd,
};
pub use diff::{
    DIFF_H, DIFF_W, LumaThumb, TILE_COLS, TILE_ROWS, VisualDiff, capture_luma_thumb,
    compare_thumbs, wait_for_visual_change,
};
pub use ocr::{OcrLineItem, format_compact_ocr, ocr_captured_image};
pub use privacy::{enumerate_sensitive_window_rects, redact_rects_in_image};
pub use som::{draw_coord_grid, draw_som_grid_crop, som_cell_center_screen};
