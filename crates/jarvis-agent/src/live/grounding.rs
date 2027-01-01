use crate::tools::resolve_click_name;
use anyhow::{Result, anyhow};
use jarvis_core::JarvisConfig;
use jarvis_decisions::JevClient;
use jarvis_uia::{capture_foreground_snapshot, fold_bilingual};
use jarvis_vision::{
    OcrLineItem, ScreenRect, capture_region_rgb, enumerate_sensitive_window_rects,
    ocr_captured_image, primary_screen_rect, redact_rects_in_image,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Tracks recent target resolutions per Live session so if the model clicks the SAME target a
/// second time within 10 seconds after an OCR/UIA hit (meaning the first click missed or hit a
/// sidebar duplicate like `"CI Project ş"`), we AUTOMATICALLY skip OCR and escalate directly
/// to visual `TypeSafe Jev Box`!
#[derive(Default)]
pub struct GroundingCache {
    recent: Mutex<HashMap<String, (Instant, String)>>,
}

impl GroundingCache {
    pub fn should_escalate_to_jev(&self, target: &str) -> bool {
        let key = fold_bilingual(target);
        let guard = self.recent.lock();
        if let Some((at, via)) = guard.get(&key) {
            return at.elapsed() < Duration::from_secs(10) && !via.starts_with("Jev");
        }
        false
    }

    pub fn record(&self, target: &str, via: &str) {
        let key = fold_bilingual(target);
        let mut guard = self.recent.lock();
        guard.insert(key, (Instant::now(), via.to_string()));
        if guard.len() > 64 {
            let now = Instant::now();
            guard.retain(|_, (t, _)| now.duration_since(*t) < Duration::from_secs(20));
        }
    }
}

/// 3-Stage Millimeter-Accurate Target Grounding Engine:
/// - Stage 1: Windows UIA (~8ms, $0) with strict word-boundary negation guard (`Kaydetme != Kaydet`)
/// - Stage 2: Offline Windows OCR (~25ms, $0) with noise/garbage filtering (`"CI Project ş"` rejected!)
/// - Stage 3: TypeSafe Jev Box (~300ms visual AI) — also forced automatically on repeat retries!
pub async fn resolve_target_point(
    target: &str,
    jev: Option<&JevClient>,
    cfg_arc: &Arc<Mutex<JarvisConfig>>,
    cache: &GroundingCache,
) -> Result<(i32, i32, String)> {
    let target_clean = target.trim();
    if target_clean.is_empty() {
        return Err(anyhow!("empty target description"));
    }

    let force_jev = jev.is_some() && cache.should_escalate_to_jev(target_clean);

    // Stage 1: Native Windows UIA on the foreground window (~8ms, 0 network cost).
    if !force_jev {
        let target_for_uia = target_clean.to_string();
        let uia_hit = tokio::task::spawn_blocking(move || -> Option<(i32, i32, String)> {
            let snap = capture_foreground_snapshot(120).ok()?;
            for cand in expand_localized_aliases(&target_for_uia) {
                if let Ok((x, y, label)) = resolve_click_name(Some(&snap), &cand) {
                    return Some((x, y, format!("UIA {label}")));
                }
            }
            None
        })
        .await
        .ok()
        .flatten();

        if let Some((x, y, via)) = uia_hit {
            cache.record(target_clean, &via);
            return Ok((x, y, via));
        }
    }

    // Stage 2: Capture one crisp 1280x720 screenshot (reused for BOTH Offline OCR & Jev Box!).
    let shield = cfg_arc.lock().privacy_shield;
    let rect = primary_screen_rect();
    let target_for_ocr = target_clean.to_string();
    let skip_ocr = force_jev;
    let ocr_and_jpeg = tokio::task::spawn_blocking(
        move || -> Result<(Option<(i32, i32, String)>, Vec<u8>, Vec<String>)> {
            let mut img = capture_region_rgb(rect, 1280, 720)?;
            if shield {
                let sens = enumerate_sensitive_window_rects();
                let _ = redact_rects_in_image(&mut img, &sens);
            }
            let ocr_items = ocr_captured_image(&img, 90).unwrap_or_default();
            let ocr_hit = if skip_ocr {
                None
            } else {
                expand_localized_aliases(&target_for_ocr)
                    .into_iter()
                    .find_map(|cand| match_ocr_target(&ocr_items, &cand))
            };
            let visible_hints: Vec<String> = if ocr_hit.is_none() {
                ocr_items
                    .iter()
                    .map(|it| it.text.trim())
                    .filter(|t| t.chars().count() >= 2 && t.chars().count() <= 36)
                    .take(10)
                    .map(str::to_string)
                    .collect()
            } else {
                Vec::new()
            };
            let jpeg = if ocr_hit.is_none() {
                img.encode_jpeg(72)?
            } else {
                Vec::new()
            };
            Ok((ocr_hit, jpeg, visible_hints))
        },
    )
    .await
    .map_err(|e| anyhow!("screen capture join error: {e}"))??;

    if let Some((x, y, label)) = ocr_and_jpeg.0 {
        let via = format!("OCR \"{label}\"");
        cache.record(target_clean, &via);
        return Ok((x, y, via));
    }

    let hints_note = if ocr_and_jpeg.2.is_empty() {
        String::new()
    } else {
        format!(
            " Visible labels right now: [{}].",
            ocr_and_jpeg
                .2
                .iter()
                .map(|s| format!("\"{s}\""))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };

    // Stage 3: TypeSafe Jev Box visual grounding (~300ms) for icons, dropdowns, logos, canvas UI.
    if let Some(jev_client) = jev
        && !ocr_and_jpeg.1.is_empty()
    {
        match jev_client.locate_target_box(target_clean, &ocr_and_jpeg.1).await {
            Ok(Some(b)) => {
                let (nx, ny) = b.center_norm();
                let px = rect.left + (nx * rect.width as f64).round() as i32;
                let py = rect.top + (ny * rect.height as f64).round() as i32;
                let via = format!("Jev Box \"{target_clean}\"");
                cache.record(target_clean, &via);
                return Ok((px, py, via));
            }
            Ok(None) => {
                return Err(anyhow!(
                    "`{target_clean}` not found on the visible screen via UIA, OCR, or Jev Box.{hints_note} DO NOT blindly click_xy — either click one of the exact visible labels above, or `scroll` up/down first to bring `{target_clean}` into view!"
                ));
            }
            Err(e) => {
                return Err(anyhow!(
                    "`{target_clean}` not found in UIA/OCR and Jev Box failed ({e:#}).{hints_note}"
                ));
            }
        }
    }

    Err(anyhow!(
        "`{target_clean}` not found in UIA or OCR.{hints_note} Call `inspect_ui()` or `scroll` first!"
    ))
}

fn expand_localized_aliases(raw: &str) -> Vec<String> {
    let mut out = vec![raw.to_string()];
    let folded = fold_bilingual(raw);
    if matches!(
        folded.as_str(),
        "bagla" | "kapat" | "close" | "x" | "cix" | "pencereyi bagla" | "bagla duymesi"
    ) {
        out.push("Close".into());
        out.push("Kapat".into());
        out.push("Bağla".into());
    } else if matches!(folded.as_str(), "kicilt" | "minimize" | "asagi endir") {
        out.push("Minimize".into());
    } else if matches!(folded.as_str(), "boyut" | "maximize" | "tam ekran") {
        out.push("Maximize".into());
    } else if matches!(folded.as_str(), "axtar" | "axtaris" | "ara" | "search") {
        out.push("Search".into());
        out.push("Address and search bar".into());
    } else if matches!(
        folded.as_str(),
        "qeyd etme"
            | "qeyd etmeden bagla"
            | "saxlama"
            | "yadda saxlama"
            | "dont save"
            | "don't save"
            | "kaydetme"
    ) {
        out.push("Kaydetme".into());
        out.push("Don't save".into());
        out.push("Don't Save".into());
        out.push("Saxlama".into());
    } else if matches!(folded.as_str(), "qeyd et" | "yadda saxla" | "saxla" | "save" | "kaydet") {
        out.push("Kaydet".into());
        out.push("Save".into());
    } else if matches!(folded.as_str(), "legv et" | "cancel" | "iptal") {
        out.push("İptal".into());
        out.push("Cancel".into());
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

/// Strict OCR line matcher that rejects noisy sidebar icon-glyph OCR artifacts (such as
/// `"CI Project ş"` when looking for `"Project"`) so TypeSafe Jev Box handles ambiguous UI!
pub fn match_ocr_target(items: &[OcrLineItem], query: &str) -> Option<(i32, i32, String)> {
    let q = fold_bilingual(query);
    if q.is_empty() {
        return None;
    }
    let q_words: Vec<&str> = q.split_whitespace().filter(|w| w.len() >= 2).collect();
    let mut best: Option<(i32, &OcrLineItem)> = None;

    for item in items {
        let raw_trimmed = item.text.trim();
        let t = fold_bilingual(raw_trimmed);
        if t.is_empty() {
            continue;
        }

        // Reject noisy OCR lines containing stray single-letter icon artifacts (e.g. "CI Project ş")
        // unless the query itself is an exact match.
        let t_words: Vec<&str> = t.split_whitespace().collect();
        let has_single_char_noise =
            t_words.len() >= 2 && t_words.iter().any(|w| w.len() == 1 && !w.chars().all(|c| c.is_ascii_digit()));

        let score = if t == q {
            1000
        } else if !has_single_char_noise && contains_whole_word(&t, &q) {
            let extra = t.len().saturating_sub(q.len());
            if extra <= 18 {
                900 - (extra as i32 * 5)
            } else {
                continue;
            }
        } else if !has_single_char_noise
            && q_words.len() >= 2
            && q_words.iter().all(|w| contains_whole_word(&t, w))
        {
            let extra = t.len().saturating_sub(q.len());
            if extra <= 16 {
                820 - (extra as i32 * 5)
            } else {
                continue;
            }
        } else {
            continue;
        };

        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, item));
        }
    }

    best.and_then(|(score, item)| {
        if score >= 760 {
            Some((item.cx, item.cy, item.text.clone()))
        } else {
            None
        }
    })
}

pub fn norm_1000_to_screen(rect: ScreenRect, nx: i64, ny: i64) -> (i32, i32) {
    let cx = nx.clamp(0, 1000) as f64 / 1000.0;
    let cy = ny.clamp(0, 1000) as f64 / 1000.0;
    let px = rect.left + (cx * rect.width as f64).round() as i32;
    let py = rect.top + (cy * rect.height as f64).round() as i32;
    (px, py)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_1000_to_screen_maps_correctly() {
        let rect = ScreenRect::new(0, 0, 1920, 1080);
        assert_eq!(norm_1000_to_screen(rect, 0, 0), (0, 0));
        assert_eq!(norm_1000_to_screen(rect, 500, 500), (960, 540));
        assert_eq!(norm_1000_to_screen(rect, 1000, 1000), (1920, 1080));

        let shifted = ScreenRect::new(-1920, 100, 1920, 1080);
        assert_eq!(norm_1000_to_screen(shifted, 500, 500), (-960, 640));
    }

    #[test]
    fn match_ocr_target_rejects_noisy_sidebar_ocr_and_matches_clean_labels() {
        let items = vec![
            OcrLineItem {
                text: "CI Project ş".into(),
                cx: 105,
                cy: 289,
            },
            OcrLineItem {
                text: "Sign In with Apple".into(),
                cx: 960,
                cy: 420,
            },
            OcrLineItem {
                text: "Əlavə et".into(),
                cx: 310,
                cy: 680,
            },
        ];
        // Noisy OCR artifact "CI Project ş" MUST be rejected so TypeSafe Jev Box locates the real dropdown!
        assert_eq!(match_ocr_target(&items, "Project"), None);
        assert_eq!(
            match_ocr_target(&items, "Sign In"),
            Some((960, 420, "Sign In with Apple".into()))
        );
        assert_eq!(
            match_ocr_target(&items, "elave et"),
            Some((310, 680, "Əlavə et".into()))
        );
    }

    #[test]
    fn grounding_cache_escalates_on_repeat_ocr_click() {
        let cache = GroundingCache::default();
        assert!(!cache.should_escalate_to_jev("Search"));
        cache.record("Search", "OCR \"Search\"");
        assert!(cache.should_escalate_to_jev("search"));
        cache.record("Search", "Jev Box \"Search\"");
        assert!(!cache.should_escalate_to_jev("Search"));
    }
}
