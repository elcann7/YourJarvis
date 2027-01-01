use jarvis_uia::{UiSnapshot, fold_bilingual};

/// Fallback for `wait_for_target(then:"type")` when the planner describes a generic input box
/// whose localized UIA name differs.
pub fn find_generic_edit_fallback<'a>(
    snap: &'a UiSnapshot,
    target: &str,
) -> Option<&'a jarvis_uia::UiElement> {
    let norm = fold_bilingual(target);
    let generic_input = [
        "mesaj", "message", "input", "yaz", "chat", "box", "qutu", "search", "axtar", "ara",
        "reply", "cavab", "text", "metn", "edit",
    ];
    if !generic_input.iter().any(|k| norm.contains(k)) {
        return None;
    }
    snap.elements
        .iter()
        .filter(|e| {
            e.is_enabled
                && !e.is_password
                && (e.role.eq_ignore_ascii_case("Edit")
                    || e.role.eq_ignore_ascii_case("Document")
                    || e.role.eq_ignore_ascii_case("ComboBox"))
        })
        .max_by_key(|e| {
            let w = (e.rect.right - e.rect.left).max(0) as i64;
            let h = (e.rect.bottom - e.rect.top).max(0) as i64;
            w * h
        })
}

pub use crate::confirm::{is_affirmative_override, is_cancel_reply};

/// Returns `true` only when a goal might be destructive/irreversible OR a tiny 1-3 word
/// explicit single-key shortcut — allowing all ordinary commands to start Turn 1 at **0 ms**.
pub fn goal_needs_pre_turn_dec2(raw: &str) -> bool {
    let n = fold_bilingual(raw);
    let words: Vec<&str> = n.split_whitespace().collect();
    if words.len() <= 3 {
        let quick_hints = [
            "bagla", "close", "kapat", "mute", "sus", "sesi", "scroll", "surusdur", "kaydir",
            "novbeti", "next", "prev", "onceki",
        ];
        if words.iter().any(|w| quick_hints.iter().any(|k| w.starts_with(k))) {
            return true;
        }
    }
    let risk_hints = [
        "sil", "delete", "remove", "format", "gonder", "send", "ode", "pay", "buy", "satin",
        "transfer", "publish", "paylas", "post", "email", "mail", "mesaj", "sifre", "password",
    ];
    words.iter().any(|w| risk_hints.iter().any(|k| w.starts_with(k)))
}

/// Detects short contextual follow-ups, hints, or corrections so they inherit the active
/// overarching mission and stay on stateful Antigravity instead of stateless Flash-Lite.
pub fn goal_looks_like_short_followup(raw: &str) -> bool {
    let trimmed = raw.trim();
    let n = fold_bilingual(trimmed);
    let words: Vec<&str> = n.split_whitespace().collect();
    if words.is_empty() {
        return false;
    }
    let followup_phrases = [
        "onu ", "bunu ", "oradan", "buradan", "altdaki", "ustdeki", "biraz asagi", "biraz yuxari",
        "ele demirem", "o yox", "bunu yox", "davam", "devam", "niye dayandin", "ekranda gor",
        "acilmir", "olmur", "olmad", "baglayasan", "yani ", "yeniden", "tekrar",
    ];
    if followup_phrases.iter().any(|p| n.contains(p)) {
        return true;
    }
    words.len() <= 2
        && matches!(
            words[0],
            "he" | "beli" | "yox" | "xeyr" | "ok" | "tamam" | "olar" | "yes" | "no" | "evet" | "hayir"
        )
}

/// Returns `true` when the user is explicitly asking about past sessions/memory so we invoke
/// 768d `gemini-embedding-2` hybrid recall; normal action commands use instant `<0.5ms` local BM25.
pub fn goal_looks_like_memory_query(raw: &str) -> bool {
    let n = fold_bilingual(raw);
    let mem_hints = [
        "bayaq", "dunen", "evvel", "xatirla", "yadinda", "yaddas", "kecmis", "gece", "earlier",
        "yesterday", "remember", "recall", "last time", "before", "what did we", "ne etmisdik",
        "hansini", "hansi", "kim", "kime",
    ];
    mem_hints.iter().any(|m| n.contains(m))
}

pub fn format_used_providers(used: &[String]) -> Option<String> {
    if used.is_empty() {
        None
    } else if used.len() == 1 {
        Some(used[0].clone())
    } else {
        Some(used.join(" → "))
    }
}

/// Routes simple Turn-1 everyday commands to direct Gemini Fast API (`gemini-3.1-flash-lite-preview`,
/// ~0.5s) while keeping sensitive/complex/deep tasks on Antigravity.
pub fn goal_is_quick_fast_api_candidate(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 220 {
        return false;
    }
    let n = fold_bilingual(trimmed);
    let heavy_markers = [
        "qeydiyyat",
        "qeydiyat",
        "hesab",
        "uye ol",
        "register",
        "sign up",
        "signup",
        "login",
        "sign in",
        "api key",
        "admin",
        "powershell",
        "terminal",
        "kod",
        "code",
        "script",
        "skript",
    ];
    !heavy_markers.iter().any(|m| n.contains(m))
}

pub fn goal_needs_deep_execution(raw: &str) -> bool {
    let n = fold_bilingual(raw);
    let deep_markers = [
        "arasdir",
        "research",
        "muqayise",
        "compare",
        "karsilastir",
        "oyna",
        "play",
        "tap",
        "find",
        "bul",
        "sec",
        "pick",
        "choose",
        "cek",
        "draw",
        "ciz",
        "redakte",
        "duzenle",
        "duzelt",
        "edit",
        "model",
        "maraqli",
        "interesting",
        "eynisini",
        "oxsar",
        "fayl",
        "file",
        "txt",
        "pdf",
        "csv",
        "cpu",
        "ram",
        "disk",
        "skript",
        "script",
        "desktop",
        "masa",
        "yarat",
        "create",
    ];
    let padded = format!(" {n} ");
    deep_markers
        .iter()
        .any(|m| padded.contains(&format!(" {m}")) || n.contains(m))
}

/// Dual-Brain Escalation: when running on fast `gemini-helium`, automatically escalates a stuck
/// turn (repeated no-effect or turn >= 4 on a deep problem-solving goal) to `gemini-4-neon`
/// so strategic problem solving (e.g. writing Python / complex diagnosis) kicks in automatically
/// without slowing down routine clicks!
pub fn should_escalate_to_strategic_brain(
    current_model: &str,
    turn: usize,
    consecutive_stalls: u32,
    deep_goal: bool,
) -> bool {
    let m = current_model.trim().to_ascii_lowercase();
    let is_fast_tier = m.is_empty() || m.contains("helium") || m.contains("hydrogen") || m == "auto";
    if !is_fast_tier {
        return false;
    }
    consecutive_stalls >= 2 || (deep_goal && turn >= 4)
}
