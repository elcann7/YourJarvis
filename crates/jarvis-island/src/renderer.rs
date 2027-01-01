use crate::mascots::{MascotKind, blit_mascot_premul_rgba, get_mascot, pick_mascot};
use fontdue::{Font, FontSettings};
use jarvis_core::{IslandPhase, IslandSnapshot, PendingConfirmation};
use std::sync::OnceLock;
use tiny_skia::{
    Color, FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, PixmapMut, Stroke, Transform,
};

/// Logical floating offset from the top bezel when `floating_notch == true`.
pub const FLOATING_TOP_OFFSET: f32 = 8.0;

const CARD_GAP: f32 = 8.0;

// Matte dark obsidian surfaces (zero neon slop, high contrast).
const NOTCH_BG: (u8, u8, u8) = (13, 15, 19); // #0D0F13
const CARD_BG: (u8, u8, u8) = (17, 19, 24); // #111318
const CARD_BORDER: (u8, u8, u8) = (39, 44, 56); // #272C38
const CARD_DIVIDER: (u8, u8, u8) = (31, 36, 46); // #1F242E
const INSET_BG: (u8, u8, u8) = (23, 26, 34); // #171A22
const INSET_BORDER: (u8, u8, u8) = (41, 47, 60); // #292F3C

const CONFIRM_CARD_W: f32 = 356.0;
const CONFIRM_CARD_RADIUS: f32 = 26.0;
const CONFIRM_NOTCH_W: f32 = 224.0;
const CONFIRM_NOTCH_H: f32 = 30.0;
const CONFIRM_PAD_X: f32 = 22.0;
const CONFIRM_PAD_TOP: f32 = 22.0;
const CONFIRM_PAD_BOTTOM: f32 = 18.0;
const CONFIRM_TITLE_SIZE: f32 = 16.5;
const CONFIRM_TITLE_LINE_H: f32 = 22.0;
const CONFIRM_TITLE_BODY_GAP: f32 = 8.0;
const CONFIRM_BODY_SIZE: f32 = 13.0;
const CONFIRM_BODY_LINE_H: f32 = 18.5;
const CONFIRM_BODY_BTN_GAP: f32 = 20.0;
const CONFIRM_BTN_H: f32 = 42.0;
const CONFIRM_BTN_RADIUS: f32 = 21.0;
const CONFIRM_BTN_GAP: f32 = 12.0;
const CONFIRM_BTN_FOOTER_GAP: f32 = 16.0;
const CONFIRM_FOOTER_H: f32 = 14.0;
const CONFIRM_FOOTER_SIZE: f32 = 11.5;
const CONFIRM_FOOTER_HINT: &str = "Say \"allow\" or \"göndər\", or \"ləğv et\".";
const CONFIRM_DEFAULT_BODY: &str =
    "This could delete something, change your system, or send your information elsewhere.";

const READER_CARD_W: f32 = 552.0;
const READER_NOTCH_W: f32 = 186.0;
const READER_NOTCH_H: f32 = 28.0;
const READER_HEADER_H: f32 = 44.0;
const READER_MAX_CARD_H: f32 = 380.0;
const READER_FONT_SIZE: f32 = 13.5;
const READER_LINE_H: f32 = 21.0;
const READER_PARA_GAP: f32 = 10.0;

#[derive(Debug, Clone, Copy, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && px >= self.x
            && px <= self.x + self.w
            && py >= self.y
            && py <= self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HoverTarget {
    #[default]
    None,
    Capsule,
    Stop,
    Close,
    Copy,
    Mode,
    Lang,
    Voice,
    Input,
    ConfirmApprove,
    ConfirmCancel,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HitRegions {
    pub capsule: RectF,
    pub card: RectF,
    pub btn_stop: RectF,
    pub btn_close: RectF,
    pub btn_copy: RectF,
    pub btn_mode: RectF,
    pub btn_lang: RectF,
    pub btn_voice: RectF,
    pub input_box: RectF,
    pub btn_confirm_approve: RectF,
    pub btn_confirm_cancel: RectF,
    /// Maximum vertical scroll offset in logical pixels for the Long Answer Reader Card.
    pub max_scroll: f32,
}

impl HitRegions {
    pub fn hit_test(&self, x: f32, y: f32, phase: IslandPhase) -> HoverTarget {
        if self.btn_confirm_approve.contains(x, y) {
            return HoverTarget::ConfirmApprove;
        }
        if self.btn_confirm_cancel.contains(x, y) {
            return HoverTarget::ConfirmCancel;
        }
        if self.btn_copy.contains(x, y) {
            return HoverTarget::Copy;
        }
        if self.btn_stop.contains(x, y) {
            return HoverTarget::Stop;
        }
        if self.btn_close.contains(x, y) {
            return HoverTarget::Close;
        }
        if self.btn_mode.contains(x, y) {
            return HoverTarget::Mode;
        }
        if self.btn_lang.contains(x, y) {
            return HoverTarget::Lang;
        }
        if self.btn_voice.contains(x, y) {
            return HoverTarget::Voice;
        }
        if self.input_box.contains(x, y) {
            return HoverTarget::Input;
        }
        if matches!(
            phase,
            IslandPhase::Ambient
                | IslandPhase::Answer
                | IslandPhase::Working
                | IslandPhase::Yielded
        ) && self.capsule.contains(x, y)
        {
            return HoverTarget::Capsule;
        }
        HoverTarget::None
    }

    pub fn is_interactive(target: HoverTarget) -> bool {
        !matches!(target, HoverTarget::None)
    }
}

struct FontBank {
    regular: Option<Font>,
    medium: Option<Font>,
    reader_ui: Option<Font>,
    reader_ui_bold: Option<Font>,
    fallback: Option<Font>,
}

static FONT_BANK: OnceLock<FontBank> = OnceLock::new();

fn load_first_font(paths: &[&str]) -> Option<Font> {
    for path in paths {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = Font::from_bytes(bytes, FontSettings::default())
        {
            return Some(font);
        }
    }
    None
}

fn fonts() -> &'static FontBank {
    FONT_BANK.get_or_init(|| {
        let regular = load_first_font(&[
            r"C:\Windows\Fonts\Inter-Regular.ttf",
            r"C:\Windows\Fonts\segoeuiv.ttf",
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arial.ttf",
        ]);
        let medium = load_first_font(&[
            r"C:\Windows\Fonts\Inter-Medium.ttf",
            r"C:\Windows\Fonts\Inter-SemiBold.ttf",
            r"C:\Windows\Fonts\segoeuib.ttf",
            r"C:\Windows\Fonts\segoeuiv.ttf",
            r"C:\Windows\Fonts\segoeui.ttf",
        ]);
        // Crisp native Segoe UI for Long Answer Reader & Confirm card bodies (full Azerbaijani coverage).
        let reader_ui = load_first_font(&[
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\segoeuiv.ttf",
            r"C:\Windows\Fonts\arial.ttf",
        ]);
        // Crisp native Bold Segoe UI for Confirm card title & pill button labels (full Azerbaijani coverage).
        let reader_ui_bold = load_first_font(&[
            r"C:\Windows\Fonts\segoeuib.ttf",
            r"C:\Windows\Fonts\seguisb.ttf",
            r"C:\Windows\Fonts\segoeuiv.ttf",
            r"C:\Windows\Fonts\arialbd.ttf",
            r"C:\Windows\Fonts\segoeui.ttf",
        ]);
        let fallback = load_first_font(&[
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            r"C:\Windows\Fonts\tahoma.ttf",
        ]);
        FontBank {
            regular,
            medium,
            reader_ui,
            reader_ui_bold,
            fallback,
        }
    })
}

fn regular_font() -> Option<&'static Font> {
    let bank = fonts();
    bank.regular.as_ref().or(bank.fallback.as_ref())
}

fn medium_font() -> Option<&'static Font> {
    let bank = fonts();
    bank.medium
        .as_ref()
        .or(bank.regular.as_ref())
        .or(bank.fallback.as_ref())
}

fn reader_font() -> Option<&'static Font> {
    let bank = fonts();
    bank.reader_ui
        .as_ref()
        .or(bank.regular.as_ref())
        .or(bank.fallback.as_ref())
}

fn reader_bold_font() -> Option<&'static Font> {
    let bank = fonts();
    bank.reader_ui_bold
        .as_ref()
        .or(bank.medium.as_ref())
        .or(bank.reader_ui.as_ref())
        .or(bank.fallback.as_ref())
}

fn resolve_glyph_font<'a>(primary: &'a Font, ch: char) -> &'a Font {
    if primary.lookup_glyph_index(ch) != 0 {
        return primary;
    }
    if let Some(fb) = fonts().fallback.as_ref()
        && fb.lookup_glyph_index(ch) != 0
    {
        return fb;
    }
    primary
}

fn draw_novcept_mascot(
    pm: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    size_dp: f32,
    dpi: f32,
    kind: MascotKind,
    alpha: f32,
) {
    let sprite = get_mascot(kind);
    let dst_size = (size_dp * dpi).round().max(1.0) as i32;
    let dx = (cx * dpi - dst_size as f32 * 0.5).round() as i32;
    let dy = (cy * dpi - dst_size as f32 * 0.5).round() as i32;
    let cw = pm.width() as i32;
    let ch = pm.height() as i32;
    blit_mascot_premul_rgba(pm.data_mut(), cw, ch, sprite, dx, dy, dst_size, alpha);
}

/// Returns `true` when `snap` should render the Skydive-inspired floating Long Answer Reader Card.
pub fn is_long_answer(snap: &IslandSnapshot) -> bool {
    snap.phase == IslandPhase::Answer
        && snap.pending_confirmation.is_none()
        && (snap.answer_text.chars().count() > 100 || snap.answer_text.contains('\n'))
}

#[derive(Debug, Clone)]
enum ReaderLine {
    Text(String),
    ParagraphGap,
}

fn wrap_reader_lines(text: &str, max_w: f32, font: Option<&Font>, font_size: f32) -> Vec<ReaderLine> {
    let measure = |s: &str| -> f32 {
        match font {
            Some(f) => measure_text_width(s, f, font_size),
            None => s.chars().count() as f32 * font_size * 0.54,
        }
    };

    let mut out = Vec::new();
    let mut prev_blank = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            if !out.is_empty() && !prev_blank {
                out.push(ReaderLine::ParagraphGap);
                prev_blank = true;
            }
            continue;
        }
        prev_blank = false;

        let mut current = String::new();
        for word in trimmed.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };

            if measure(&candidate) <= max_w {
                current = candidate;
                continue;
            }

            if !current.is_empty() {
                out.push(ReaderLine::Text(std::mem::take(&mut current)));
            }

            if measure(word) <= max_w {
                current = word.to_string();
            } else {
                // Hard-break long unbroken tokens (URLs, file paths) cleanly within `max_w`.
                let mut chunk = String::new();
                for ch in word.chars() {
                    let mut next = chunk.clone();
                    next.push(ch);
                    if measure(&next) > max_w && !chunk.is_empty() {
                        out.push(ReaderLine::Text(chunk));
                        chunk = ch.to_string();
                    } else {
                        chunk = next;
                    }
                }
                current = chunk;
            }
        }
        if !current.is_empty() {
            out.push(ReaderLine::Text(current));
        }
    }

    if out.is_empty() {
        out.push(ReaderLine::Text(String::new()));
    }
    out
}

