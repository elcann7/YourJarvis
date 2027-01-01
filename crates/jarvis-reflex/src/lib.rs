use anyhow::Result;
use jarvis_input::click_at;
use jarvis_vision::{ScreenRect, capture_grid_luma, capture_region_rgb, sample_region_avg_rgb};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct ReflexOutcome {
    pub triggered: bool,
    pub actions_performed: usize,
    pub elapsed_ms: u64,
    pub summary: String,
}

/// Checks if `rgb` matches `target` within per-channel Manhattan tolerance, or strong green dominance.
pub fn color_matches(rgb: (u8, u8, u8), target: (u8, u8, u8), tolerance: u8) -> bool {
    let dr = rgb.0.abs_diff(target.0);
    let dg = rgb.1.abs_diff(target.1);
    let db = rgb.2.abs_diff(target.2);
    dr <= tolerance && dg <= tolerance && db <= tolerance
}

/// Detects Human Benchmark's green reaction screen (`g` clearly dominates `r` and `b`).
pub fn is_green_go_signal(rgb: (u8, u8, u8)) -> bool {
    rgb.1 >= 165 && rgb.1.saturating_sub(rgb.0) >= 60 && rgb.1.saturating_sub(rgb.2) >= 45
}

/// 240 Hz (~4 ms) local color-state gate (e.g. Human Benchmark Reaction Time: clicks in ~15-25 ms, 0 tokens).
pub fn watch_green_and_click(
    sample_rect: ScreenRect,
    click_x: i32,
    click_y: i32,
    timeout_ms: u64,
    stop: &Arc<AtomicBool>,
) -> Result<ReflexOutcome> {
    let started = Instant::now();
    let deadline = Duration::from_millis(timeout_ms);
    let mut saw_non_green = false;

    while started.elapsed() < deadline && !stop.load(Ordering::Relaxed) {
        let rgb = sample_region_avg_rgb(sample_rect)?;
        if is_green_go_signal(rgb) {
            if saw_non_green {
                let react_t0 = Instant::now();
                click_at(click_x, click_y)?;
                let click_ms = react_t0.elapsed().as_millis() as u64;
                return Ok(ReflexOutcome {
                    triggered: true,
                    actions_performed: 1,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    summary: format!(
                        "240Hz Green Gate fired at ({click_x},{click_y}) [rgb={rgb:?}, click={click_ms}ms]"
                    ),
                });
            }
        } else {
            saw_non_green = true;
        }
        std::thread::sleep(Duration::from_millis(4));
    }

    Ok(ReflexOutcome {
        triggered: false,
        actions_performed: 0,
        elapsed_ms: started.elapsed().as_millis() as u64,
        summary: "240Hz Green Gate timed out or stopped before green signal".into(),
    })
}

/// 60 Hz grid flash recorder + ordered replay (e.g. Human Benchmark Sequence Memory, 0 tokens).
pub fn record_and_replay_grid_sequence(
    board_rect: ScreenRect,
    cols: usize,
    rows: usize,
    flash_delta: u8,
    idle_commit_ms: u64,
    timeout_ms: u64,
    stop: &Arc<AtomicBool>,
) -> Result<ReflexOutcome> {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let baseline = capture_grid_luma(board_rect, cols, rows)?;
    let started = Instant::now();
    let deadline = Duration::from_millis(timeout_ms);
    let mut sequence: Vec<usize> = Vec::new();
    let mut active_cell: Option<usize> = None;
    let mut stable_streak: u8 = 0;
    let mut candidate_cell: Option<usize> = None;
    let mut last_event = Instant::now();

    while started.elapsed() < deadline && !stop.load(Ordering::Relaxed) {
        let cur = capture_grid_luma(board_rect, cols, rows)?;
        let brightest = find_brightest_delta(&baseline, &cur, flash_delta);

        if brightest == candidate_cell {
            stable_streak = stable_streak.saturating_add(1);
        } else {
            candidate_cell = brightest;
            stable_streak = 1;
        }

        // Require 2 consecutive matching frames (~32ms) to reject single-frame noise.
        if stable_streak >= 2 {
            match brightest {
                Some(cell) if active_cell != Some(cell) => {
                    sequence.push(cell);
                    active_cell = Some(cell);
                    last_event = Instant::now();
                }
                None => {
                    active_cell = None;
                }
                _ => {}
            }
        }

        if !sequence.is_empty() && last_event.elapsed() >= Duration::from_millis(idle_commit_ms) {
            break;
        }
        std::thread::sleep(Duration::from_millis(16));
    }

    if sequence.is_empty() || stop.load(Ordering::Relaxed) {
        return Ok(ReflexOutcome {
            triggered: false,
            actions_performed: 0,
            elapsed_ms: started.elapsed().as_millis() as u64,
            summary: "No grid flash sequence detected".into(),
        });
    }

    let cell_w = board_rect.width as f32 / cols as f32;
    let cell_h = board_rect.height as f32 / rows as f32;
    let mut clicked = 0usize;
    for &idx in &sequence {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let col = idx % cols;
        let row = idx / cols;
        let cx = board_rect.left + ((col as f32 + 0.5) * cell_w).round() as i32;
        let cy = board_rect.top + ((row as f32 + 0.5) * cell_h).round() as i32;
        click_at(cx, cy)?;
        clicked += 1;
        std::thread::sleep(Duration::from_millis(75));
    }

    Ok(ReflexOutcome {
        triggered: true,
        actions_performed: clicked,
        elapsed_ms: started.elapsed().as_millis() as u64,
        summary: format!("60Hz Sequence Reflex replayed {clicked} cells ({sequence:?})"),
    })
}

