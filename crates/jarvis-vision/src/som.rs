use crate::capture::CapturedImage;

const GRID_DIVS: usize = 4;

// Compact 5x7 bitmap glyphs for digits '0'..='9' (row-major, bit 4 is leftmost pixel).
const DIGIT_GLYPHS: [[u8; 7]; 10] = [
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110], // 0
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110], // 1
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111], // 2
    [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110], // 3
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010], // 4
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110], // 5
    [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110], // 6
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000], // 7
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110], // 8
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100], // 9
];

#[inline]
fn blend_pixel(buf: &mut [u8], width: u32, height: u32, x: i32, y: i32, rgb: [u8; 3], alpha: f32) {
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return;
    }
    let off = ((y as usize) * (width as usize) + (x as usize)) * 3;
    let inv = 1.0 - alpha;
    buf[off] = (buf[off] as f32 * inv + rgb[0] as f32 * alpha).round() as u8;
    buf[off + 1] = (buf[off + 1] as f32 * inv + rgb[1] as f32 * alpha).round() as u8;
    buf[off + 2] = (buf[off + 2] as f32 * inv + rgb[2] as f32 * alpha).round() as u8;
}

fn fill_rect_alpha(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    w: i32,
    h: i32,
    rgb: [u8; 3],
    alpha: f32,
) {
    for dy in 0..h {
        for dx in 0..w {
            blend_pixel(buf, width, height, x0 + dx, y0 + dy, rgb, alpha);
        }
    }
}

fn draw_digit(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    digit: usize,
    scale: i32,
    rgb: [u8; 3],
) {
    if digit > 9 {
        return;
    }
    let glyph = &DIGIT_GLYPHS[digit];
    for (row, &bits) in glyph.iter().enumerate() {
        for col in 0..5 {
            if (bits & (1 << (4 - col))) != 0 {
                let px = x0 + (col as i32) * scale;
                let py = y0 + (row as i32) * scale;
                for sy in 0..scale {
                    for sx in 0..scale {
                        blend_pixel(buf, width, height, px + sx, py + sy, rgb, 1.0);
                    }
                }
            }
        }
    }
}

fn draw_cell_badge(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    cell_num: usize,
    scale: i32,
) {
    let digits: Vec<usize> = if cell_num >= 10 {
        vec![cell_num / 10, cell_num % 10]
    } else {
        vec![cell_num]
    };

    let digit_w = 5 * scale;
    let digit_h = 7 * scale;
    let gap = scale;
    let pad_x = 3 * scale;
    let pad_y = 2 * scale;
    let content_w = (digits.len() as i32) * digit_w + ((digits.len() as i32) - 1) * gap;
    let box_w = content_w + pad_x * 2;
    let box_h = digit_h + pad_y * 2;

    // Dark translucent pill for strong legibility on both light and dark UIs
    fill_rect_alpha(buf, width, height, x0, y0, box_w, box_h, [15, 18, 24], 0.82);

    let mut cx = x0 + pad_x;
    let cy = y0 + pad_y;
    for d in digits {
        draw_digit(buf, width, height, cx, cy, d, scale, [255, 245, 210]);
        cx += digit_w + gap;
    }
}

fn sample_bilinear(img: &CapturedImage, fx: f64, fy: f64) -> [u8; 3] {
    let max_x = (img.width - 1) as f64;
    let max_y = (img.height - 1) as f64;
    let x = fx.clamp(0.0, max_x);
    let y = fy.clamp(0.0, max_y);

    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(img.width - 1);
    let y1 = (y0 + 1).min(img.height - 1);

    let tx = x - x0 as f64;
    let ty = y - y0 as f64;

    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;

    let stride = (img.width as usize) * 3;
    let o00 = (y0 as usize) * stride + (x0 as usize) * 3;
    let o10 = (y0 as usize) * stride + (x1 as usize) * 3;
    let o01 = (y1 as usize) * stride + (x0 as usize) * 3;
    let o11 = (y1 as usize) * stride + (x1 as usize) * 3;

    let mut out = [0u8; 3];
    for c in 0..3 {
        let v = img.rgb[o00 + c] as f64 * w00
            + img.rgb[o10 + c] as f64 * w10
            + img.rgb[o01 + c] as f64 * w01
            + img.rgb[o11 + c] as f64 * w11;
        out[c] = v.round().clamp(0.0, 255.0) as u8;
    }
    out
}