fn measure_reader_content_height(lines: &[ReaderLine]) -> f32 {
    let mut h = 0.0;
    for line in lines {
        h += match line {
            ReaderLine::Text(_) => READER_LINE_H,
            ReaderLine::ParagraphGap => READER_PARA_GAP,
        };
    }
    h.max(READER_LINE_H)
}

struct ConfirmLayout {
    title_lines: Vec<String>,
    body_lines: Vec<String>,
    card_h: f32,
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_confirm_title(pending: &PendingConfirmation, fallback_text: &str) -> String {
    const MAX_TITLE_CHARS: usize = 72;

    let goal = collapse_whitespace(pending.goal.trim());
    let raw = if !goal.is_empty() {
        goal
    } else {
        let reason = collapse_whitespace(pending.reason.trim());
        if !reason.is_empty() {
            reason
        } else {
            let fb = collapse_whitespace(fallback_text.trim());
            if !fb.is_empty() {
                fb
            } else {
                return "Allow this action?".to_string();
            }
        }
    };

    let cleaned = raw
        .trim()
        .trim_end_matches(['.', '!', ':', ';', ',', ' '])
        .to_string();
    if cleaned.is_empty() {
        return "Allow this action?".to_string();
    }

    let base = cleaned.trim_end_matches('?').trim_end();
    if base.is_empty() {
        return "Allow this action?".to_string();
    }

    if base.chars().count() + 1 <= MAX_TITLE_CHARS {
        return format!("{base}?");
    }

    let budget = MAX_TITLE_CHARS.saturating_sub(2);
    let mut cut_byte = 0usize;
    let mut last_space_byte = 0usize;
    for (idx, ch) in base.char_indices().take(budget) {
        if ch.is_whitespace() {
            last_space_byte = idx;
        }
        cut_byte = idx + ch.len_utf8();
    }
    let slice = if last_space_byte >= cut_byte / 2 {
        &base[..last_space_byte]
    } else {
        &base[..cut_byte]
    };
    let trimmed =
        slice.trim_end_matches([' ', '.', ',', ':', ';', '!', '-', '—', '–', '"', '\'']);
    format!("{trimmed}…?")
}

fn strip_confirm_boilerplate(raw: &str) -> String {
    let text = collapse_whitespace(raw.trim());
    if text.is_empty() {
        return String::new();
    }
    let lower = text.to_ascii_lowercase();
    let markers = [
        "click approve & run",
        "click approve / send",
        "click approve",
        "reply \"göndər",
        "say \"göndər",
    ];
    let mut cut_at = text.len();
    for marker in markers {
        if let Some(pos) = lower.find(marker) {
            cut_at = cut_at.min(pos);
        }
    }
    text[..cut_at]
        .trim()
        .trim_end_matches([' ', '-', '—', '–', '|'])
        .to_string()
}

fn normalize_confirm_cmp(s: &str) -> String {
    s.trim()
        .trim_matches(['"', '\'', '.', '?', '!', ':', ';', ' '])
        .to_ascii_lowercase()
}

fn format_confirm_body(pending: &PendingConfirmation, title: &str) -> String {
    let cleaned = strip_confirm_boilerplate(&pending.reason);
    if cleaned.is_empty() {
        return CONFIRM_DEFAULT_BODY.to_string();
    }

    let low = cleaned.to_ascii_lowercase();
    if low.starts_with("risk detected (") || low.starts_with("approval needed (") {
        return CONFIRM_DEFAULT_BODY.to_string();
    }

    let cmp_clean = normalize_confirm_cmp(&cleaned);
    let cmp_goal = normalize_confirm_cmp(&pending.goal);
    let cmp_title = normalize_confirm_cmp(title);
    if cmp_clean.is_empty() || cmp_clean == cmp_goal || cmp_clean == cmp_title {
        return CONFIRM_DEFAULT_BODY.to_string();
    }

    cleaned
}

fn layout_confirm_card(pending: &PendingConfirmation, fallback_text: &str) -> ConfirmLayout {
    let body_w = CONFIRM_CARD_W - CONFIRM_PAD_X * 2.0;
    let title = format_confirm_title(pending, fallback_text);
    let title_lines =
        wrap_text_with_font(&title, body_w, reader_bold_font(), CONFIRM_TITLE_SIZE, 2);

    let body = format_confirm_body(pending, &title);
    let body_lines = wrap_text_with_font(&body, body_w, reader_font(), CONFIRM_BODY_SIZE, 3);

    let h = CONFIRM_PAD_TOP
        + (title_lines.len().max(1) as f32) * CONFIRM_TITLE_LINE_H
        + CONFIRM_TITLE_BODY_GAP
        + (body_lines.len().max(1) as f32) * CONFIRM_BODY_LINE_H
        + CONFIRM_BODY_BTN_GAP
        + CONFIRM_BTN_H
        + CONFIRM_BTN_FOOTER_GAP
        + CONFIRM_FOOTER_H
        + CONFIRM_PAD_BOTTOM;

    ConfirmLayout {
        title_lines,
        body_lines,
        card_h: h.clamp(176.0, 290.0),
    }
}

/// Target logical notch/overlay dimensions `(width, height, corner_radius)` for each island state.
pub fn target_geometry(snap: &IslandSnapshot) -> (f32, f32, f32) {
    if let Some(ref pending) = snap.pending_confirmation {
        let layout = layout_confirm_card(pending, &snap.answer_text);
        return (
            CONFIRM_CARD_W,
            CONFIRM_NOTCH_H + CARD_GAP + layout.card_h,
            CONFIRM_CARD_RADIUS,
        );
    }

    if is_long_answer(snap) {
        let body_max_w = READER_CARD_W - 42.0;
        let lines = wrap_reader_lines(&snap.answer_text, body_max_w, reader_font(), READER_FONT_SIZE);
        let content_h = measure_reader_content_height(&lines);
        let card_h = (READER_HEADER_H + 12.0 + content_h + 14.0).clamp(116.0, READER_MAX_CARD_H);
        return (
            READER_CARD_W,
            READER_NOTCH_H + CARD_GAP + card_h,
            16.0,
        );
    }

    match snap.phase {
        IslandPhase::Ambient => {
            let r = if snap.floating_notch { 13.0 } else { 14.0 };
            (166.0, 26.0, r)
        }
        IslandPhase::Listening => {
            if snap.live_mode_active && snap.live_bg_active {
                (384.0, 38.0, 18.0)
            } else {
                (348.0, 38.0, 18.0)
            }
        }
        IslandPhase::Working | IslandPhase::Yielded => (368.0, 38.0, 18.0),
        IslandPhase::Drawer => (480.0, 92.0, 20.0),
        IslandPhase::Answer => {
            let w = 420.0;
            let text_max_w = w - 46.0 - 42.0;
            let font_sz = 12.5;
            let line_h = 17.5;
            let lines = wrap_text(&snap.answer_text, text_max_w, font_sz, 4);
            let show_header = has_answer_header(snap, lines.len());
            let top_pad = if show_header { 30.0 } else { 13.0 };
            let bot_pad = 13.0;
            let h = (top_pad + lines.len().max(1) as f32 * line_h + bot_pad).clamp(48.0, 132.0);
            let r = if h <= 54.0 { 18.0 } else { 20.0 };
            (w, h, r)
        }
    }
}

fn has_answer_header(snap: &IslandSnapshot, line_count: usize) -> bool {
    let s = snap.status_line.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("Ready") {
        return false;
    }
    line_count >= 2 || s.len() <= 40
}

/// Renders the Notch (and any anchored floating Confirm / Reader card) into a reusable
/// premultiplied RGBA buffer with default scroll & copy state.
#[allow(clippy::too_many_arguments)]
pub fn render_notch_into(
    buf: &mut Vec<u8>,
    snap: &IslandSnapshot,
    cap_w: f32,
    cap_h: f32,
    radius: f32,
    dpi_scale: f32,
    elapsed_t: f32,
    wave12: &[f32; 12],
    hover: HoverTarget,
) -> (u32, u32, HitRegions) {
    render_notch_with_state(
        buf,
        snap,
        cap_w,
        cap_h,
        radius,
        dpi_scale,
        elapsed_t,
        wave12,
        hover,
        0.0,
        false,
    )
}

/// Renders the Notch (and any anchored floating Confirm / Reader card) into a reusable
/// premultiplied RGBA buffer, including vertical scroll offset and clipboard copy feedback.
#[allow(clippy::too_many_arguments)]
pub fn render_notch_with_state(
    buf: &mut Vec<u8>,
    snap: &IslandSnapshot,
    cap_w: f32,
    cap_h: f32,
    radius: f32,
    dpi_scale: f32,
    elapsed_t: f32,
    wave12: &[f32; 12],
    hover: HoverTarget,
    scroll_y: f32,
    copied_feedback: bool,
) -> (u32, u32, HitRegions) {
    let px_w = ((cap_w * dpi_scale).round() as u32).max(16);
    let px_h = ((cap_h * dpi_scale).round() as u32).max(16);
    let byte_len = (px_w as usize) * (px_h as usize) * 4;
    if buf.len() < byte_len {
        buf.resize(byte_len, 0);
    }
    buf[..byte_len].fill(0);

    let mut pm = PixmapMut::from_bytes(&mut buf[..byte_len], px_w, px_h)
        .expect("valid premultiplied pixmap buffer");

    let mut hits = HitRegions::default();

    let (target_w, _, _) = target_geometry(snap);
    let open_frac = if snap.phase == IslandPhase::Ambient && snap.pending_confirmation.is_none() {
        1.0
    } else {
        let span = (target_w - 166.0).max(1.0);
        let progress = ((cap_w - 166.0) / span).clamp(0.0, 1.0);
        smoothstep(((progress - 0.25) / 0.75).clamp(0.0, 1.0))
    };

    // Priority 1: Flagship Send / Confirm Floating Card anchored below the Notch.
    if let Some(ref pending) = snap.pending_confirmation {
        render_confirm_floating_card(
            &mut pm,
            snap,
            pending,
            cap_w,
            cap_h,
            dpi_scale,
            open_frac,
            hover,
            &mut hits,
        );
        return (px_w, px_h, hits);
    }

    // Priority 2: Readable Long AI Answer Floating Reader Card anchored below the Notch.
    if is_long_answer(snap) {
        render_answer_reader_card(
            &mut pm,
            snap,
            cap_w,
            cap_h,
            dpi_scale,
            open_frac,
            hover,
            scroll_y,
            copied_feedback,
            &mut hits,
        );
        return (px_w, px_h, hits);
    }

    // Standard compact matte obsidian Notch pill.
    let w_px = px_w as f32;
    let h_px = px_h as f32;
    let r_px = (radius * dpi_scale).max(4.0);
    if let Some(body) = notch_body_path(w_px, h_px, r_px, snap.floating_notch) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(NOTCH_BG.0, NOTCH_BG.1, NOTCH_BG.2, 255));
        paint.anti_alias = true;
        pm.fill_path(&body, &paint, FillRule::Winding, Transform::identity(), None);
    }

    hits.capsule = RectF::new(0.0, 0.0, cap_w, cap_h);

    match snap.phase {
        IslandPhase::Ambient => {
            render_ambient(&mut pm, snap, cap_w, cap_h, dpi_scale, hover);
        }
        IslandPhase::Listening => {
            render_listening(
                &mut pm,
                snap,
                cap_w,
                cap_h,
                dpi_scale,
                elapsed_t,
                wave12,
                open_frac,
                hover,
                &mut hits,
            );
        }
        IslandPhase::Working | IslandPhase::Yielded => {
            render_working_or_yielded(
                &mut pm,
                snap,
                cap_w,
                cap_h,
                dpi_scale,
                open_frac,
                hover,
                &mut hits,
            );
        }
        IslandPhase::Answer => {
            render_compact_answer(
                &mut pm,
                snap,
                cap_w,
                cap_h,
                dpi_scale,
                open_frac,
                hover,
                &mut hits,
            );
        }
        IslandPhase::Drawer => {
            render_drawer(
                &mut pm,
                snap,
                cap_w,
                cap_h,
                dpi_scale,
                elapsed_t,
                open_frac,
                hover,
                &mut hits,
            );
        }
    }

    (px_w, px_h, hits)
}