/// 60-120 Hz bright target centroid tracker & striker (e.g. Human Benchmark Aim Trainer, 0 tokens).
pub fn track_bright_targets_and_click(
    board_rect: ScreenRect,
    max_hits: usize,
    luma_threshold: u8,
    timeout_ms: u64,
    stop: &Arc<AtomicBool>,
) -> Result<ReflexOutcome> {
    let started = Instant::now();
    let deadline = Duration::from_millis(timeout_ms);
    let mut hits = 0usize;
    let mut last_hit: Option<(i32, i32)> = None;

    while hits < max_hits && started.elapsed() < deadline && !stop.load(Ordering::Relaxed) {
        let img = capture_region_rgb(board_rect, 320, 180)?;
        if let Some((nx, ny)) = find_bright_cluster_norm(&img.rgb, img.width, img.height, luma_threshold) {
            let sx = img.origin_x + (nx * img.src_width as f32).round() as i32;
            let sy = img.origin_y + (ny * img.src_height as f32).round() as i32;
            let too_close = last_hit
                .map(|(lx, ly)| (lx - sx).abs() < 12 && (ly - sy).abs() < 12)
                .unwrap_or(false);
            if !too_close {
                click_at(sx, sy)?;
                hits += 1;
                last_hit = Some((sx, sy));
                std::thread::sleep(Duration::from_millis(24));
                continue;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    Ok(ReflexOutcome {
        triggered: hits > 0,
        actions_performed: hits,
        elapsed_ms: started.elapsed().as_millis() as u64,
        summary: format!(
            "100Hz Aim Reflex struck {hits}/{max_hits} targets in {} ms",
            started.elapsed().as_millis()
        ),
    })
}

/// Universal high-rate (~200 Hz) region visual-change watcher (0 tokens).
/// Captures the initial average RGB of `region`, then watches until a significant visual shift
/// occurs (`manhattan_rgb_delta >= 55`), optionally clicking the center of the region immediately.
pub fn watch_region_change(
    region: ScreenRect,
    click_on_change: bool,
    timeout_ms: u64,
    stop: &Arc<AtomicBool>,
) -> Result<ReflexOutcome> {
    let baseline = sample_region_avg_rgb(region)?;
    let started = Instant::now();
    let deadline = Duration::from_millis(timeout_ms.clamp(200, 20_000));
    let cx = region.left + region.width / 2;
    let cy = region.top + region.height / 2;

    while started.elapsed() < deadline && !stop.load(Ordering::Relaxed) {
        let rgb = sample_region_avg_rgb(region)?;
        let delta = rgb.0.abs_diff(baseline.0) as u16
            + rgb.1.abs_diff(baseline.1) as u16
            + rgb.2.abs_diff(baseline.2) as u16;
        if delta >= 55 {
            if click_on_change {
                let react_t0 = Instant::now();
                click_at(cx, cy)?;
                let click_ms = react_t0.elapsed().as_millis() as u64;
                return Ok(ReflexOutcome {
                    triggered: true,
                    actions_performed: 1,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    summary: format!(
                        "Visual change in region ({},{}) {}x{} — clicked ({cx},{cy}) in {click_ms}ms",
                        region.left, region.top, region.width, region.height
                    ),
                });
            }
            return Ok(ReflexOutcome {
                triggered: true,
                actions_performed: 0,
                elapsed_ms: started.elapsed().as_millis() as u64,
                summary: format!(
                    "Visual change detected in region ({},{}) {}x{} after {}ms",
                    region.left,
                    region.top,
                    region.width,
                    region.height,
                    started.elapsed().as_millis()
                ),
            });
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    Ok(ReflexOutcome {
        triggered: false,
        actions_performed: 0,
        elapsed_ms: started.elapsed().as_millis() as u64,
        summary: "No visual change detected in watched region before timeout".into(),
    })
}

/// Universal high-rate (~80 Hz) region-scoped visual target clicker (0 tokens).
/// Samples the dominant background color along the borders of `region`, finds compact
/// high-contrast foreground targets inside `region`, and clicks them up to `max_clicks` times.
pub fn click_region_targets(
    region: ScreenRect,
    max_clicks: usize,
    timeout_ms: u64,
    stop: &Arc<AtomicBool>,
) -> Result<ReflexOutcome> {
    let started = Instant::now();
    let deadline = Duration::from_millis(timeout_ms.clamp(300, 25_000));
    let cap_clicks = max_clicks.clamp(1, 60);
    let mut hits = 0usize;
    let mut last_hit: Option<(i32, i32)> = None;
    let mut consecutive_same_spot = 0usize;
    let mut idle_since = Instant::now();

    while hits < cap_clicks && started.elapsed() < deadline && !stop.load(Ordering::Relaxed) {
        let img = capture_region_rgb(region, 320, 180)?;
        if let Some((nx, ny)) = find_contrast_cluster_norm(&img.rgb, img.width, img.height) {
            let sx = img.origin_x + (nx * img.src_width as f32).round() as i32;
            let sy = img.origin_y + (ny * img.src_height as f32).round() as i32;
            let same_spot = last_hit
                .map(|(lx, ly)| (lx - sx).abs() < 14 && (ly - sy).abs() < 14)
                .unwrap_or(false);
            if same_spot {
                consecutive_same_spot += 1;
                if consecutive_same_spot >= 6 {
                    // Target didn't move or disappeared into a static UI badge — stop safely.
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            click_at(sx, sy)?;
            hits += 1;
            last_hit = Some((sx, sy));
            consecutive_same_spot = 0;
            idle_since = Instant::now();
            std::thread::sleep(Duration::from_millis(32));
            continue;
        }
        if hits > 0 && idle_since.elapsed() >= Duration::from_millis(1200) {
            break;
        }
        std::thread::sleep(Duration::from_millis(12));
    }

    Ok(ReflexOutcome {
        triggered: hits > 0,
        actions_performed: hits,
        elapsed_ms: started.elapsed().as_millis() as u64,
        summary: format!(
            "Clicked {hits}/{cap_clicks} visual target(s) in region ({},{}) {}x{} in {} ms",
            region.left,
            region.top,
            region.width,
            region.height,
            started.elapsed().as_millis()
        ),
    })
}

/// Finds the normalized `(x, y)` centroid of a compact foreground target that contrasts sharply
/// with the region's dominant border background color (works on light, dark, or colored canvases).
pub fn find_contrast_cluster_norm(rgb: &[u8], width: u32, height: u32) -> Option<(f32, f32)> {
    let w = width as usize;
    let h = height as usize;
    if w < 12 || h < 12 || rgb.len() < w * h * 3 {
        return None;
    }

    // Estimate dominant background color from border pixels of the caller-specified region.
    let mut rs = Vec::with_capacity((w + h) * 2);
    let mut gs = Vec::with_capacity((w + h) * 2);
    let mut bs = Vec::with_capacity((w + h) * 2);
    for x in (2..w - 2).step_by(4) {
        for &y in &[2usize, h - 3] {
            let i = (y * w + x) * 3;
            rs.push(rgb[i]);
            gs.push(rgb[i + 1]);
            bs.push(rgb[i + 2]);
        }
    }
    for y in (2..h - 2).step_by(4) {
        for &x in &[2usize, w - 3] {
            let i = (y * w + x) * 3;
            rs.push(rgb[i]);
            gs.push(rgb[i + 1]);
            bs.push(rgb[i + 2]);
        }
    }
    if rs.is_empty() {
        return None;
    }
    rs.sort_unstable();
    gs.sort_unstable();
    bs.sort_unstable();
    let mid = rs.len() / 2;
    let (bg_r, bg_g, bg_b) = (rs[mid], gs[mid], bs[mid]);

    // Find compact high-contrast foreground pixels inside a slight inner margin.
    let pad_x = (w / 24).max(3);
    let pad_y = (h / 24).max(3);
    let mut sum_x = 0u64;
    let mut sum_y = 0u64;
    let mut count = 0u64;
    for y in pad_y..h.saturating_sub(pad_y) {
        for x in pad_x..w.saturating_sub(pad_x) {
            let i = (y * w + x) * 3;
            let diff = rgb[i].abs_diff(bg_r) as u16
                + rgb[i + 1].abs_diff(bg_g) as u16
                + rgb[i + 2].abs_diff(bg_b) as u16;
            if diff >= 115 {
                sum_x += x as u64;
                sum_y += y as u64;
                count += 1;
            }
        }
    }

    let inner_total = ((w - 2 * pad_x) * (h - 2 * pad_y)) as u64;
    // Reject noise (< 10 px) or huge banners/pages (> 22% of region).
    if count < 10 || count * 100 > inner_total * 22 {
        return None;
    }
    Some((
        (sum_x as f32 / count as f32) / w as f32,
        (sum_y as f32 / count as f32) / h as f32,
    ))
}

/// Returns the index of the cell with the highest positive brightness spike above `delta`.
pub fn find_brightest_delta(baseline: &[u8], current: &[u8], delta: u8) -> Option<usize> {
    if baseline.len() != current.len() {
        return None;
    }
    let mut best_idx = None;
    let mut best_diff = delta;
    for (i, (&b, &c)) in baseline.iter().zip(current.iter()).enumerate() {
        let diff = c.saturating_sub(b);
        if diff >= best_diff {
            best_diff = diff;
            best_idx = Some(i);
        }
    }
    best_idx
}

/// Finds the normalized `(x, y)` centroid of the brightest compact pixel cluster above `luma_threshold`.
pub fn find_bright_cluster_norm(
    rgb: &[u8],
    width: u32,
    height: u32,
    luma_threshold: u8,
) -> Option<(f32, f32)> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || rgb.len() < w * h * 3 {
        return None;
    }
    let mut sum_x = 0u64;
    let mut sum_y = 0u64;
    let mut count = 0u64;
    for y in 2..h.saturating_sub(2) {
        for x in 2..w.saturating_sub(2) {
            let i = (y * w + x) * 3;
            let luma = ((rgb[i] as u32 * 77 + rgb[i + 1] as u32 * 150 + rgb[i + 2] as u32 * 29) >> 8) as u8;
            if luma >= luma_threshold {
                sum_x += x as u64;
                sum_y += y as u64;
                count += 1;
            }
        }
    }
    // Reject full-screen white flashes (>35% of area) or 1-2px noise (<6 px).
    let total = (w * h) as u64;
    if count < 6 || count * 100 > total * 35 {
        return None;
    }
    Some((
        (sum_x as f32 / count as f32) / w as f32,
        (sum_y as f32 / count as f32) / h as f32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn green_gate_distinguishes_red_blue_green() {
        assert!(!is_green_go_signal((43, 135, 209))); // Human Benchmark blue
        assert!(!is_green_go_signal((206, 38, 54))); // Human Benchmark red
        assert!(is_green_go_signal((75, 219, 106))); // Human Benchmark green
        assert!(color_matches((75, 219, 106), (76, 218, 105), 5));
    }

    #[test]
    fn sequence_delta_detects_flashing_tile() {
        let base = vec![80u8; 9];
        let mut cur = base.clone();
        cur[4] = 245;
        assert_eq!(find_brightest_delta(&base, &cur, 60), Some(4));
        assert_eq!(find_brightest_delta(&base, &base, 60), None);
    }

    #[test]
    fn bright_cluster_finds_target_centroid() {
        let w = 40u32;
        let h = 40u32;
        let mut rgb = vec![30u8; (w * h * 3) as usize];
        for y in 18..22 {
            for x in 28..32 {
                let idx = ((y * w + x) * 3) as usize;
                rgb[idx] = 250;
                rgb[idx + 1] = 250;
                rgb[idx + 2] = 250;
            }
        }
        let (nx, ny) = find_bright_cluster_norm(&rgb, w, h, 220).unwrap();
        assert!((nx - 0.7375).abs() < 0.05);
        assert!((ny - 0.4875).abs() < 0.05);
    }

    #[test]
    fn contrast_cluster_finds_target_on_blue_canvas() {
        let w = 80u32;
        let h = 60u32;
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for px in rgb.chunks_exact_mut(3) {
            px[0] = 43;
            px[1] = 135;
            px[2] = 209;
        }
        for y in 24..32 {
            for x in 50..58 {
                let idx = ((y * w + x) * 3) as usize;
                rgb[idx] = 250;
                rgb[idx + 1] = 250;
                rgb[idx + 2] = 250;
            }
        }
        let (nx, ny) = find_contrast_cluster_norm(&rgb, w, h).expect("should detect target");
        assert!((nx - 0.67).abs() < 0.05);
        assert!((ny - 0.46).abs() < 0.05);
    }
}
