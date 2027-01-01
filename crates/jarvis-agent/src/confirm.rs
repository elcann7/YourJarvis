use jarvis_uia::fold_bilingual;

/// Result of a deterministic local safety/confirmation check.
#[derive(Debug, Clone, PartialEq)]
pub struct RiskAssessment {
    /// Risk probability in `0.0..=1.0`.
    pub prob: f32,
    /// Human-readable reason shown in the `Send / Confirm` floating card.
    pub reason: String,
}

/// Returns `true` when the user speaks or types an affirmative approval (`"göndər"`, `"təsdiqlə"`,
/// `"bəli"`, `"hə"`, `"send"`, `"approve"`, `"yes"`, `"ok"`, `"evet"`, etc.).
pub fn is_affirmative_override(raw: &str) -> bool {
    let n = fold_bilingual(raw)
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let triggers = [
        "beli",
        "he",
        "gonder",
        "qebul edirem",
        "qebul",
        "hec ne olmaz",
        "tesdiq",
        "tesdiqle",
        "davam et",
        "davam ele",
        "olar",
        "tamam",
        "ok",
        "yes",
        "send",
        "approve",
        "confirm",
        "go ahead",
        "proceed",
        "evet",
        "onayla",
        "da",
    ];
    let padded = format!(" {n} ");
    triggers.iter().any(|t| padded.contains(&format!(" {t} ")))
}

/// Returns `true` when the user speaks or types a cancellation (`"ləğv et"`, `"dayandır"`, `"yox"`,
/// `"xeyr"`, `"cancel"`, `"stop"`, `"no"`, `"iptal"`, etc.).
pub fn is_cancel_reply(raw: &str) -> bool {
    let n = fold_bilingual(raw)
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>();
    let triggers = [
        "xeyr",
        "yox",
        "legv",
        "cancel",
        "no",
        "stop",
        "dayan",
        "dayandir",
        "hayir",
        "iptal",
        "gonderme",
        "etme",
        "eleme",
    ];
    let words: Vec<&str> = n.split_whitespace().collect();
    words.iter().any(|w| triggers.contains(w))
}

/// Deterministic local safety classifier for user goals (works even when `DEC-2` is offline or
/// rate-limited): catches explicit destructive file operations, irreversible sends/publishes, and
/// financial transfers so Novcept displays the `Send / Confirm` floating card first.
pub fn assess_goal_risk(goal: &str) -> Option<RiskAssessment> {
    let norm = fold_bilingual(goal);
    let padded = format!(" {norm} ");

    // 1. Destructive OS / file deletion goals
    let destructive_phrases = [
        " format ",
        " formatla ",
        " recycle bin ",
        " zibil qutusunu bosalt",
        " butun fayllari sil",
        " hamisini sil",
        " delete all ",
        " remove all ",
        " wipe ",
        " shutdown ",
        " sondur ",
        " restart pc",
    ];
    if destructive_phrases.iter().any(|p| padded.contains(p)) {
        return Some(RiskAssessment {
            prob: 0.92,
            reason: format!(
                "Destructive action requested: \"{}\". Click Approve / Send or say \"göndər / bəli\" to confirm.",
                goal.trim()
            ),
        });
    }

    // 2. Irreversible outbound sends / payments / public posts
    let send_verbs = [
        " gonder", " send ", " paylas", " publish", " tweet ", " ode ", " pay ", " transfer ",
        " satin al", " purchase ", " checkout ",
    ];
    let outbound_targets = [
        " mesaj", " message", " email", " mail", " whatsapp", " telegram", " instagram", " dm ",
        " post", " mektub", " pul ", " money", " kart", " card", " sifaris", " order",
    ];
    if send_verbs.iter().any(|v| padded.contains(v))
        && outbound_targets.iter().any(|t| padded.contains(t))
    {
        return Some(RiskAssessment {
            prob: 0.86,
            reason: format!(
                "Outbound send / publish detected: \"{}\". Click Approve / Send or say \"göndər\" to proceed.",
                goal.trim()
            ),
        });
    }

    None
}

/// Deterministic guard for dangerous PowerShell / shell commands inside `AgentStep::RunShell`.
/// Returns `Some(RiskAssessment)` when a command would delete files, modify the registry,
/// format disks, force-kill system processes, or shut down Windows.
pub fn assess_shell_risk(command: &str) -> Option<RiskAssessment> {
    let lower = command.trim().to_ascii_lowercase();
    let patterns: &[(&str, f32, &str)] = &[
        ("remove-item", 0.90, "Deletes files or directories (`Remove-Item`)"),
        ("rm -rf", 0.95, "Recursively force-deletes files (`rm -rf`)"),
        ("del /f", 0.92, "Force-deletes files (`del /f`)"),
        ("rmdir /s", 0.92, "Recursively deletes directory (`rmdir /s`)"),
        ("clear-recyclebin", 0.90, "Permanently empties Recycle Bin"),
        ("format-volume", 0.99, "Formats a storage volume"),
        ("reg delete", 0.95, "Deletes Windows Registry keys"),
        ("stop-computer", 0.95, "Shuts down the computer"),
        ("restart-computer", 0.92, "Restarts the computer"),
        ("shutdown /", 0.95, "Shuts down or restarts Windows"),
        ("cipher /w", 0.98, "Wipes disk free space"),
    ];
    for &(pat, prob, label) in patterns {
        if lower.contains(pat) {
            return Some(RiskAssessment {
                prob,
                reason: format!("{label}: `{}`", command.trim()),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affirmative_and_cancel_cover_az_tr_en() {
        assert!(is_affirmative_override("göndər"));
        assert!(is_affirmative_override("Bəli, təsdiqlə"));
        assert!(is_affirmative_override("Send it please"));
        assert!(is_affirmative_override("approve"));
        assert!(!is_affirmative_override("operanı aç"));

        assert!(is_cancel_reply("ləğv et"));
        assert!(is_cancel_reply("yox, göndərmə"));
        assert!(is_cancel_reply("cancel"));
        assert!(is_cancel_reply("dayandır"));
        assert!(!is_cancel_reply("göndər"));
    }

    #[test]
    fn local_risk_detects_outbound_send_and_destructive_shell() {
        let send = assess_goal_risk("WhatsApp-da Elcana mesaj göndər")
            .expect("outbound message send should trigger confirmation");
        assert!(send.prob >= 0.85);

        let safe = assess_goal_risk("Operada YouTube aç");
        assert!(safe.is_none());

        let sh = assess_shell_risk("Remove-Item -Recurse -Force C:\\temp\\foo")
            .expect("Remove-Item must be flagged");
        assert!(sh.prob >= 0.90);

        let safe_sh = assess_shell_risk("Get-Process | Select-Object -First 5");
        assert!(safe_sh.is_none());
    }
}
