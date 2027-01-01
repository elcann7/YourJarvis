use std::time::{Duration, Instant};

use anyhow::Result;

use crate::capture::{ScreenRect, bgra_to_luma, capture_region_bgra_exact};

pub const DIFF_W: usize = 96;
pub const DIFF_H: usize = 54;
pub const TILE_COLS: usize = 8;
pub const TILE_ROWS: usize = 6;

const TILE_W: usize = DIFF_W / TILE_COLS; // 12
const TILE_H: usize = DIFF_H / TILE_ROWS; // 9
const TILE_PIXELS: usize = TILE_W * TILE_H; // 108
const TOTAL_TILES: usize = TILE_COLS * TILE_ROWS; // 48

/// Minimum mean absolute difference (0..255 luma) for an individual 12x9 tile to be marked dirty.
pub const TILE_DIRTY_THRESHOLD: f32 = 3.2;
/// Screen-wide MAD threshold for subtle global transitions (e.g. full-screen dim/fade).
pub const GLOBAL_CHANGE_THRESHOLD: f32 = 2.4;
/// Single-tile MAD threshold for sharp localized updates (e.g. Calculator operator display, button toggle).
pub const LOCAL_SPIKE_THRESHOLD: f32 = 4.2;

#[derive(Debug, Clone)]
pub struct LumaThumb {
    pub bounds: ScreenRect,
    pub luma: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VisualDiff {
    pub global_mad: f32,
    pub changed_tiles: usize,
    pub dirty_mask: u64,
    pub max_tile_mad: f32,
}

impl VisualDiff {
    /// Returns `true` when the visual delta exceeds noise/caret-blink thresholds.
    pub fn has_meaningful_change(&self) -> bool {
        self.global_mad >= GLOBAL_CHANGE_THRESHOLD
            || self.changed_tiles >= 2
            || self.max_tile_mad >= LOCAL_SPIKE_THRESHOLD
    }