/// Crops a zoomed region around `(center_screen_x, center_screen_y)` of screen size
/// `crop_screen_size` and overlays a clean thin 4x4 numbered coordinate grid (`1..=16`)
/// plus a subtle open reticle at the original click point.
pub fn draw_som_grid_crop(
    img: &CapturedImage,
    center_screen_x: i32,
    center_screen_y: i32,
    crop_screen_size: i32,
) -> CapturedImage {
    let expected = (img.width as usize)
        .saturating_mul(img.height as usize)
        .saturating_mul(3);
    if img.width == 0
        || img.height == 0
        || img.src_width <= 0
        || img.src_height <= 0
        || img.rgb.len() < expected
    {
        return img.clone();
    }

    let req_size = crop_screen_size.max(4);
    let crop_w = req_size.min(img.src_width);
    let crop_h = req_size.min(img.src_height);

    let max_left = img.origin_x + img.src_width - crop_w;
    let max_top = img.origin_y + img.src_height - crop_h;
    let crop_left = (center_screen_x - crop_w / 2).clamp(img.origin_x, max_left);
    let crop_top = (center_screen_y - crop_h / 2).clamp(img.origin_y, max_top);

    let scale_x = img.width as f64 / img.src_width as f64;
    let scale_y = img.height as f64 / img.src_height as f64;

    let src_fx0 = (crop_left - img.origin_x) as f64 * scale_x;
    let src_fy0 = (crop_top - img.origin_y) as f64 * scale_y;
    let src_fw = (crop_w as f64 * scale_x).max(1.0);
    let src_fh = (crop_h as f64 * scale_y).max(1.0);

    // Zoom small crops up toward ~384px on the longest edge (up to 4x) so grid labels remain legible.
    let longest_src = src_fw.max(src_fh);
    let zoom = if longest_src < 384.0 {
        (384.0 / longest_src).min(4.0)
    } else {
        1.0
    };
    let out_w = (src_fw * zoom).round().clamp(32.0, 1024.0) as u32;
    let out_h = (src_fh * zoom).round().clamp(32.0, 1024.0) as u32;

    let mut rgb = vec![0u8; (out_w as usize) * (out_h as usize) * 3];
    for oy in 0..out_h {
        let v = (oy as f64 + 0.5) / out_h as f64;
        let sy = src_fy0 + v * src_fh - 0.5;
        let row_off = (oy as usize) * (out_w as usize) * 3;
        for ox in 0..out_w {
            let u = (ox as f64 + 0.5) / out_w as f64;
            let sx = src_fx0 + u * src_fw - 0.5;
            let px = sample_bilinear(img, sx, sy);
            let off = row_off + (ox as usize) * 3;
            rgb[off] = px[0];
            rgb[off + 1] = px[1];
            rgb[off + 2] = px[2];
        }
    }

    // Draw clean thin 4x4 grid lines with dual contrast (subtle dark backing + warm amber line).
    let line_rgb = [245, 195, 65];
    let shadow_rgb = [18, 20, 26];

    for i in 1..GRID_DIVS {
        let gx = ((i as u32) * out_w / GRID_DIVS as u32) as i32;
        for y in 0..out_h as i32 {
            blend_pixel(&mut rgb, out_w, out_h, gx - 1, y, shadow_rgb, 0.45);
            blend_pixel(&mut rgb, out_w, out_h, gx, y, line_rgb, 0.85);
        }

        let gy = ((i as u32) * out_h / GRID_DIVS as u32) as i32;
        for x in 0..out_w as i32 {
            blend_pixel(&mut rgb, out_w, out_h, x, gy - 1, shadow_rgb, 0.45);
            blend_pixel(&mut rgb, out_w, out_h, x, gy, line_rgb, 0.85);
        }
    }

    // Thin outer frame
    for x in 0..out_w as i32 {
        blend_pixel(&mut rgb, out_w, out_h, x, 0, line_rgb, 0.75);
        blend_pixel(&mut rgb, out_w, out_h, x, out_h as i32 - 1, line_rgb, 0.75);
    }
    for y in 0..out_h as i32 {
        blend_pixel(&mut rgb, out_w, out_h, 0, y, line_rgb, 0.75);
        blend_pixel(&mut rgb, out_w, out_h, out_w as i32 - 1, y, line_rgb, 0.75);
    }

    // Number each of the 16 cells (1..=16) in the top-left corner so cell centers stay unobstructed.
    let cell_min = (out_w / GRID_DIVS as u32).min(out_h / GRID_DIVS as u32);
    let font_scale = if cell_min >= 80 { 2 } else { 1 };
    let inset = 3;

    for row in 0..GRID_DIVS {
        let y0 = ((row as u32) * out_h / GRID_DIVS as u32) as i32 + inset;
        for col in 0..GRID_DIVS {
            let x0 = ((col as u32) * out_w / GRID_DIVS as u32) as i32 + inset;
            let cell_num = row * GRID_DIVS + col + 1;
            draw_cell_badge(&mut rgb, out_w, out_h, x0, y0, cell_num, font_scale);
        }
    }

    // Open reticle at the original missed-click position so the target pixel itself stays visible.
    let rel_x = ((center_screen_x - crop_left) as f64 / crop_w as f64 * out_w as f64).round() as i32;
    let rel_y = ((center_screen_y - crop_top) as f64 / crop_h as f64 * out_h as f64).round() as i32;
    let reticle_rgb = [235, 75, 75];
    for d in 3..=8 {
        blend_pixel(&mut rgb, out_w, out_h, rel_x - d, rel_y, reticle_rgb, 0.9);
        blend_pixel(&mut rgb, out_w, out_h, rel_x + d, rel_y, reticle_rgb, 0.9);
        blend_pixel(&mut rgb, out_w, out_h, rel_x, rel_y - d, reticle_rgb, 0.9);
        blend_pixel(&mut rgb, out_w, out_h, rel_x, rel_y + d, reticle_rgb, 0.9);
    }

    CapturedImage {
        rgb,
        width: out_w,
        height: out_h,
        origin_x: crop_left,
        origin_y: crop_top,
        src_width: crop_w,
        src_height: crop_h,
    }
}

