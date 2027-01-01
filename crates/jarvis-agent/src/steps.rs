//! Structured step & answer formatting helpers extracted from `orchestrator.rs`.

/// Cleanly truncates a UTF-8 string to at most `max_chars` Unicode scalar values, appending `…`.
pub fn truncate_text(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Returns `true` when an AI response is long or multi-line enough to open the spacious
/// floating Answer Reader Card instead of cramping into the compact Notch pill.
pub fn is_long_readable_answer(text: &str) -> bool {
    let t = text.trim();
    t.chars().count() > 105 || t.contains('\n')
}

/// Computes how long the Notch Answer card should remain visible before auto-collapsing
/// (longer readable explanations stay visible longer so the user can read or copy them).
pub fn answer_display_secs(text: &str, has_pending_confirm: bool) -> u64 {
    if has_pending_confirm {
        return 60;
    }
    let len = text.trim().chars().count();
    if len > 320 {
        26
    } else if len > 110 || text.contains('\n') {
        18
    } else {
        10
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_answer_detection_and_display_duration() {
        assert!(!is_long_readable_answer("YouTube açıldı."));
        assert!(is_long_readable_answer("Sətir 1\nSətir 2"));
        assert!(is_long_readable_answer(&"a".repeat(120)));
        assert_eq!(answer_display_secs("Short", false), 10);
        assert_eq!(answer_display_secs("Line 1\nLine 2", false), 18);
        assert_eq!(answer_display_secs("Anything", true), 60);
    }

    #[test]
    fn truncate_text_respects_unicode_azerbaijani() {
        assert_eq!(truncate_text("Əla nəticə", 3), "Əla…");
        assert_eq!(truncate_text("Qısa", 10), "Qısa");
    }
}