    /// Computes the screen-space bounding box of all dirty tiles in `dirty_mask`,
    /// expanded by `pad_px` and clamped to `bounds`.
    pub fn dirty_screen_rect(&self, bounds: ScreenRect, pad_px: i32) -> Option<ScreenRect> {
        if self.dirty_mask == 0 || bounds.is_empty() {
            return None;
        }

        let mut min_col = TILE_COLS;
        let mut min_row = TILE_ROWS;
        let mut max_col = 0usize;
        let mut max_row = 0usize;
        let mut found = false;

        for tile_idx in 0..TOTAL_TILES {
            if (self.dirty_mask & (1u64 << tile_idx)) != 0 {
                let row = tile_idx / TILE_COLS;
                let col = tile_idx % TILE_COLS;
                min_col = min_col.min(col);
                min_row = min_row.min(row);
                max_col = max_col.max(col);
                max_row = max_row.max(row);
                found = true;
            }
        }

        if !found {
            return None;
        }

        let bw = bounds.width as i64;
        let bh = bounds.height as i64;
        let cols = TILE_COLS as i64;
        let rows = TILE_ROWS as i64;

        let x0 = bounds.left + ((min_col as i64 * bw) / cols) as i32;
        let y0 = bounds.top + ((min_row as i64 * bh) / rows) as i32;
        let x1 = bounds.left + ((((max_col + 1) as i64 * bw) + cols - 1) / cols) as i32;
        let y1 = bounds.top + ((((max_row + 1) as i64 * bh) + rows - 1) / rows) as i32;

        let pad = pad_px.max(0);
        let left = x0.saturating_sub(pad).max(bounds.left);
        let top = y0.saturating_sub(pad).max(bounds.top);
        let right = x1.saturating_add(pad).min(bounds.right());
        let bottom = y1.saturating_add(pad).min(bounds.bottom());

        if right <= left || bottom <= top {
            None
        } else {
            Some(ScreenRect::from_ltrb(left, top, right, bottom))
        }
    }
}

/// Captures a fast 96x54 grayscale thumbnail of `rect` for 48-tile visual diffing.
pub fn capture_luma_thumb(rect: ScreenRect) -> Result<LumaThumb> {
    let bgra = capture_region_bgra_exact(rect, DIFF_W as u32, DIFF_H as u32)?;
    let mut luma = Vec::with_capacity(DIFF_W * DIFF_H);
    for px in bgra.chunks_exact(4) {
        luma.push(bgra_to_luma(px[0], px[1], px[2]));
    }
    Ok(LumaThumb { bounds: rect, luma })
}

/// Computes global MAD, per-tile dirty bitmask (48 tiles: 8x6), and max tile MAD.
pub fn compare_thumbs(a: &LumaThumb, b: &LumaThumb) -> VisualDiff {
    let expected = DIFF_W * DIFF_H;
    if a.luma.len() != expected || b.luma.len() != expected {
        return VisualDiff::default();
    }

    let mut global_sum: u64 = 0;
    let mut changed_tiles: usize = 0;
    let mut dirty_mask: u64 = 0;
    let mut max_tile_mad: f32 = 0.0;

    for row in 0..TILE_ROWS {
        let y_base = row * TILE_H;
        for col in 0..TILE_COLS {
            let x_base = col * TILE_W;
            let mut tile_sum: u32 = 0;

            for dy in 0..TILE_H {
                let row_off = (y_base + dy) * DIFF_W + x_base;
                for dx in 0..TILE_W {
                    let idx = row_off + dx;
                    tile_sum += a.luma[idx].abs_diff(b.luma[idx]) as u32;
                }
            }

            global_sum += tile_sum as u64;
            let tile_mad = tile_sum as f32 / TILE_PIXELS as f32;
            if tile_mad > max_tile_mad {
                max_tile_mad = tile_mad;
            }
            if tile_mad >= TILE_DIRTY_THRESHOLD {
                changed_tiles += 1;
                let bit = row * TILE_COLS + col;
                dirty_mask |= 1u64 << bit;
            }
        }
    }

    let global_mad = global_sum as f32 / expected as f32;
    VisualDiff {
        global_mad,
        changed_tiles,
        dirty_mask,
        max_tile_mad,
    }
}

/// Polls `capture_luma_thumb` at `poll_ms` intervals and returns immediately as soon as
/// `has_meaningful_change()` triggers, avoiding fixed blind sleeps.
///
/// Returns `(changed, last_diff, elapsed_ms)`.
pub fn wait_for_visual_change(
    before: &LumaThumb,
    timeout_ms: u64,
    poll_ms: u64,
) -> (bool, VisualDiff, u64) {
    let start = Instant::now();
    let timeout = Duration::from_millis(timeout_ms);
    let step = Duration::from_millis(poll_ms.max(1));
    let mut last_diff = VisualDiff::default();

    loop {
        if let Ok(after) = capture_luma_thumb(before.bounds) {
            let diff = compare_thumbs(before, &after);
            last_diff = diff;
            if diff.has_meaningful_change() {
                let elapsed_ms = start.elapsed().as_millis() as u64;
                tracing::trace!(
                    elapsed_ms,
                    global_mad = diff.global_mad,
                    changed_tiles = diff.changed_tiles,
                    max_tile_mad = diff.max_tile_mad,
                    "visual change detected"
                );
                return (true, diff, elapsed_ms);
            }
        }

        let elapsed = start.elapsed();
        if elapsed >= timeout {
            return (false, last_diff, elapsed.as_millis() as u64);
        }

        let remaining = timeout.saturating_sub(elapsed);
        std::thread::sleep(step.min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_thumb(fill: u8, bounds: ScreenRect) -> LumaThumb {
        LumaThumb {
            bounds,
            luma: vec![fill; DIFF_W * DIFF_H],
        }
    }

    fn paint_tile(thumb: &mut LumaThumb, col: usize, row: usize, val: u8) {
        for dy in 0..TILE_H {
            let y = row * TILE_H + dy;
            for dx in 0..TILE_W {
                let x = col * TILE_W + dx;
                thumb.luma[y * DIFF_W + x] = val;
            }
        }
    }

    #[test]
    fn compare_thumbs_identical_is_zero() {
        let bounds = ScreenRect::new(0, 0, 1920, 1080);
        let a = make_thumb(100, bounds);
        let b = make_thumb(100, bounds);
        let diff = compare_thumbs(&a, &b);

        assert_eq!(diff.global_mad, 0.0);
        assert_eq!(diff.changed_tiles, 0);
        assert_eq!(diff.dirty_mask, 0);
        assert_eq!(diff.max_tile_mad, 0.0);
        assert!(!diff.has_meaningful_change());
    }

    #[test]
    fn compare_thumbs_ignores_tiny_caret_blink() {
        let bounds = ScreenRect::new(0, 0, 1920, 1080);
        let a = make_thumb(30, bounds);
        let mut b = a.clone();
        // Flip a single pixel in tile (2, 1): tile MAD = 200 / 108 ~= 1.85 < 4.0
        b.luma[(TILE_H + 3) * DIFF_W + (2 * TILE_W + 4)] = 230;

        let diff = compare_thumbs(&a, &b);
        assert_eq!(diff.changed_tiles, 0);
        assert_eq!(diff.dirty_mask, 0);
        assert!(!diff.has_meaningful_change());
    }

    #[test]
    fn compare_thumbs_detects_single_tile_spike() {
        let bounds = ScreenRect::new(0, 0, 1920, 1080);
        let a = make_thumb(50, bounds);
        let mut b = a.clone();
        paint_tile(&mut b, 5, 2, 130); // delta = 80 across tile (5, 2)

        let diff = compare_thumbs(&a, &b);
        let expected_bit = 1u64 << (2 * TILE_COLS + 5);
        assert_eq!(diff.changed_tiles, 1);
        assert_eq!(diff.dirty_mask, expected_bit);
        assert!((diff.max_tile_mad - 80.0).abs() < 1e-4);
        assert!((diff.global_mad - (80.0 / 48.0)).abs() < 1e-4);
        assert!(diff.has_meaningful_change());
    }

    #[test]
    fn compare_thumbs_detects_multi_tile_moderate_change() {
        let bounds = ScreenRect::new(0, 0, 1920, 1080);
        let a = make_thumb(80, bounds);
        let mut b = a.clone();
        paint_tile(&mut b, 0, 0, 85); // delta = 5.0 >= 4.0
        paint_tile(&mut b, 1, 0, 85); // delta = 5.0 >= 4.0

        let diff = compare_thumbs(&a, &b);
        assert_eq!(diff.changed_tiles, 2);
        assert_eq!(diff.dirty_mask, 0b11);
        assert!((diff.max_tile_mad - 5.0).abs() < 1e-4);
        assert!(diff.has_meaningful_change());
    }

    #[test]
    fn compare_thumbs_handles_mismatched_buffers_gracefully() {
        let bounds = ScreenRect::new(0, 0, 100, 100);
        let a = LumaThumb {
            bounds,
            luma: vec![10; 10],
        };
        let b = make_thumb(20, bounds);
        let diff = compare_thumbs(&a, &b);
        assert_eq!(diff, VisualDiff::default());
    }

    #[test]
    fn dirty_screen_rect_maps_tiles_and_clamps_padding() {
        let bounds = ScreenRect::new(100, 50, 1600, 900); // tile size = 200 x 150
        let a = make_thumb(40, bounds);
        let mut b = a.clone();
        paint_tile(&mut b, 1, 2, 140); // x: [300, 500], y: [350, 500]
        paint_tile(&mut b, 3, 4, 140); // x: [700, 900], y: [650, 800]

        let diff = compare_thumbs(&a, &b);
        let rect = diff.dirty_screen_rect(bounds, 0).expect("dirty rect");
        assert_eq!(rect, ScreenRect::from_ltrb(300, 350, 900, 800));

        let padded = diff.dirty_screen_rect(bounds, 25).expect("padded rect");
        assert_eq!(padded, ScreenRect::from_ltrb(275, 325, 925, 825));

        // Corner tile with large padding must clamp strictly to bounds.
        let mut c = a.clone();
        paint_tile(&mut c, 0, 0, 200);
        let corner_diff = compare_thumbs(&a, &c);
        let clamped = corner_diff.dirty_screen_rect(bounds, 500).unwrap();
        assert_eq!(clamped.left, bounds.left);
        assert_eq!(clamped.top, bounds.top);
        assert_eq!(clamped.right(), (100 + 200 + 500).min(bounds.right()));
        assert_eq!(clamped.bottom(), (50 + 150 + 500).min(bounds.bottom()));
    }

    #[test]
    fn compare_thumbs_detects_subtle_global_shift() {
        let bounds = ScreenRect::new(0, 0, 1920, 1080);
        let a = make_thumb(100, bounds);
        let b = make_thumb(103, bounds); // global_mad = 3.0 >= 2.5, even though tile_mad < 4.0

        let diff = compare_thumbs(&a, &b);
        assert_eq!(diff.changed_tiles, 0);
        assert!((diff.global_mad - 3.0).abs() < 1e-4);
        assert!(diff.has_meaningful_change());
    }

    #[test]
    fn dirty_screen_rect_handles_bottom_right_tile_and_non_divisible_bounds() {
        let bounds = ScreenRect::new(-1366, 0, 1366, 768);
        let a = make_thumb(20, bounds);
        let mut b = a.clone();
        paint_tile(&mut b, TILE_COLS - 1, TILE_ROWS - 1, 200);

        let diff = compare_thumbs(&a, &b);
        assert_eq!(diff.dirty_mask, 1u64 << 47);
        let rect = diff.dirty_screen_rect(bounds, 0).expect("dirty rect");
        assert_eq!(rect.right(), bounds.right());
        assert_eq!(rect.bottom(), bounds.bottom());
        assert!(rect.left >= bounds.left && rect.top >= bounds.top);
    }

    #[test]
    fn dirty_screen_rect_returns_none_when_clean() {
        let bounds = ScreenRect::new(0, 0, 1920, 1080);
        assert_eq!(VisualDiff::default().dirty_screen_rect(bounds, 10), None);
    }
}