/// Maps a 1-indexed SoM grid cell (`1..=16`) back to its center screen coordinates.
pub fn som_cell_center_screen(crop: &CapturedImage, cell_1_to_16: usize) -> Option<(i32, i32)> {
    if !(1..=16).contains(&cell_1_to_16) || crop.src_width <= 0 || crop.src_height <= 0 {
        return None;
    }
    let idx = cell_1_to_16 - 1;
    let row = idx / GRID_DIVS;
    let col = idx % GRID_DIVS;
    let cx = crop.origin_x + (((col as f64 + 0.5) / GRID_DIVS as f64) * crop.src_width as f64).round() as i32;
    let cy = crop.origin_y + (((row as f64 + 0.5) / GRID_DIVS as f64) * crop.src_height as f64).round() as i32;
    Some((cx, cy))
}

fn draw_number_pill(
    buf: &mut [u8],
    width: u32,
    height: u32,
    x0: i32,
    y0: i32,
    value: i32,
) {
    let abs_val = value.unsigned_abs();
    let s = abs_val.to_string();
    let digit_w = 5;
    let gap = 1;
    let pad_x = 2;
    let pad_y = 2;
    let content_w = (s.len() as i32) * digit_w + ((s.len() as i32) - 1).max(0) * gap;
    let box_w = content_w + pad_x * 2;
    let box_h = 7 + pad_y * 2;

    fill_rect_alpha(buf, width, height, x0, y0, box_w, box_h, [12, 16, 24], 0.78);
    let mut cx = x0 + pad_x;
    for ch in s.bytes() {
        if ch.is_ascii_digit() {
            draw_digit(buf, width, height, cx, y0 + pad_y, (ch - b'0') as usize, 1, [160, 235, 255]);
            cx += digit_w + gap;
        }
    }
}