fn draw_top_anchor_notch(
    pm: &mut PixmapMut<'_>,
    cap_w: f32,
    notch_w: f32,
    notch_h: f32,
    floating: bool,
    dpi: f32,
) -> (f32, f32) {
    let w = notch_w.min(cap_w);
    let x = ((cap_w - w) * 0.5).max(0.0);
    let r = if floating { 13.0 } else { 14.0 };
    let tf = Transform::from_scale(dpi, dpi);
    if let Some(body) = notch_body_path_at(x, 0.0, w, notch_h, r, floating) {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(NOTCH_BG.0, NOTCH_BG.1, NOTCH_BG.2, 255));
        paint.anti_alias = true;
        pm.fill_path(&body, &paint, FillRule::Winding, tf, None);
    }
    (x, w)
}

fn draw_floating_obsidian_card(
    pm: &mut PixmapMut<'_>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    border_rgb: (u8, u8, u8),
    alpha_u8: u8,
    dpi: f32,
) {
    if h < 12.0 || w < 12.0 {
        return;
    }
    let tf = Transform::from_scale(dpi, dpi);
    if let Some(path) = rounded_rect_path(x + 0.5, y + 0.5, w - 1.0, h - 1.0, radius) {
        let mut fill = Paint::default();
        fill.set_color(Color::from_rgba8(CARD_BG.0, CARD_BG.1, CARD_BG.2, alpha_u8));
        fill.anti_alias = true;
        pm.fill_path(&path, &fill, FillRule::Winding, tf, None);

        let mut stroke = Paint::default();
        stroke.set_color(Color::from_rgba8(
            border_rgb.0,
            border_rgb.1,
            border_rgb.2,
            alpha_u8,
        ));
        stroke.anti_alias = true;
        pm.stroke_path(
            &path,
            &stroke,
            &Stroke {
                width: 1.0,
                ..Stroke::default()
            },
            tf,
            None,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_confirm_floating_card(
    pm: &mut PixmapMut<'_>,
    snap: &IslandSnapshot,
    pending: &PendingConfirmation,
    cap_w: f32,
    cap_h: f32,
    dpi: f32,
    alpha_f: f32,
    hover: HoverTarget,
    hits: &mut HitRegions,
) {
    let tf = Transform::from_scale(dpi, dpi);

    // 1. Sleek top Notch anchor strip with amber Mascot.
    let (notch_x, notch_w) = draw_top_anchor_notch(
        pm,
        cap_w,
        CONFIRM_NOTCH_W,
        CONFIRM_NOTCH_H,
        snap.floating_notch,
        dpi,
    );
    let notch_cy = CONFIRM_NOTCH_H * 0.5;
    draw_novcept_mascot(
        pm,
        notch_x + 21.0,
        notch_cy,
        20.0,
        dpi,
        MascotKind::Confirm,
        1.0,
    );
    if let Some(mfont) = medium_font() {
        let hdr = "Send / Confirm";
        draw_text_line(
            pm,
            mfont,
            hdr,
            notch_x + 38.0,
            notch_cy + 4.0,
            11.5,
            (241, 245, 249, 245),
            dpi,
        );
    }
    draw_circle(
        pm,
        notch_x + notch_w - 18.0,
        notch_cy,
        3.2,
        Color::from_rgba8(245, 158, 11, 235),
        tf,
    );

    // 2. Anchored floating Apple iOS-style pitch-black Confirm Card right below the Notch.
    let card_y = CONFIRM_NOTCH_H + CARD_GAP;
    let card_h = (cap_h - card_y).max(0.0);
    if card_h < 24.0 {
        return;
    }

    let alpha_u8 = (alpha_f * 255.0).round().clamp(0.0, 255.0) as u8;
    let card_alpha = (255.0 * alpha_f.max(0.25)).round().min(255.0) as u8;
    if let Some(path) = rounded_rect_path(
        0.5,
        card_y + 0.5,
        (cap_w - 1.0).max(1.0),
        (card_h - 1.0).max(1.0),
        CONFIRM_CARD_RADIUS,
    ) {
        let mut fill = Paint::default();
        fill.set_color(Color::from_rgba8(0, 0, 0, card_alpha));
        fill.anti_alias = true;
        pm.fill_path(&path, &fill, FillRule::Winding, tf, None);

        let stroke_alpha = (255.0 * 0.11 * alpha_f).round().clamp(0.0, 255.0) as u8;
        if stroke_alpha > 0 {
            let mut stroke = Paint::default();
            stroke.set_color(Color::from_rgba8(255, 255, 255, stroke_alpha));
            stroke.anti_alias = true;
            pm.stroke_path(
                &path,
                &stroke,
                &Stroke {
                    width: 1.0,
                    ..Stroke::default()
                },
                tf,
                None,
            );
        }
    }
    hits.card = RectF::new(0.0, card_y, cap_w, card_h);

    if alpha_f <= 0.05 || card_h < 96.0 {
        return;
    }

    let layout = layout_confirm_card(pending, &snap.answer_text);
    let btn_y = card_y + card_h
        - CONFIRM_PAD_BOTTOM
        - CONFIRM_FOOTER_H
        - CONFIRM_BTN_FOOTER_GAP
        - CONFIRM_BTN_H;
    let footer_baseline = btn_y + CONFIRM_BTN_H + CONFIRM_BTN_FOOTER_GAP + 10.5;

    // Crisp bold white title (16.5px Bold Segoe UI, 1-2 lines max, left-aligned).
    let mut y_cursor = card_y + CONFIRM_PAD_TOP;
    if let Some(bfont) = reader_bold_font() {
        for line in &layout.title_lines {
            let baseline = y_cursor + 15.5;
            if baseline + 8.0 > btn_y {
                break;
            }
            draw_text_line(
                pm,
                bfont,
                line,
                CONFIRM_PAD_X,
                baseline,
                CONFIRM_TITLE_SIZE,
                (255, 255, 255, alpha_u8),
                dpi,
            );
            y_cursor += CONFIRM_TITLE_LINE_H;
        }
    }

    // Calm muted gray body (#9CA3AF, 13.0px Regular Segoe UI, 2-3 lines max).
    y_cursor += CONFIRM_TITLE_BODY_GAP;
    if let Some(rfont) = reader_font() {
        for line in &layout.body_lines {
            let baseline = y_cursor + 12.5;
            if baseline + 8.0 > btn_y {
                break;
            }
            draw_text_line(
                pm,
                rfont,
                line,
                CONFIRM_PAD_X,
                baseline,
                CONFIRM_BODY_SIZE,
                (156, 163, 175, alpha_u8),
                dpi,
            );
            y_cursor += CONFIRM_BODY_LINE_H;
        }
    }

    // Side-by-side equal 50/50 full-pill buttons (height 42px, radius 21.0, gap 12px).
    if btn_y >= card_y + 20.0 {
        let total_btn_w = (cap_w - CONFIRM_PAD_X * 2.0 - CONFIRM_BTN_GAP).max(40.0);
        let btn_w = total_btn_w * 0.5;
        let cancel_x = CONFIRM_PAD_X;
        let approve_x = cancel_x + btn_w + CONFIRM_BTN_GAP;

        hits.btn_confirm_cancel = RectF::new(cancel_x, btn_y, btn_w, CONFIRM_BTN_H);
        hits.btn_confirm_approve = RectF::new(approve_x, btn_y, btn_w, CONFIRM_BTN_H);

        let can_hov = hover == HoverTarget::ConfirmCancel;
        let app_hov = hover == HoverTarget::ConfirmApprove;

        // Left: Deny (soft charcoal pill #232326, hover #2E2E33).
        if let Some(p_can) =
            rounded_rect_path(cancel_x, btn_y, btn_w, CONFIRM_BTN_H, CONFIRM_BTN_RADIUS)
        {
            let fill_rgb = if can_hov { (46, 46, 51) } else { (35, 35, 38) };
            let mut p = Paint::default();
            p.set_color(Color::from_rgba8(fill_rgb.0, fill_rgb.1, fill_rgb.2, alpha_u8));
            p.anti_alias = true;
            pm.fill_path(&p_can, &p, FillRule::Winding, tf, None);
        }

        // Right: Allow (Apple iOS Blue #0A84FF, hover #2997FF).
        if let Some(p_app) =
            rounded_rect_path(approve_x, btn_y, btn_w, CONFIRM_BTN_H, CONFIRM_BTN_RADIUS)
        {
            let fill_rgb = if app_hov {
                (41, 151, 255)
            } else {
                (10, 132, 255)
            };
            let mut p = Paint::default();
            p.set_color(Color::from_rgba8(fill_rgb.0, fill_rgb.1, fill_rgb.2, alpha_u8));
            p.anti_alias = true;
            pm.fill_path(&p_app, &p, FillRule::Winding, tf, None);
        }

        if let Some(bfont) = reader_bold_font() {
            let label_sz = 14.5;
            let label_y = btn_y + CONFIRM_BTN_H * 0.5 + 5.0;

            let deny_lbl = "Deny";
            let deny_w = measure_text_width(deny_lbl, bfont, label_sz);
            draw_text_line(
                pm,
                bfont,
                deny_lbl,
                cancel_x + (btn_w - deny_w) * 0.5,
                label_y,
                label_sz,
                (255, 255, 255, alpha_u8),
                dpi,
            );

            let allow_lbl = "Allow";
            let allow_w = measure_text_width(allow_lbl, bfont, label_sz);
            draw_text_line(
                pm,
                bfont,
                allow_lbl,
                approve_x + (btn_w - allow_w) * 0.5,
                label_y,
                label_sz,
                (255, 255, 255, alpha_u8),
                dpi,
            );
        }

        // Centered subtle voice hint below buttons (11.5px #8E8E93).
        if let Some(rfont) = reader_font() {
            let hint_w = measure_text_width(CONFIRM_FOOTER_HINT, rfont, CONFIRM_FOOTER_SIZE);
            let hint_x = ((cap_w - hint_w) * 0.5).max(CONFIRM_PAD_X);
            draw_text_line(
                pm,
                rfont,
                CONFIRM_FOOTER_HINT,
                hint_x,
                footer_baseline,
                CONFIRM_FOOTER_SIZE,
                (142, 142, 147, alpha_u8),
                dpi,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_answer_reader_card(
    pm: &mut PixmapMut<'_>,
    snap: &IslandSnapshot,
    cap_w: f32,
    cap_h: f32,
    dpi: f32,
    alpha_f: f32,
    hover: HoverTarget,
    scroll_y: f32,
    copied_feedback: bool,
    hits: &mut HitRegions,
) {
    let tf = Transform::from_scale(dpi, dpi);

    // 1. Sleek top Notch anchor strip (clickable to open Drawer for follow-up).
    let (notch_x, notch_w) = draw_top_anchor_notch(
        pm,
        cap_w,
        READER_NOTCH_W,
        READER_NOTCH_H,
        snap.floating_notch,
        dpi,
    );
    hits.capsule = RectF::new(notch_x, 0.0, notch_w, READER_NOTCH_H);
    let notch_cy = READER_NOTCH_H * 0.5;
    draw_novcept_mascot(
        pm,
        notch_x + 20.0,
        notch_cy,
        19.0,
        dpi,
        MascotKind::Idle,
        1.0,
    );
    if let Some(mfont) = medium_font() {
        draw_text_line(
            pm,
            mfont,
            "Novcept",
            notch_x + 36.0,
            notch_cy + 3.8,
            11.0,
            (203, 213, 225, 235),
            dpi,
        );
    }
    let dot_col = if hover == HoverTarget::Capsule {
        Color::from_rgba8(226, 232, 240, 230)
    } else {
        Color::from_rgba8(100, 116, 139, 200)
    };
    draw_circle(pm, notch_x + notch_w - 16.0, notch_cy, 2.2, dot_col, tf);

    // 2. Skydive-inspired matte obsidian floating Reader Card.
    let card_y = READER_NOTCH_H + CARD_GAP;
    let card_h = (cap_h - card_y).max(0.0);
    if card_h < 24.0 {
        return;
    }

    let alpha_u8 = (alpha_f * 255.0).round() as u8;
    let card_alpha = (252.0 * alpha_f.max(0.25)).round().min(255.0) as u8;
    draw_floating_obsidian_card(
        pm,
        0.0,
        card_y,
        cap_w,
        card_h,
        16.0,
        CARD_BORDER,
        card_alpha,
        dpi,
    );
    hits.card = RectF::new(0.0, card_y, cap_w, card_h);

    if alpha_f <= 0.05 || card_h < 68.0 {
        return;
    }

    // Header bar: Mascot + "Novcept" + Copy button + × close button.
    let pad_x = 16.0;
    let hdr_cy = card_y + READER_HEADER_H * 0.5;
    draw_novcept_mascot(
        pm,
        pad_x + 12.0,
        hdr_cy,
        24.0,
        dpi,
        MascotKind::Idle,
        alpha_f,
    );

    let close_size = 26.0;
    let close_x = cap_w - pad_x - close_size;
    let close_y = card_y + (READER_HEADER_H - close_size) * 0.5;
    hits.btn_close = RectF::new(close_x, close_y, close_size, close_size);

    let copy_w = if copied_feedback { 68.0 } else { 58.0 };
    let copy_h = 26.0;
    let copy_x = close_x - 8.0 - copy_w;
    let copy_y = close_y;
    hits.btn_copy = RectF::new(copy_x, copy_y, copy_w, copy_h);

    if let Some(mfont) = medium_font() {
        let title_x = pad_x + 32.0;
        draw_text_line(
            pm,
            mfont,
            "Novcept",
            title_x,
            hdr_cy + 4.6,
            13.5,
            (248, 250, 252, alpha_u8),
            dpi,
        );

        let st = snap.status_line.trim();
        if !st.is_empty()
            && !st.eq_ignore_ascii_case("Ready")
            && !st.eq_ignore_ascii_case("Completed")
        {
            let tw = measure_text_width("Novcept", mfont, 13.5);
            let sub_x = title_x + tw + 8.0;
            let max_sub_w = (copy_x - 12.0 - sub_x).max(0.0);
            if max_sub_w > 36.0
                && let Some(rfont) = reader_font()
            {
                let shown = truncate_head(&format!("· {st}"), rfont, 11.5, max_sub_w);
                draw_text_line(
                    pm,
                    rfont,
                    &shown,
                    sub_x,
                    hdr_cy + 4.0,
                    11.5,
                    (128, 139, 158, alpha_u8),
                    dpi,
                );
            }
        }
    }

    // Copy pill button.
    let copy_hov = hover == HoverTarget::Copy;
    if let Some(p_copy) = rounded_rect_path(copy_x, copy_y, copy_w, copy_h, 8.0) {
        let (fill_rgb, border_rgb, fg_rgb, label) = if copied_feedback {
            ((15, 46, 35), (16, 185, 129), (110, 231, 183), "Copied")
        } else if copy_hov {
            ((38, 44, 56), (71, 85, 105), (248, 250, 252), "Copy")
        } else {
            ((28, 32, 41), (47, 53, 67), (203, 213, 225), "Copy")
        };
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(fill_rgb.0, fill_rgb.1, fill_rgb.2, alpha_u8));
        p.anti_alias = true;
        pm.fill_path(&p_copy, &p, FillRule::Winding, tf, None);

        let mut st = Paint::default();
        st.set_color(Color::from_rgba8(
            border_rgb.0,
            border_rgb.1,
            border_rgb.2,
            alpha_u8,
        ));
        st.anti_alias = true;
        pm.stroke_path(
            &p_copy,
            &st,
            &Stroke {
                width: 1.0,
                ..Stroke::default()
            },
            tf,
            None,
        );

        if let Some(mfont) = medium_font() {
            let lw = measure_text_width(label, mfont, 11.0);
            draw_text_line(
                pm,
                mfont,
                label,
                copy_x + (copy_w - lw) * 0.5,
                copy_y + 16.8,
                11.0,
                (fg_rgb.0, fg_rgb.1, fg_rgb.2, alpha_u8),
                dpi,
            );
        }
    }

    // Close × button.
    let close_hov = hover == HoverTarget::Close;
    if close_hov && let Some(p_cl) = rounded_rect_path(close_x, close_y, close_size, close_size, 8.0) {
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(42, 47, 59, alpha_u8));
        p.anti_alias = true;
        pm.fill_path(&p_cl, &p, FillRule::Winding, tf, None);
    }
    let close_rgb = if close_hov {
        (248, 250, 252)
    } else {
        (148, 163, 184)
    };
    draw_close_icon(
        pm,
        close_x + close_size * 0.5,
        close_y + close_size * 0.5,
        dpi,
        close_rgb,
        alpha_u8,
    );

    // Header separator.
    let sep_y = card_y + READER_HEADER_H;
    draw_hline(pm, 1.0, cap_w - 1.0, sep_y, CARD_DIVIDER, alpha_u8, dpi);

    // Scrollable Segoe UI body viewport.
    let body_x = 18.0;
    let body_max_w = (cap_w - 42.0).max(80.0);
    let body_top = sep_y + 12.0;
    let body_bottom = card_y + card_h - 14.0;
    let viewport_h = (body_bottom - body_top).max(20.0);

    let rfont = reader_font();
    let lines = wrap_reader_lines(&snap.answer_text, body_max_w, rfont, READER_FONT_SIZE);
    let content_h = measure_reader_content_height(&lines);
    let max_scroll = (content_h - viewport_h).max(0.0);
    hits.max_scroll = max_scroll;
    let clamped_scroll = scroll_y.clamp(0.0, max_scroll);

    if let Some(font) = rfont {
        let mut y_cursor = body_top - clamped_scroll;
        for line in &lines {
            match line {
                ReaderLine::Text(txt) => {
                    let line_top = y_cursor;
                    let line_bot = y_cursor + READER_LINE_H;
                    if line_bot >= body_top && line_top <= body_bottom {
                        let baseline = y_cursor + READER_FONT_SIZE;
                        draw_text_line_clipped(
                            pm,
                            font,
                            txt,
                            body_x,
                            baseline,
                            READER_FONT_SIZE,
                            (241, 245, 249, alpha_u8),
                            dpi,
                            body_top,
                            body_bottom,
                        );
                    }
                    y_cursor += READER_LINE_H;
                }
                ReaderLine::ParagraphGap => {
                    y_cursor += READER_PARA_GAP;
                }
            }
        }
    }

    // Subtle vertical scrollbar indicator when content overflows.
    if max_scroll > 0.5 && viewport_h > 36.0 {
        let track_x = cap_w - 9.5;
        let track_w = 3.5;
        let track_y = body_top + 2.0;
        let track_h = (viewport_h - 4.0).max(24.0);

        if let Some(track) = rounded_rect_path(track_x, track_y, track_w, track_h, track_w * 0.5) {
            let mut p = Paint::default();
            p.set_color(Color::from_rgba8(29, 33, 43, alpha_u8));
            p.anti_alias = true;
            pm.fill_path(&track, &p, FillRule::Winding, tf, None);
        }

        let thumb_frac = (viewport_h / content_h).clamp(0.12, 1.0);
        let thumb_h = (track_h * thumb_frac).clamp(24.0, track_h);
        let scroll_ratio = (clamped_scroll / max_scroll).clamp(0.0, 1.0);
        let thumb_y = track_y + (track_h - thumb_h) * scroll_ratio;

        if let Some(thumb) = rounded_rect_path(track_x, thumb_y, track_w, thumb_h, track_w * 0.5) {
            let mut p = Paint::default();
            p.set_color(Color::from_rgba8(92, 104, 126, alpha_u8));
            p.anti_alias = true;
            pm.fill_path(&thumb, &p, FillRule::Winding, tf, None);
        }
    }
}

fn render_ambient(
    pm: &mut PixmapMut<'_>,
    snap: &IslandSnapshot,
    cap_w: f32,
    cap_h: f32,
    dpi: f32,
    hover: HoverTarget,
) {
    let hovered = hover == HoverTarget::Capsule;
    let cy = cap_h * 0.5;

    // Left: crisp Novcept Mascot sprite.
    draw_novcept_mascot(pm, 21.0, cy, 20.0, dpi, pick_mascot(snap), 1.0);

    // Center: ultra-subtle hardware status indicator.
    let tf = Transform::from_scale(dpi, dpi);
    let dot_x = cap_w * 0.5;
    if let Some(ring) = PathBuilder::from_circle(dot_x, cy, 3.6) {
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(24, 26, 32, 255));
        p.anti_alias = true;
        pm.fill_path(&ring, &p, FillRule::Winding, tf, None);
    }
    let dot_col = if snap.last_error.is_some() {
        Color::from_rgba8(245, 158, 11, 210)
    } else if hovered {
        Color::from_rgba8(161, 168, 180, 235)
    } else {
        Color::from_rgba8(82, 88, 100, 210)
    };
    draw_circle(pm, dot_x, cy, 1.85, dot_col, tf);

    // Right: clean vector microphone icon.
    let mic_x = (cap_w - 21.0).max(46.0);
    let mic_rgb = if hovered { (244, 244, 245) } else { (161, 161, 170) };
    draw_mic_icon(pm, mic_x, cy, dpi, mic_rgb, 255, false);
}

#[allow(clippy::too_many_arguments)]
fn render_listening(
    pm: &mut PixmapMut<'_>,
    snap: &IslandSnapshot,
    cap_w: f32,
    cap_h: f32,
    dpi: f32,
    elapsed_t: f32,
    wave12: &[f32; 12],
    alpha_f: f32,
    hover: HoverTarget,
    hits: &mut HitRegions,
) {
    let tf = Transform::from_scale(dpi, dpi);
    let cy = cap_h * 0.5;

    // Left: Novcept Mascot sprite (Listening / Muted / Working in Live BG).
    draw_novcept_mascot(pm, 21.0, cy, 25.0, dpi, pick_mascot(snap), 1.0);

    if alpha_f <= 0.02 {
        return;
    }
    let alpha_u8 = (alpha_f * 255.0).round() as u8;

    // Refined monochrome 12-bar live audio waveform.
    let wave_x0 = 36.0;
    let bar_w = 1.9;
    let bar_step = 3.7;
    for (i, &lvl) in wave12.iter().enumerate() {
        let u = i as f32 / 11.0;
        let bell = (u * std::f32::consts::PI).sin().powf(0.75).max(0.28);
        let breath = 0.10 + 0.08 * (elapsed_t * 4.4 + i as f32 * 0.62).sin().abs();
        let amp = (lvl * 1.15).max(breath).min(1.0);
        let bh = (3.0 + bell * amp * 16.5).clamp(2.8, 19.5);
        let bx = wave_x0 + i as f32 * bar_step;
        let by = cy - bh * 0.5;
        let shade = (168.0 + 84.0 * (amp * bell).clamp(0.0, 1.0)).round() as u8;
        if let Some(bar) = rounded_rect_path(bx, by, bar_w, bh, bar_w * 0.5) {
            let mut p = Paint::default();
            p.set_color(Color::from_rgba8(shade, shade, shade.saturating_add(2), alpha_u8));
            p.anti_alias = true;
            pm.fill_path(&bar, &p, FillRule::Winding, tf, None);
        }
    }

    // Live streaming transcript + subtle unified LIVE / MUTED pill.
    let text_x = 90.0;
    let stop_cx = cap_w - 20.0;
    let live_badge_w = if snap.live_mode_active && snap.live_mic_muted {
        54.0
    } else if snap.live_mode_active {
        40.0
    } else {
        0.0
    };
    let live_badge_reserve = if live_badge_w > 0.0 {
        live_badge_w + 8.0
    } else {
        0.0
    };
    let max_text_w = (stop_cx - 18.0 - live_badge_reserve - text_x).max(24.0);
    let trimmed = snap.live_transcript.trim();
    if let Some(font) = regular_font() {
        let (shown, rgb) = if !trimmed.is_empty() {
            (truncate_tail(trimmed, font, 12.5, max_text_w), (244, 244, 245))
        } else if snap.live_mode_active && snap.live_bg_active {
            let bg = snap.live_bg_status.trim();
            let fallback = if bg.is_empty() { "Working…" } else { bg };
            (truncate_head(fallback, font, 12.0, max_text_w), (228, 232, 240))
        } else if snap.live_mode_active {
            let status_t = snap.status_line.trim();
            let fallback = if status_t.is_empty() {
                "Live · Listening…"
            } else {
                status_t
            };
            (truncate_head(fallback, font, 12.0, max_text_w), (212, 214, 222))
        } else {
            ("Listening…".to_string(), (142, 142, 150))
        };
        draw_text_line(
            pm,
            font,
            &shown,
            text_x,
            cy + 4.3,
            12.5,
            (rgb.0, rgb.1, rgb.2, alpha_u8),
            dpi,
        );
    }

    if snap.live_mode_active {
        let bx = stop_cx - 16.0 - live_badge_w;
        let by = cy - 9.0;
        let (bg_col, dot_col, txt_col, label) = if snap.live_mic_muted {
            (
                Color::from_rgba8(32, 34, 40, alpha_u8),
                Color::from_rgba8(148, 163, 184, alpha_u8),
                (203, 213, 225),
                "MUTED",
            )
        } else {
            (
                Color::from_rgba8(16, 46, 36, alpha_u8),
                Color::from_rgba8(52, 211, 153, alpha_u8),
                (167, 243, 208),
                "LIVE",
            )
        };
        if let Some(pill) = rounded_rect_path(bx, by, live_badge_w, 18.0, 9.0) {
            let mut p = Paint::default();
            p.set_color(bg_col);
            p.anti_alias = true;
            pm.fill_path(&pill, &p, FillRule::Winding, tf, None);
        }
        draw_circle(pm, bx + 8.0, cy, 2.4, dot_col, tf);
        if let Some(font) = medium_font() {
            draw_text_line(
                pm,
                font,
                label,
                bx + 13.5,
                cy + 3.4,
                9.2,
                (txt_col.0, txt_col.1, txt_col.2, alpha_u8),
                dpi,
            );
        }
    }

    // Subtle stop button on the right (#EF4444 on hover).
    let stop_hov = hover == HoverTarget::Stop;
    hits.btn_stop = RectF::new(stop_cx - 15.0, 2.0, 30.0, cap_h - 4.0);
    let circle_col = if stop_hov {
        Color::from_rgba8(59, 20, 22, alpha_u8)
    } else {
        Color::from_rgba8(32, 34, 40, alpha_u8)
    };
    draw_circle(pm, stop_cx, cy, 9.5, circle_col, tf);
    let dot_col = if stop_hov {
        Color::from_rgba8(239, 68, 68, alpha_u8)
    } else {
        Color::from_rgba8(180, 180, 188, alpha_u8)
    };
    draw_circle(pm, stop_cx, cy, 3.2, dot_col, tf);
}

#[allow(clippy::too_many_arguments)]
fn render_working_or_yielded(
    pm: &mut PixmapMut<'_>,
    snap: &IslandSnapshot,
    cap_w: f32,
    cap_h: f32,
    dpi: f32,
    alpha_f: f32,
    hover: HoverTarget,
    hits: &mut HitRegions,
) {
    let tf = Transform::from_scale(dpi, dpi);
    let cy = cap_h * 0.5;
    let yielded = snap.phase == IslandPhase::Yielded;

    // Left: Novcept Mascot sprite (Thinking / Working).
    draw_novcept_mascot(pm, 22.0, cy, 25.0, dpi, pick_mascot(snap), 1.0);

    if alpha_f <= 0.02 {
        return;
    }
    let alpha_u8 = (alpha_f * 255.0).round() as u8;

    // Subtle Stop button on right.
    let stop_w = 42.0;
    let stop_h = 22.0;
    let stop_x = cap_w - stop_w - 10.0;
    let stop_y = (cap_h - stop_h) * 0.5;
    hits.btn_stop = RectF::new(stop_x - 4.0, 2.0, stop_w + 10.0, cap_h - 4.0);

    let stop_hov = hover == HoverTarget::Stop;
    let pill_rgba = if stop_hov {
        (239, 68, 68, (230.0 * alpha_f) as u8)
    } else {
        (28, 31, 38, alpha_u8)
    };
    if let Some(pill) = rounded_rect_path(stop_x, stop_y, stop_w, stop_h, stop_h * 0.5) {
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(
            pill_rgba.0,
            pill_rgba.1,
            pill_rgba.2,
            pill_rgba.3,
        ));
        p.anti_alias = true;
        pm.fill_path(&pill, &p, FillRule::Winding, tf, None);
    }
    if let Some(font) = medium_font() {
        let label = "Stop";
        let tw = measure_text_width(label, font, 10.5);
        let tx = stop_x + (stop_w - tw) * 0.5;
        let ty = cy + 3.6;
        let fg = if stop_hov {
            (255, 255, 255)
        } else {
            (161, 168, 180)
        };
        draw_text_line(
            pm,
            font,
            label,
            tx,
            ty,
            10.5,
            (fg.0, fg.1, fg.2, alpha_u8),
            dpi,
        );
    }

    // Crisp live status text.
    let text_x = 38.0;
    let max_text_w = (stop_x - 12.0 - text_x).max(24.0);
    let raw = snap.status_line.trim();
    let status = if yielded {
        if raw.is_empty() {
            "Paused — you're in control"
        } else {
            raw
        }
    } else if raw.is_empty() {
        "Working…"
    } else {
        raw
    };
    let text_rgb = if yielded {
        (245, 158, 11)
    } else {
        (244, 244, 245)
    };
    if let Some(font) = regular_font() {
        let shown = truncate_head(status, font, 12.5, max_text_w);
        draw_text_line(
            pm,
            font,
            &shown,
            text_x,
            cy + 4.3,
            12.5,
            (text_rgb.0, text_rgb.1, text_rgb.2, alpha_u8),
            dpi,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_compact_answer(
    pm: &mut PixmapMut<'_>,
    snap: &IslandSnapshot,
    cap_w: f32,
    cap_h: f32,
    dpi: f32,
    alpha_f: f32,
    hover: HoverTarget,
    hits: &mut HitRegions,
) {
    let tf = Transform::from_scale(dpi, dpi);

    // Top-left: Novcept Mascot sprite.
    draw_novcept_mascot(pm, 23.0, 23.0, 25.0, dpi, pick_mascot(snap), 1.0);

    if alpha_f <= 0.02 {
        return;
    }
    let alpha_u8 = (alpha_f * 255.0).round() as u8;

    // Top-right: subtle × close hover button.
    let close_cx = cap_w - 20.0;
    let close_cy = 22.0;
    hits.btn_close = RectF::new(close_cx - 14.0, 4.0, 28.0, 32.0);
    let close_hov = hover == HoverTarget::Close;
    if close_hov {
        draw_circle(
            pm,
            close_cx,
            close_cy,
            10.0,
            Color::from_rgba8(39, 43, 52, alpha_u8),
            tf,
        );
    }
    let x_rgb = if close_hov {
        (250, 250, 252)
    } else {
        (142, 148, 160)
    };
    draw_close_icon(pm, close_cx, close_cy, dpi, x_rgb, alpha_u8);

    let text_x = 42.0;
    let max_text_w = (close_cx - 16.0 - text_x).max(60.0);
    let font_sz = 12.5;
    let line_h = 17.5;
    let lines = wrap_text(&snap.answer_text, max_text_w, font_sz, 4);
    let show_header = has_answer_header(snap, lines.len());

    let mut y_cursor = 13.0;
    if show_header {
        if let Some(mfont) = medium_font() {
            let hdr = truncate_head(snap.status_line.trim(), mfont, 10.5, max_text_w);
            let is_waiting = snap.status_line.contains("Waiting")
                || snap.status_line.contains("Approval");
            let hdr_rgb = if is_waiting {
                (245, 158, 11)
            } else {
                (148, 156, 170)
            };
            draw_text_line(
                pm,
                mfont,
                &hdr,
                text_x,
                21.0,
                10.5,
                (hdr_rgb.0, hdr_rgb.1, hdr_rgb.2, alpha_u8),
                dpi,
            );
        }
        y_cursor = 30.0;
    }

    if let Some(font) = reader_font() {
        for (idx, line) in lines.iter().enumerate() {
            let baseline = y_cursor + font_sz + idx as f32 * line_h;
            if baseline + 4.0 > cap_h {
                break;
            }
            draw_text_line(
                pm,
                font,
                line,
                text_x,
                baseline,
                font_sz,
                (241, 245, 249, alpha_u8),
                dpi,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_drawer(
    pm: &mut PixmapMut<'_>,
    snap: &IslandSnapshot,
    cap_w: f32,
    cap_h: f32,
    dpi: f32,
    elapsed_t: f32,
    alpha_f: f32,
    hover: HoverTarget,
    hits: &mut HitRegions,
) {
    let tf = Transform::from_scale(dpi, dpi);

    // Recessed obsidian input line inside the Notch.
    let input_rect = RectF::new(14.0, 12.0, (cap_w - 28.0).max(40.0), 38.0);
    hits.input_box = input_rect;

    let alpha_u8 = (alpha_f * 255.0).round() as u8;

    if alpha_f > 0.02
        && let Some(box_path) =
            rounded_rect_path(input_rect.x, input_rect.y, input_rect.w, input_rect.h, 11.0)
    {
        let mut bg = Paint::default();
        bg.set_color(Color::from_rgba8(INSET_BG.0, INSET_BG.1, INSET_BG.2, alpha_u8));
        bg.anti_alias = true;
        pm.fill_path(&box_path, &bg, FillRule::Winding, tf, None);

        let mut border = Paint::default();
        border.set_color(Color::from_rgba8(
            INSET_BORDER.0,
            INSET_BORDER.1,
            INSET_BORDER.2,
            alpha_u8,
        ));
        border.anti_alias = true;
        pm.stroke_path(
            &box_path,
            &border,
            &Stroke {
                width: 1.0,
                ..Stroke::default()
            },
            tf,
            None,
        );
    }

    // Left Novcept Mascot sprite inside input line.
    let input_cy = input_rect.y + input_rect.h * 0.5;
    draw_novcept_mascot(
        pm,
        input_rect.x + 18.0,
        input_cy,
        22.0,
        dpi,
        pick_mascot(snap),
        1.0,
    );

    if alpha_f <= 0.02 {
        return;
    }

    // Subtle "Enter" hint on right of input line.
    let hint_text = "Enter";
    let hint_w = medium_font()
        .map(|f| measure_text_width(hint_text, f, 10.5))
        .unwrap_or(28.0);
    let hint_x = input_rect.x + input_rect.w - hint_w - 12.0;
    if let Some(mfont) = medium_font() {
        let hint_rgb = if snap.input_draft.trim().is_empty() {
            (88, 94, 108)
        } else {
            (180, 186, 198)
        };
        draw_text_line(
            pm,
            mfont,
            hint_text,
            hint_x,
            input_cy + 3.6,
            10.5,
            (hint_rgb.0, hint_rgb.1, hint_rgb.2, alpha_u8),
            dpi,
        );
    }

    // Typed command text + crisp blinking vertical caret.
    let text_x = input_rect.x + 34.0;
    let text_max_w = (hint_x - 14.0 - text_x).max(24.0);
    let caret_visible = ((elapsed_t * 1.9) as i64) % 2 == 0;

    if let Some(font) = regular_font() {
        let caret_x = if snap.input_draft.is_empty() {
            draw_text_line(
                pm,
                font,
                "Type a command…",
                text_x + 3.0,
                input_cy + 4.6,
                13.0,
                (92, 98, 110, alpha_u8),
                dpi,
            );
            text_x
        } else {
            let shown = truncate_tail(&snap.input_draft, font, 13.0, text_max_w);
            draw_text_line(
                pm,
                font,
                &shown,
                text_x,
                input_cy + 4.6,
                13.0,
                (250, 250, 252, alpha_u8),
                dpi,
            );
            text_x + measure_text_width(&shown, font, 13.0) + 1.5
        };

        if caret_visible
            && let Some(caret) = rounded_rect_path(caret_x, input_cy - 7.5, 1.5, 15.0, 0.75)
        {
            let mut p = Paint::default();
            p.set_color(Color::from_rgba8(244, 244, 245, alpha_u8));
            p.anti_alias = true;
            pm.fill_path(&caret, &p, FillRule::Winding, tf, None);
        }
    }

    // Bottom quiet strip: text-only Mode · Lang indicators.
    let strip_cy = (input_rect.y + input_rect.h + cap_h) * 0.5 - 1.0;
    let strip_baseline = strip_cy + 3.8;
    let mut x = 18.0;

    if let Some(font) = medium_font() {
        let mode_lbl = snap.action_mode.label();
        let mode_w = measure_text_width(mode_lbl, font, 11.0);
        let mode_rgb = if hover == HoverTarget::Mode {
            (244, 244, 245)
        } else {
            (132, 138, 150)
        };
        draw_text_line(
            pm,
            font,
            mode_lbl,
            x,
            strip_baseline,
            11.0,
            (mode_rgb.0, mode_rgb.1, mode_rgb.2, alpha_u8),
            dpi,
        );
        hits.btn_mode = RectF::new(x - 4.0, strip_cy - 11.0, mode_w + 8.0, 22.0);
        x += mode_w + 6.0;

        draw_text_line(
            pm,
            font,
            "·",
            x,
            strip_baseline,
            11.0,
            (72, 78, 90, alpha_u8),
            dpi,
        );
        x += measure_text_width("·", font, 11.0) + 6.0;

        let lang_lbl = snap.voice_language.badge();
        let lang_w = measure_text_width(lang_lbl, font, 11.0);
        let lang_rgb = if hover == HoverTarget::Lang {
            (244, 244, 245)
        } else {
            (132, 138, 150)
        };
        draw_text_line(
            pm,
            font,
            lang_lbl,
            x,
            strip_baseline,
            11.0,
            (lang_rgb.0, lang_rgb.1, lang_rgb.2, alpha_u8),
            dpi,
        );
        hits.btn_lang = RectF::new(x - 4.0, strip_cy - 11.0, lang_w + 8.0, 22.0);
        x += lang_w + 14.0;
    }

    // Right side of bottom strip: quiet vector mic toggle + × close.
    let close_cx = cap_w - 22.0;
    hits.btn_close = RectF::new(close_cx - 12.0, strip_cy - 12.0, 24.0, 24.0);
    let close_rgb = if hover == HoverTarget::Close {
        (244, 244, 245)
    } else {
        (113, 120, 134)
    };
    draw_close_icon(pm, close_cx, strip_cy, dpi, close_rgb, alpha_u8);

    let mic_cx = close_cx - 26.0;
    hits.btn_voice = RectF::new(mic_cx - 12.0, strip_cy - 12.0, 24.0, 24.0);
    let mic_rgb = if hover == HoverTarget::Voice {
        (244, 244, 245)
    } else {
        (113, 120, 134)
    };
    draw_mic_icon(pm, mic_cx, strip_cy, dpi, mic_rgb, alpha_u8, true);

    // Center quiet error or Esc hint.
    let msg_max_w = (mic_cx - 18.0 - x).max(20.0);
    if msg_max_w > 40.0
        && let Some(font) = regular_font()
    {
        if let Some(ref err) = snap.last_error {
            let shown = truncate_head(err, font, 10.5, msg_max_w);
            draw_text_line(
                pm,
                font,
                &shown,
                x,
                strip_baseline,
                10.5,
                (248, 113, 113, alpha_u8),
                dpi,
            );
        } else {
            let hint = "Esc to close · Right-click for Studio";
            let shown = truncate_head(hint, font, 10.5, msg_max_w);
            draw_text_line(
                pm,
                font,
                &shown,
                x,
                strip_baseline,
                10.5,
                (82, 88, 102, alpha_u8),
                dpi,
            );
        }
    }
}

fn draw_hline(
    pm: &mut PixmapMut<'_>,
    x0: f32,
    x1: f32,
    y: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
    dpi: f32,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(x0, y);
    pb.line_to(x1, y);
    if let Some(path) = pb.finish() {
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, alpha));
        p.anti_alias = false;
        pm.stroke_path(
            &path,
            &p,
            &Stroke {
                width: 1.0,
                ..Stroke::default()
            },
            Transform::from_scale(dpi, dpi),
            None,
        );
    }
}

/// Clean vector microphone icon (`active == false` renders a crisp SF-style muted slash).
fn draw_mic_icon(
    pm: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    dpi: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
    active: bool,
) {
    let tf = Transform::from_scale(dpi, dpi);
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, alpha));
    paint.anti_alias = true;

    if let Some(body) = rounded_rect_path(cx - 1.9, cy - 5.4, 3.8, 6.4, 1.9) {
        pm.fill_path(&body, &paint, FillRule::Winding, tf, None);
    }

    let mut pb = PathBuilder::new();
    pb.move_to(cx - 3.9, cy - 1.1);
    pb.cubic_to(cx - 3.9, cy + 4.1, cx + 3.9, cy + 4.1, cx + 3.9, cy - 1.1);
    pb.move_to(cx, cy + 3.0);
    pb.line_to(cx, cy + 5.4);
    pb.move_to(cx - 2.0, cy + 5.4);
    pb.line_to(cx + 2.0, cy + 5.4);
    if let Some(path) = pb.finish() {
        let stroke = Stroke {
            width: 1.25,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&path, &paint, &stroke, tf, None);
    }

    if !active {
        let mut slash = PathBuilder::new();
        slash.move_to(cx - 4.8, cy - 4.8);
        slash.line_to(cx + 4.8, cy + 4.8);
        if let Some(s) = slash.finish() {
            let mut ko = Paint::default();
            ko.set_color(Color::from_rgba8(NOTCH_BG.0, NOTCH_BG.1, NOTCH_BG.2, alpha));
            ko.anti_alias = true;
            let ko_stroke = Stroke {
                width: 2.5,
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pm.stroke_path(&s, &ko, &ko_stroke, tf, None);

            let fg_stroke = Stroke {
                width: 1.25,
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pm.stroke_path(&s, &paint, &fg_stroke, tf, None);
        }
    }
}

/// Clean vector `×` close glyph.
fn draw_close_icon(
    pm: &mut PixmapMut<'_>,
    cx: f32,
    cy: f32,
    dpi: f32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    let tf = Transform::from_scale(dpi, dpi);
    let mut pb = PathBuilder::new();
    let d = 3.4;
    pb.move_to(cx - d, cy - d);
    pb.line_to(cx + d, cy + d);
    pb.move_to(cx + d, cy - d);
    pb.line_to(cx - d, cy + d);
    if let Some(path) = pb.finish() {
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(rgb.0, rgb.1, rgb.2, alpha));
        p.anti_alias = true;
        let stroke = Stroke {
            width: 1.35,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&path, &p, &stroke, tf, None);
    }
}

fn draw_circle(pm: &mut PixmapMut<'_>, cx: f32, cy: f32, r: f32, color: Color, tf: Transform) {
    if let Some(p) = PathBuilder::from_circle(cx, cy, r) {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pm.fill_path(&p, &paint, FillRule::Winding, tf, None);
    }
}

/// Builds the MacBook notch silhouette:
/// - `floating == false`: flat top flush against `y = 0` bezel, smooth rounded bottom corners.
/// - `floating == true`: smooth rounded pill on all 4 corners.
pub(crate) fn notch_body_path(w: f32, h: f32, radius: f32, floating: bool) -> Option<Path> {
    notch_body_path_at(0.0, 0.0, w, h, radius, floating)
}

fn notch_body_path_at(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    floating: bool,
) -> Option<Path> {
    if floating {
        return rounded_rect_path(x, y, w, h, radius);
    }
    let r = radius.min(w * 0.48).min(h * 0.90).max(0.0);
    let k = 0.5522848 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x, y);
    pb.line_to(x + w, y);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(
        x + w,
        y + h - r + k,
        x + w - r + k,
        y + h,
        x + w - r,
        y + h,
    );
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.close();
    pb.finish()
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let k = 0.5522848 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(
        x + w,
        y + h - r + k,
        x + w - r + k,
        y + h,
        x + w - r,
        y + h,
    );
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn glyph_advance(primary: &Font, prev: Option<char>, ch: char, size: f32) -> f32 {
    let face = resolve_glyph_font(primary, ch);
    let kern = prev
        .filter(|&p| std::ptr::eq(resolve_glyph_font(primary, p), face))
        .and_then(|p| face.horizontal_kern(p, ch, size))
        .unwrap_or(0.0);
    (face.metrics(ch, size).advance_width + kern).max(0.0)
}

fn measure_text_width(text: &str, font: &Font, size_log: f32) -> f32 {
    let mut w = 0.0;
    let mut prev = None;
    for ch in text.chars() {
        w += glyph_advance(font, prev, ch, size_log);
        prev = Some(ch);
    }
    w
}

/// Subpixel-clean premultiplied RGBA glyph rasterizer with subtle dark-surface stem compensation.
#[allow(clippy::too_many_arguments)]
fn draw_text_line(
    pm: &mut PixmapMut<'_>,
    font: &Font,
    text: &str,
    x_log: f32,
    baseline_log: f32,
    size_log: f32,
    rgba: (u8, u8, u8, u8),
    dpi: f32,
) {
    draw_text_line_clipped(
        pm,
        font,
        text,
        x_log,
        baseline_log,
        size_log,
        rgba,
        dpi,
        0.0,
        pm.height() as f32 / dpi.max(0.1),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_text_line_clipped(
    pm: &mut PixmapMut<'_>,
    font: &Font,
    text: &str,
    x_log: f32,
    baseline_log: f32,
    size_log: f32,
    rgba: (u8, u8, u8, u8),
    dpi: f32,
    clip_y_min_log: f32,
    clip_y_max_log: f32,
) {
    if rgba.3 == 0 || text.is_empty() {
        return;
    }
    let px_size = (size_log * dpi).max(8.0);
    let baseline = (baseline_log * dpi).round();
    let mut pen_x = x_log * dpi;
    let pm_w = pm.width() as i32;
    let pm_h = pm.height() as i32;
    let y_min = ((clip_y_min_log * dpi).floor() as i32).clamp(0, pm_h);
    let y_max = ((clip_y_max_log * dpi).ceil() as i32).clamp(0, pm_h);
    if y_min >= y_max {
        return;
    }
    let data = pm.data_mut();
    let text_alpha = rgba.3 as f32 / 255.0;
    let sr_base = rgba.0 as f32;
    let sg_base = rgba.1 as f32;
    let sb_base = rgba.2 as f32;

    let mut prev: Option<char> = None;
    for ch in text.chars() {
        let face = resolve_glyph_font(font, ch);
        if let Some(p) = prev
            && std::ptr::eq(resolve_glyph_font(primary_or(font), p), face)
            && let Some(kern) = face.horizontal_kern(p, ch, px_size)
        {
            pen_x += kern;
        }
        let (metrics, bitmap) = face.rasterize(ch, px_size);
        let gx0 = (pen_x + metrics.xmin as f32).round() as i32;
        let gy0 = baseline as i32 - metrics.height as i32 - metrics.ymin;

        for row in 0..metrics.height {
            let py = gy0 + row as i32;
            if py < y_min || py >= y_max {
                continue;
            }
            let row_off = row * metrics.width;
            for col in 0..metrics.width {
                let px = gx0 + col as i32;
                if px < 0 || px >= pm_w {
                    continue;
                }
                let raw_cov = bitmap[row_off + col];
                if raw_cov == 0 {
                    continue;
                }
                let cov = (raw_cov as f32 / 255.0).powf(0.88);
                let sa = cov * text_alpha;
                if sa <= 0.002 {
                    continue;
                }
                let inv = 1.0 - sa;
                let idx = ((py * pm_w + px) * 4) as usize;
                data[idx] = (sr_base * sa + data[idx] as f32 * inv).round().min(255.0) as u8;
                data[idx + 1] =
                    (sg_base * sa + data[idx + 1] as f32 * inv).round().min(255.0) as u8;
                data[idx + 2] =
                    (sb_base * sa + data[idx + 2] as f32 * inv).round().min(255.0) as u8;
                data[idx + 3] =
                    (sa * 255.0 + data[idx + 3] as f32 * inv).round().min(255.0) as u8;
            }
        }
        pen_x += metrics.advance_width.max(0.0);
        prev = Some(ch);
    }
}

#[inline]
fn primary_or(font: &Font) -> &Font {
    font
}

fn truncate_head(text: &str, font: &Font, size_log: f32, max_w: f32) -> String {
    let text = text.trim();
    if measure_text_width(text, font, size_log) <= max_w {
        return text.to_string();
    }
    let ell_w = measure_text_width("…", font, size_log);
    let budget = (max_w - ell_w).max(0.0);
    let mut acc = 0.0;
    let mut last_end = 0;
    let mut prev = None;
    for (idx, ch) in text.char_indices() {
        let adv = glyph_advance(font, prev, ch, size_log);
        if acc + adv > budget {
            return format!("{}…", text[..last_end].trim_end());
        }
        acc += adv;
        last_end = idx + ch.len_utf8();
        prev = Some(ch);
    }
    text.to_string()
}

fn truncate_tail(text: &str, font: &Font, size_log: f32, max_w: f32) -> String {
    if measure_text_width(text, font, size_log) <= max_w {
        return text.to_string();
    }
    let ell_w = measure_text_width("…", font, size_log);
    let budget = (max_w - ell_w).max(0.0);
    let mut acc = 0.0;
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let adv = glyph_advance(font, None, ch, size_log);
        if acc + adv > budget {
            break;
        }
        acc += adv;
        start = idx;
    }
    format!("…{}", text[start..].trim_start())
}

fn wrap_text(text: &str, max_w: f32, font_size: f32, max_lines: usize) -> Vec<String> {
    wrap_text_with_font(text, max_w, regular_font(), font_size, max_lines)
}

fn wrap_text_with_font(
    text: &str,
    max_w: f32,
    font: Option<&Font>,
    font_size: f32,
    max_lines: usize,
) -> Vec<String> {
    let measure = |s: &str| -> f32 {
        match font {
            Some(f) => measure_text_width(s, f, font_size),
            None => s.chars().count() as f32 * font_size * 0.55,
        }
    };
    let mut lines: Vec<String> = Vec::new();
    for para in text.lines() {
        let words: Vec<&str> = para.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        let mut current = String::new();
        for word in words {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if measure(&candidate) <= max_w || current.is_empty() {
                current = candidate;
            } else {
                lines.push(current);
                if lines.len() >= max_lines {
                    if let Some(last) = lines.last_mut()
                        && !last.ends_with('…')
                    {
                        last.push('…');
                    }
                    return lines;
                }
                current = word.to_string();
            }
        }
        if !current.is_empty() {
            lines.push(current);
            if lines.len() >= max_lines {
                return lines;
            }
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docked_vs_floating_notch_corners() {
        let mut buf = Vec::new();
        for floating in [false, true] {
            let snap = IslandSnapshot {
                phase: IslandPhase::Ambient,
                floating_notch: floating,
                ..Default::default()
            };
            let (tw, th, tr) = target_geometry(&snap);
            assert_eq!((tw, th), (166.0, 26.0));
            let (pw, ph, _) = render_notch_into(
                &mut buf,
                &snap,
                tw,
                th,
                tr,
                1.0,
                0.0,
                &[0.0; 12],
                HoverTarget::None,
            );
            let pm = PixmapMut::from_bytes(&mut buf[..(pw * ph * 4) as usize], pw, ph).unwrap();
            let view = pm.as_ref();
            let top_left = view.pixel(0, 0).unwrap().alpha();
            let top_mid = view.pixel(pw / 2, 0).unwrap().alpha();
            let bot_left = view.pixel(0, ph - 1).unwrap().alpha();
            assert_eq!(top_mid, 255);
            assert_eq!(bot_left, 0);
            assert_eq!(top_left, if floating { 0 } else { 255 });
        }
    }

    #[test]
    fn phase_target_dimensions_match_spec() {
        let mut snap = IslandSnapshot::default();
        assert_eq!(target_geometry(&snap).0, 166.0);
        assert_eq!(target_geometry(&snap).1, 26.0);

        snap.phase = IslandPhase::Listening;
        assert_eq!(
            (target_geometry(&snap).0, target_geometry(&snap).1),
            (348.0, 38.0)
        );

        snap.phase = IslandPhase::Working;
        assert_eq!(
            (target_geometry(&snap).0, target_geometry(&snap).1),
            (368.0, 38.0)
        );

        snap.phase = IslandPhase::Yielded;
        assert_eq!(
            (target_geometry(&snap).0, target_geometry(&snap).1),
            (368.0, 38.0)
        );

        snap.phase = IslandPhase::Drawer;
        assert_eq!(
            (target_geometry(&snap).0, target_geometry(&snap).1),
            (480.0, 92.0)
        );

        snap.phase = IslandPhase::Answer;
        snap.answer_text = "Done.".into();
        let (aw, ah, _) = target_geometry(&snap);
        assert_eq!(aw, 420.0);
        assert!((44.0..=136.0).contains(&ah));
    }

    #[test]
    fn confirm_floating_card_renders_and_hit_tests_approve_and_cancel() {
        let mut buf = Vec::new();
        let snap = IslandSnapshot {
            phase: IslandPhase::Answer,
            pending_confirmation: Some(PendingConfirmation {
                goal: "Send WhatsApp message to Elcan: Salam, sabah görüşək!".into(),
                risk_prob: 0.82,
                reason: "Sending an external message requires your explicit confirmation.".into(),
            }),
            ..Default::default()
        };
        let (tw, th, tr) = target_geometry(&snap);
        assert_eq!(tw, CONFIRM_CARD_W);
        assert_eq!(tr, CONFIRM_CARD_RADIUS);
        assert!(th > 200.0);

        let (pw, ph, hits) = render_notch_with_state(
            &mut buf,
            &snap,
            tw,
            th,
            tr,
            1.0,
            0.5,
            &[0.0; 12],
            HoverTarget::None,
            0.0,
            false,
        );
        assert_eq!(pw, CONFIRM_CARD_W as u32);
        assert!(ph >= 200);

        // Equal 50/50 side-by-side full-pill buttons: Left = Deny (Cancel), Right = Allow (Approve).
        assert!((hits.btn_confirm_cancel.w - hits.btn_confirm_approve.w).abs() < 0.5);
        assert_eq!(hits.btn_confirm_cancel.h, CONFIRM_BTN_H);
        assert_eq!(hits.btn_confirm_approve.h, CONFIRM_BTN_H);
        assert!(hits.btn_confirm_cancel.x < hits.btn_confirm_approve.x);
        let gap = hits.btn_confirm_approve.x - (hits.btn_confirm_cancel.x + hits.btn_confirm_cancel.w);
        assert!((gap - CONFIRM_BTN_GAP).abs() < 0.5);

        let ax = hits.btn_confirm_approve.x + hits.btn_confirm_approve.w * 0.5;
        let ay = hits.btn_confirm_approve.y + hits.btn_confirm_approve.h * 0.5;
        assert_eq!(hits.hit_test(ax, ay, snap.phase), HoverTarget::ConfirmApprove);

        let cx = hits.btn_confirm_cancel.x + hits.btn_confirm_cancel.w * 0.5;
        let cy = hits.btn_confirm_cancel.y + hits.btn_confirm_cancel.h * 0.5;
        assert_eq!(hits.hit_test(cx, cy, snap.phase), HoverTarget::ConfirmCancel);

        // Pure pitch-black (#000000) surface inside the card above buttons.
        let card_bg_y = (CONFIRM_NOTCH_H + CARD_GAP + 8.0) as u32;
        let bg_idx = ((card_bg_y * pw + pw / 2) * 4) as usize;
        assert_eq!(&buf[bg_idx..bg_idx + 4], &[0, 0, 0, 255]);

        // Left pill fill (#232326) and Right pill fill (#0A84FF) at inner edge (away from centered text).
        let can_px_x = (hits.btn_confirm_cancel.x + 16.0) as u32;
        let can_px_y = (hits.btn_confirm_cancel.y + CONFIRM_BTN_H * 0.5) as u32;
        let can_idx = ((can_px_y * pw + can_px_x) * 4) as usize;
        assert_eq!(&buf[can_idx..can_idx + 4], &[35, 35, 38, 255]);

        let app_px_x = (hits.btn_confirm_approve.x + 16.0) as u32;
        let app_px_y = (hits.btn_confirm_approve.y + CONFIRM_BTN_H * 0.5) as u32;
        let app_idx = ((app_px_y * pw + app_px_x) * 4) as usize;
        assert_eq!(&buf[app_idx..app_idx + 4], &[10, 132, 255, 255]);

        // Transparent gap between top Notch and floating card must have alpha == 0.
        let gap_y = (CONFIRM_NOTCH_H + 3.0) as u32;
        let gap_alpha = buf[((gap_y * pw + pw / 2) * 4 + 3) as usize];
        assert_eq!(gap_alpha, 0);

        // Verify clean title derivation and boilerplate stripping.
        let noisy = PendingConfirmation {
            goal: "WhatsApp-da Elcana salam mesajı göndərim".into(),
            risk_prob: 0.92,
            reason: "Risk detected (92%): \"WhatsApp-da Elcana salam mesajı göndərim\". Click Approve & Run or say \"göndər / bəli / yes\" to proceed.".into(),
        };
        let derived_title = format_confirm_title(&noisy, "");
        assert_eq!(derived_title, "WhatsApp-da Elcana salam mesajı göndərim?");
        assert_eq!(
            format_confirm_body(&noisy, &derived_title),
            CONFIRM_DEFAULT_BODY
        );

        let with_boilerplate = PendingConfirmation {
            goal: "Delete temporary build cache".into(),
            risk_prob: 0.85,
            reason: "Deleting cached files cannot be undone. Click Approve & Run below or reply \"göndər / bəli / yes\" to confirm.".into(),
        };
        assert_eq!(
            format_confirm_body(&with_boilerplate, "Delete temporary build cache?"),
            "Deleting cached files cannot be undone."
        );
    }

    #[test]
    fn long_answer_reader_card_supports_copy_close_and_vertical_scroll() {
        let mut buf = Vec::new();
        let long_text = (0..22)
            .map(|i| {
                format!(
                    "{}. Novcept cavabı — bu uzun izahdır və əƏ ğĞ şŞ çÇ öÖ üÜ ıİ hərfləri tam oxunaqlı olmalıdır.",
                    i + 1
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let snap = IslandSnapshot {
            phase: IslandPhase::Answer,
            status_line: "Completed".into(),
            answer_text: long_text,
            ..Default::default()
        };
        assert!(is_long_answer(&snap));

        let (tw, th, tr) = target_geometry(&snap);
        assert!((520.0..=580.0).contains(&tw));
        assert!(th <= READER_NOTCH_H + CARD_GAP + READER_MAX_CARD_H + 1.0);

        let (pw, ph, hits) = render_notch_with_state(
            &mut buf,
            &snap,
            tw,
            th,
            tr,
            1.0,
            0.5,
            &[0.0; 12],
            HoverTarget::Copy,
            60.0,
            true,
        );
        assert!(pw >= 520 && ph >= 200);
        assert!(hits.max_scroll > 50.0, "long text should overflow and allow scrolling");

        let copy_x = hits.btn_copy.x + hits.btn_copy.w * 0.5;
        let copy_y = hits.btn_copy.y + hits.btn_copy.h * 0.5;
        assert_eq!(hits.hit_test(copy_x, copy_y, snap.phase), HoverTarget::Copy);

        let close_x = hits.btn_close.x + hits.btn_close.w * 0.5;
        let close_y = hits.btn_close.y + hits.btn_close.h * 0.5;
        assert_eq!(hits.hit_test(close_x, close_y, snap.phase), HoverTarget::Close);
    }

    #[test]
    fn all_phases_render_and_expose_interactive_hit_regions() {
        let mut buf = Vec::new();
        let wave = [0.2, 0.5, 0.8, 0.4, 0.9, 0.6, 0.3, 0.7, 0.5, 0.4, 0.2, 0.1];

        let cases = [
            (
                IslandSnapshot {
                    phase: IslandPhase::Ambient,
                    ..Default::default()
                },
                HoverTarget::Capsule,
            ),
            (
                IslandSnapshot {
                    phase: IslandPhase::Listening,
                    live_transcript: "Opera aç və YouTube-a gir".into(),
                    ..Default::default()
                },
                HoverTarget::Stop,
            ),
            (
                IslandSnapshot {
                    phase: IslandPhase::Working,
                    status_line: "Opening Opera…".into(),
                    ..Default::default()
                },
                HoverTarget::Stop,
            ),
            (
                IslandSnapshot {
                    phase: IslandPhase::Yielded,
                    status_line: "Paused — you're in control".into(),
                    ..Default::default()
                },
                HoverTarget::Stop,
            ),
            (
                IslandSnapshot {
                    phase: IslandPhase::Answer,
                    status_line: "Completed".into(),
                    answer_text: "Əməliyyat tamamlandı — Opera brauzeri açıldı və axtarış hazırdır."
                        .into(),
                    ..Default::default()
                },
                HoverTarget::Close,
            ),
            (
                IslandSnapshot {
                    phase: IslandPhase::Drawer,
                    input_draft: "Hava necədir?".into(),
                    ..Default::default()
                },
                HoverTarget::Mode,
            ),
        ];

        for (snap, expected_hover) in cases {
            let (tw, th, tr) = target_geometry(&snap);
            for dpi in [1.0_f32, 1.5_f32] {
                let (pw, ph, hits) = render_notch_into(
                    &mut buf,
                    &snap,
                    tw,
                    th,
                    tr,
                    dpi,
                    0.42,
                    &wave,
                    expected_hover,
                );
                assert!(pw >= 16 && ph >= 16);
                match snap.phase {
                    IslandPhase::Ambient => {
                        assert_eq!(hits.hit_test(80.0, 13.0, snap.phase), HoverTarget::Capsule);
                    }
                    IslandPhase::Listening | IslandPhase::Working | IslandPhase::Yielded => {
                        let cx = hits.btn_stop.x + hits.btn_stop.w * 0.5;
                        let cy = hits.btn_stop.y + hits.btn_stop.h * 0.5;
                        assert_eq!(hits.hit_test(cx, cy, snap.phase), HoverTarget::Stop);
                    }
                    IslandPhase::Answer => {
                        let cx = hits.btn_close.x + hits.btn_close.w * 0.5;
                        let cy = hits.btn_close.y + hits.btn_close.h * 0.5;
                        assert_eq!(hits.hit_test(cx, cy, snap.phase), HoverTarget::Close);
                        assert_eq!(hits.hit_test(80.0, 20.0, snap.phase), HoverTarget::Capsule);
                    }
                    IslandPhase::Drawer => {
                        assert!(hits.btn_mode.w > 0.0);
                        assert!(hits.btn_lang.w > 0.0);
                        assert!(hits.btn_voice.w > 0.0);
                        assert!(hits.btn_close.w > 0.0);
                        assert!(hits.input_box.w > 100.0);
                    }
                }
            }
        }
    }
}
