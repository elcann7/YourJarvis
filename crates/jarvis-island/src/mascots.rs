//! Official Novcept Mascot sprites embedded as 96x96 transparent-corner squircle PNGs.
//!
//! Decoded once into premultiplied BGRA via [`OnceLock`] and rendered with smooth bilinear
//! sampling and Porter-Duff source-over premultiplied alpha blending.

use jarvis_core::{IslandPhase, IslandSnapshot};
use std::sync::OnceLock;
use tiny_skia::Pixmap;

const PNG_IDLE: &[u8] = include_bytes!("../assets/mascot_idle.png");
const PNG_LISTENING: &[u8] = include_bytes!("../assets/mascot_listening.png");
const PNG_THINKING: &[u8] = include_bytes!("../assets/mascot_thinking.png");
const PNG_WORKING: &[u8] = include_bytes!("../assets/mascot_working.png");
const PNG_CONFIRM: &[u8] = include_bytes!("../assets/mascot_confirm.png");
const PNG_MUTED: &[u8] = include_bytes!("../assets/mascot_muted.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MascotKind {
    Idle,
    Listening,
    Thinking,
    Working,
    Confirm,
    Muted,
}

#[derive(Debug, Clone)]
pub struct MascotSprite {
    pub width: u32,
    pub height: u32,
    /// Premultiplied BGRA8 pixels (`[b, g, r, a]`, `width * height * 4` bytes).
    pub premul_bgra: Vec<u8>,
}

struct MascotBank {
    idle: MascotSprite,
    listening: MascotSprite,
    thinking: MascotSprite,
    working: MascotSprite,
    confirm: MascotSprite,
    muted: MascotSprite,
}

static MASCOT_BANK: OnceLock<MascotBank> = OnceLock::new();

fn decode_premul_bgra(bytes: &[u8], name: &str) -> MascotSprite {
    let pixmap = Pixmap::decode_png(bytes)
        .unwrap_or_else(|err| panic!("failed to decode embedded mascot PNG `{name}`: {err}"));
    let width = pixmap.width();
    let height = pixmap.height();
    let rgba = pixmap.data();
    let mut premul_bgra = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        // tiny-skia stores premultiplied RGBA8; convert to premultiplied BGRA8.
        premul_bgra.push(px[2]);
        premul_bgra.push(px[1]);
        premul_bgra.push(px[0]);
        premul_bgra.push(px[3]);
    }
    MascotSprite {
        width,
        height,
        premul_bgra,
    }
}

fn mascot_bank() -> &'static MascotBank {
    MASCOT_BANK.get_or_init(|| MascotBank {
        idle: decode_premul_bgra(PNG_IDLE, "mascot_idle.png"),
        listening: decode_premul_bgra(PNG_LISTENING, "mascot_listening.png"),
        thinking: decode_premul_bgra(PNG_THINKING, "mascot_thinking.png"),
        working: decode_premul_bgra(PNG_WORKING, "mascot_working.png"),
        confirm: decode_premul_bgra(PNG_CONFIRM, "mascot_confirm.png"),
        muted: decode_premul_bgra(PNG_MUTED, "mascot_muted.png"),
    })
}

/// Returns the cached decoded [`MascotSprite`] for `kind`.
pub fn get_mascot(kind: MascotKind) -> &'static MascotSprite {
    let bank = mascot_bank();
    match kind {
        MascotKind::Idle => &bank.idle,
        MascotKind::Listening => &bank.listening,
        MascotKind::Thinking => &bank.thinking,
        MascotKind::Working => &bank.working,
        MascotKind::Confirm => &bank.confirm,
        MascotKind::Muted => &bank.muted,
    }
}

/// Selects the appropriate Novcept Mascot expression for the current [`IslandSnapshot`].
pub fn pick_mascot(snap: &IslandSnapshot) -> MascotKind {
    if snap.pending_confirmation.is_some() {
        return MascotKind::Confirm;
    }

    match snap.phase {
        IslandPhase::Ambient => {
            if snap.last_error.is_some() {
                MascotKind::Confirm
            } else if !snap.voice_active && snap.status_line.trim().eq_ignore_ascii_case("Muted") {
                MascotKind::Muted
            } else {
                MascotKind::Idle
            }
        }
        IslandPhase::Listening => {
            if snap.live_mode_active && snap.live_mic_muted {
                MascotKind::Muted
            } else if snap.live_mode_active && snap.live_bg_active {
                MascotKind::Working
            } else {
                MascotKind::Listening
            }
        }
        IslandPhase::Working => {
            let status_lower = snap.status_line.trim().to_ascii_lowercase();
            if status_lower.is_empty()
                || status_lower.starts_with("thinking")
                || status_lower.starts_with("continuing")
                || status_lower.starts_with("analyz")
                || status_lower.starts_with("planning")
            {
                MascotKind::Thinking
            } else {
                MascotKind::Working
            }
        }
        IslandPhase::Yielded => MascotKind::Thinking,
        IslandPhase::Answer => {
            if snap.status_line.contains("Waiting") || snap.status_line.contains("Approval") {
                MascotKind::Confirm
            } else {
                MascotKind::Idle
            }
        }
        IslandPhase::Drawer => MascotKind::Idle,
    }
}