/// Overlays a subtle pixel coordinate ruler grid every `step_screen_px` (e.g. 200 screen px)
/// directly onto `img` in-place so vision models can read exact screen `(x, y)` coordinates
/// without guessing.
pub fn draw_coord_grid(img: &mut CapturedImage, step_screen_px: i32) {
    if img.width == 0 || img.height == 0 || img.src_width <= 0 || img.src_height <= 0 {
        return;
    }
    let step = step_screen_px.clamp(80, 500);
    let sx = img.width as f64 / img.src_width as f64;
    let sy = img.height as f64 / img.src_height as f64;
    let line_rgb = [110, 215, 255];

    let first_x = ((img.origin_x + step - 1) / step) * step;
    let mut x = first_x;
    while x < img.origin_x + img.src_width {
        let px = ((x - img.origin_x) as f64 * sx).round() as i32;
        if px > 4 && px < img.width as i32 - 4 {
            for y in 0..img.height as i32 {
                blend_pixel(&mut img.rgb, img.width, img.height, px, y, line_rgb, 0.34);
            }
            draw_number_pill(&mut img.rgb, img.width, img.height, px + 2, 2, x);
        }
        x += step;
    }

    let first_y = ((img.origin_y + step - 1) / step) * step;
    let mut y = first_y;
    while y < img.origin_y + img.src_height {
        let py = ((y - img.origin_y) as f64 * sy).round() as i32;
        if py > 12 && py < img.height as i32 - 4 {
            for x in 0..img.width as i32 {
                blend_pixel(&mut img.rgb, img.width, img.height, x, py, line_rgb, 0.34);
            }
            draw_number_pill(&mut img.rgb, img.width, img.height, 2, py + 2, y);
        }
        y += step;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_checker_image(
        width: u32,
        height: u32,
        origin_x: i32,
        origin_y: i32,
        src_width: i32,
        src_height: i32,
    ) -> CapturedImage {
        let mut rgb = vec![0u8; (width as usize) * (height as usize) * 3];
        for y in 0..height {
            for x in 0..width {
                let off = ((y as usize) * (width as usize) + (x as usize)) * 3;
                rgb[off] = 60;
                rgb[off + 1] = 80;
                rgb[off + 2] = 100;
            }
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

    #[test]
    fn draw_som_grid_crop_preserves_screen_mapping_and_overlays_grid() {
        let img = make_checker_image(800, 450, 100, 50, 1600, 900);
        let crop = draw_som_grid_crop(&img, 500, 350, 200);

        assert_eq!(crop.origin_x, 400);
        assert_eq!(crop.origin_y, 250);
        assert_eq!(crop.src_width, 200);
        assert_eq!(crop.src_height, 200);
        assert_eq!(crop.rgb.len(), (crop.width as usize) * (crop.height as usize) * 3);
        // Zoomed up from 100x100 source pixels to 384x384 for label legibility
        assert_eq!(crop.width, 384);
        assert_eq!(crop.height, 384);

        // Verify grid line was drawn at x = width / 4 (96) away from badges/reticle
        let gx = (crop.width / 4) as usize;
        let probe_y = (crop.height / 2 + 20) as usize;
        let off = (probe_y * (crop.width as usize) + gx) * 3;
        // Blended toward amber [245, 195, 65] -> red channel should be well above base 60
        assert!(crop.rgb[off] > 180, "expected grid line highlight, got {}", crop.rgb[off]);

        // Verify cell center mapping round-trips cleanly
        assert_eq!(som_cell_center_screen(&crop, 1), Some((425, 275)));
        assert_eq!(som_cell_center_screen(&crop, 16), Some((575, 425)));
        assert_eq!(som_cell_center_screen(&crop, 0), None);
        assert_eq!(som_cell_center_screen(&crop, 17), None);
    }

    #[test]
    fn draw_som_grid_crop_clamps_to_image_edges() {
        let img = make_checker_image(400, 300, 100, 50, 400, 300);

        // Top-left corner request clamps neatly to image origin
        let tl = draw_som_grid_crop(&img, 105, 55, 120);
        assert_eq!(tl.origin_x, 100);
        assert_eq!(tl.origin_y, 50);
        assert_eq!(tl.src_width, 120);
        assert_eq!(tl.src_height, 120);

        // Bottom-right corner request clamps neatly inside image bounds
        let br = draw_som_grid_crop(&img, 495, 345, 120);
        assert_eq!(br.origin_x, 380);
        assert_eq!(br.origin_y, 230);
        assert_eq!(br.src_width, 120);
        assert_eq!(br.src_height, 120);
    }

    #[test]
    fn draw_som_grid_crop_handles_oversized_crop_request() {
        let img = make_checker_image(200, 100, 0, 0, 200, 100);
        let crop = draw_som_grid_crop(&img, 100, 50, 999);
        assert_eq!(crop.origin_x, 0);
        assert_eq!(crop.origin_y, 0);
        assert_eq!(crop.src_width, 200);
        assert_eq!(crop.src_height, 100);
    }

    #[test]
    fn draw_som_grid_crop_works_with_negative_monitor_coords_and_draws_badges() {
        let img = make_checker_image(400, 400, -1920, -200, 800, 800);
        let crop = draw_som_grid_crop(&img, -1520, 200, 160);
        assert_eq!(crop.origin_x, -1600);
        assert_eq!(crop.origin_y, 120);
        assert_eq!(crop.src_width, 160);
        assert_eq!(crop.src_height, 160);

        // Top-left cell badge sits near (3, 3) and darkens the [60, 80, 100] background
        let off = (4 * (crop.width as usize) + 4) * 3;
        assert!(
            crop.rgb[off] < 35 && crop.rgb[off + 1] < 40,
            "expected dark badge background at cell 1 corner, got {:?}",
            &crop.rgb[off..off + 3]
        );
    }
}