#[inline]
fn sample_bilinear_bgra(sprite: &MascotSprite, sx: f32, sy: f32) -> [f32; 4] {
    let sw = sprite.width as i32;
    let sh = sprite.height as i32;
    let max_x = (sw - 1) as f32;
    let max_y = (sh - 1) as f32;
    let u = sx.clamp(0.0, max_x);
    let v = sy.clamp(0.0, max_y);

    let x0 = u.floor() as i32;
    let y0 = v.floor() as i32;
    let x1 = (x0 + 1).min(sw - 1);
    let y1 = (y0 + 1).min(sh - 1);

    let fx = u - x0 as f32;
    let fy = v - y0 as f32;
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;

    let stride = sw as usize * 4;
    let i00 = y0 as usize * stride + x0 as usize * 4;
    let i10 = y0 as usize * stride + x1 as usize * 4;
    let i01 = y1 as usize * stride + x0 as usize * 4;
    let i11 = y1 as usize * stride + x1 as usize * 4;
    let d = &sprite.premul_bgra;

    let mut out = [0.0f32; 4];
    for c in 0..4 {
        out[c] = d[i00 + c] as f32 * w00
            + d[i10 + c] as f32 * w10
            + d[i01 + c] as f32 * w01
            + d[i11 + c] as f32 * w11;
    }
    out
}

/// Blits `sprite` onto a premultiplied **BGRA** framebuffer `canvas` of size `cw x ch` at
/// `(dx, dy)` scaled to `dst_size x dst_size`, using smooth bilinear sampling (2x2 supersampled
/// when downscaling sharply) and Porter-Duff source-over premultiplied alpha blending.
pub fn blit_mascot_premul(
    canvas: &mut [u8],
    cw: i32,
    ch: i32,
    sprite: &MascotSprite,
    dx: i32,
    dy: i32,
    dst_size: i32,
) {
    blit_mascot_internal(canvas, cw, ch, sprite, dx, dy, dst_size, 1.0, false);
}

/// Blits `sprite` onto a premultiplied **RGBA** framebuffer (such as `tiny_skia::PixmapMut`)
/// with optional opacity modulation (`0.0..=1.0`).
#[allow(clippy::too_many_arguments)]
pub fn blit_mascot_premul_rgba(
    canvas: &mut [u8],
    cw: i32,
    ch: i32,
    sprite: &MascotSprite,
    dx: i32,
    dy: i32,
    dst_size: i32,
    opacity: f32,
) {
    blit_mascot_internal(canvas, cw, ch, sprite, dx, dy, dst_size, opacity, true);
}

#[allow(clippy::too_many_arguments)]
fn blit_mascot_internal(
    canvas: &mut [u8],
    cw: i32,
    ch: i32,
    sprite: &MascotSprite,
    dx: i32,
    dy: i32,
    dst_size: i32,
    opacity: f32,
    dst_is_rgba: bool,
) {
    if cw <= 0
        || ch <= 0
        || dst_size <= 0
        || sprite.width == 0
        || sprite.height == 0
        || sprite.premul_bgra.len() < (sprite.width as usize * sprite.height as usize * 4)
    {
        return;
    }
    let op = opacity.clamp(0.0, 1.0);
    if op <= 0.001 {
        return;
    }
    let needed = (cw as usize).saturating_mul(ch as usize).saturating_mul(4);
    if canvas.len() < needed {
        return;
    }

    let x_start = dx.max(0);
    let y_start = dy.max(0);
    let x_end = (dx + dst_size).min(cw);
    let y_end = (dy + dst_size).min(ch);
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let scale_x = sprite.width as f32 / dst_size as f32;
    let scale_y = sprite.height as f32 / dst_size as f32;
    let supersample = scale_x > 1.5 || scale_y > 1.5;

    for py in y_start..y_end {
        let local_y = (py - dy) as f32;
        let row_off = py as usize * cw as usize * 4;
        for px in x_start..x_end {
            let local_x = (px - dx) as f32;

            let bgra = if supersample {
                // 2x2 supersampled bilinear taps prevent aliasing when downscaling 96x96 -> 20-32px.
                let mut acc = [0.0f32; 4];
                for oy in [0.25f32, 0.75f32] {
                    let sy = (local_y + oy) * scale_y - 0.5;
                    for ox in [0.25f32, 0.75f32] {
                        let sx = (local_x + ox) * scale_x - 0.5;
                        let s = sample_bilinear_bgra(sprite, sx, sy);
                        for c in 0..4 {
                            acc[c] += s[c];
                        }
                    }
                }
                [acc[0] * 0.25, acc[1] * 0.25, acc[2] * 0.25, acc[3] * 0.25]
            } else {
                let sx = (local_x + 0.5) * scale_x - 0.5;
                let sy = (local_y + 0.5) * scale_y - 0.5;
                sample_bilinear_bgra(sprite, sx, sy)
            };

            let sa_byte = bgra[3] * op;
            if sa_byte <= 0.25 {
                continue;
            }
            let inv_a = 1.0 - (sa_byte / 255.0).clamp(0.0, 1.0);
            let idx = row_off + px as usize * 4;

            let (s0, s1, s2) = if dst_is_rgba {
                (bgra[2] * op, bgra[1] * op, bgra[0] * op)
            } else {
                (bgra[0] * op, bgra[1] * op, bgra[2] * op)
            };

            // Porter-Duff source-over on premultiplied pixels: out = src + dst * (1 - src_a).
            canvas[idx] = (s0 + canvas[idx] as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
            canvas[idx + 1] =
                (s1 + canvas[idx + 1] as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
            canvas[idx + 2] =
                (s2 + canvas[idx + 2] as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
            canvas[idx + 3] =
                (sa_byte + canvas[idx + 3] as f32 * inv_a).round().clamp(0.0, 255.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jarvis_core::PendingConfirmation;

    #[test]
    fn all_six_embedded_mascots_decode_to_96x96_with_transparent_corners() {
        let all = [
            MascotKind::Idle,
            MascotKind::Listening,
            MascotKind::Thinking,
            MascotKind::Working,
            MascotKind::Confirm,
            MascotKind::Muted,
        ];

        for kind in all {
            let sp = get_mascot(kind);
            assert_eq!(sp.width, 96, "{kind:?} width must be 96");
            assert_eq!(sp.height, 96, "{kind:?} height must be 96");
            assert_eq!(sp.premul_bgra.len(), 96 * 96 * 4);

            // Transparent squircle corners.
            for (cx, cy) in [(0usize, 0usize), (95, 0), (0, 95), (95, 95)] {
                let a = sp.premul_bgra[(cy * 96 + cx) * 4 + 3];
                assert_eq!(a, 0, "{kind:?} corner ({cx},{cy}) must be transparent");
            }

            // Center interior has opaque pixels.
            let center_a = sp.premul_bgra[(48 * 96 + 48) * 4 + 3];
            assert!(
                center_a > 200,
                "{kind:?} center alpha expected > 200, got {center_a}"
            );

            // Premultiplied invariant holds for every pixel.
            for px in sp.premul_bgra.chunks_exact(4) {
                assert!(
                    px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3],
                    "{kind:?} premultiplied invariant violated: {px:?}"
                );
            }
        }
    }

    #[test]
    fn pick_mascot_maps_all_phases_and_confirm() {
        let mut snap = IslandSnapshot::default();
        assert_eq!(pick_mascot(&snap), MascotKind::Idle);

        snap.phase = IslandPhase::Listening;
        assert_eq!(pick_mascot(&snap), MascotKind::Listening);

        snap.live_mode_active = true;
        snap.live_mic_muted = true;
        assert_eq!(pick_mascot(&snap), MascotKind::Muted);

        snap.live_mic_muted = false;
        snap.live_bg_active = true;
        assert_eq!(pick_mascot(&snap), MascotKind::Working);

        snap.live_mode_active = false;
        snap.live_bg_active = false;
        snap.phase = IslandPhase::Working;
        snap.status_line = "Thinking…".into();
        assert_eq!(pick_mascot(&snap), MascotKind::Thinking);

        snap.status_line = "Clicking Send…".into();
        assert_eq!(pick_mascot(&snap), MascotKind::Working);

        snap.phase = IslandPhase::Yielded;
        assert_eq!(pick_mascot(&snap), MascotKind::Thinking);

        snap.phase = IslandPhase::Drawer;
        assert_eq!(pick_mascot(&snap), MascotKind::Idle);

        snap.pending_confirmation = Some(PendingConfirmation {
            goal: "Send message".into(),
            risk_prob: 0.8,
            reason: "Sending external email".into(),
        });
        assert_eq!(pick_mascot(&snap), MascotKind::Confirm);
    }

    #[test]
    fn blit_mascot_premul_blends_cleanly_on_bgra_canvas() {
        let cw = 40;
        let ch = 40;
        let mut canvas = vec![0u8; (cw * ch * 4) as usize];
        // Fill with matte obsidian #0D0F13 in BGRA: (19, 15, 13, 255).
        for px in canvas.chunks_exact_mut(4) {
            px[0] = 19;
            px[1] = 15;
            px[2] = 13;
            px[3] = 255;
        }
        let sprite = get_mascot(MascotKind::Confirm);
        blit_mascot_premul(&mut canvas, cw, ch, sprite, 8, 8, 24);

        // Outside the sprite remains untouched obsidian.
        assert_eq!(&canvas[0..4], &[19, 15, 13, 255]);
        // Center of the sprite was painted with opaque mascot pixels.
        let center_idx = (20 * cw + 20) as usize * 4;
        assert_eq!(canvas[center_idx + 3], 255);
        assert_ne!(&canvas[center_idx..center_idx + 3], &[19, 15, 13]);
    }
}
