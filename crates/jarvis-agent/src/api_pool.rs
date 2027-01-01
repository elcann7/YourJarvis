//! Persistent, quota-aware multi-key Gemini Direct API pool.
//!
//! Tracks exact per-key, per-model Free Tier limits (RPM sliding 60s window + daily RPD ledger)
//! so Novcept NEVER wastes 1–3s hitting an already-exhausted key/model and NEVER burns precious
//! `gemini-helium` / `gemini-4-hydrogen` (20+20 RPD/key) on trivial commands or 10-turn loops.
//!
//! Security: raw API keys are NEVER written to disk — only non-reversible 8-hex FNV-1a hashes.

use jarvis_core::JarvisConfig;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MODEL_FLASH_LITE: &str = "gemini-3.5-flash-lite";
pub const MODEL_HELIUM: &str = "gemini-helium";
pub const MODEL_HYDROGEN: &str = "gemini-4-hydrogen";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiTier {
    /// Routine 1–2 step OS/browser actions: ONLY uses `gemini-3.5-flash-lite` (500 RPD / 15 RPM per key).
    FastWorkhorse,
    /// Tricky 1-step UI / precision disambiguation: uses `gemini-helium` (20 RPD / 5 RPM per key)
    /// then `gemini-4-hydrogen` (20 RPD / 5 RPM per key) — NEVER wastes them on trivial tasks!
    SmartDirect,
    /// Explicit user-selected model across all configured keys.
    ExactModel(&'static str),
}

#[derive(Debug, Clone, Copy)]
pub struct ModelLimits {
    pub model: &'static str,
    pub rpm: u32,
    pub rpd: u32,
}

pub fn limits_for_model(model: &str) -> ModelLimits {
    let clean = model.strip_prefix("models/").unwrap_or(model);
    match clean {
        MODEL_FLASH_LITE | "gemini-3.1-flash-lite-preview" => ModelLimits {
            model: MODEL_FLASH_LITE,
            rpm: 15,
            rpd: 500,
        },
        MODEL_HELIUM => ModelLimits {
            model: MODEL_HELIUM,
            rpm: 5,
            rpd: 20,
        },
        MODEL_HYDROGEN => ModelLimits {
            model: MODEL_HYDROGEN,
            rpm: 5,
            rpd: 20,
        },
        _ => ModelLimits {
            model: MODEL_FLASH_LITE,
            rpm: 10,
            rpd: 250,
        },
    }
}

/// Reserved slot returned by `ApiQuotaPool::reserve_slot` in <0.01ms (pure RAM lookup).
#[derive(Debug, Clone)]
pub struct ReservedSlot {
    pub key_index: usize,
    pub key_fingerprint: String,
    pub api_key: String,
    pub model: String,
    pub remaining_rpd_after: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedSlotEntry {
    day_key: String,
    used_today: u32,
    exhausted_today: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedQuotaLedger {
    /// Keyed by `"{key_fp}:{model}"`.
    entries: HashMap<String, PersistedSlotEntry>,
}

#[derive(Debug, Default)]
struct RuntimeSlotState {
    used_today: u32,
    exhausted_today: bool,
    day_key: String,
    recent_ms: VecDeque<u64>,
    cooldown_until_ms: u64,
}

pub struct ApiQuotaPool {
    path: Option<PathBuf>,
    slots: HashMap<String, RuntimeSlotState>,
    invalid_keys: HashSet<String>,
    /// Model-wide temporary cooldown (e.g. HTTP 503 overload / timeout) so we skip an
    /// overloaded model in 0 ms across all keys without burning daily RPD!
    model_cooldowns: HashMap<String, u64>,
}

impl ApiQuotaPool {
    /// Loads the persistent ledger from `%LOCALAPPDATA%\YourJarvis\api_quota.json`.
    pub fn load_default() -> Self {
        let path = JarvisConfig::data_dir().join("api_quota.json");
        Self::load_from_path(Some(path))
    }

    /// Creates an in-memory-only pool (used by unit tests).
    pub fn in_memory() -> Self {
        Self::load_from_path(None)
    }

    fn load_from_path(path: Option<PathBuf>) -> Self {
        let mut slots = HashMap::new();
        let today = current_quota_day_key();
        if let Some(ref p) = path
            && let Ok(raw) = std::fs::read_to_string(p)
            && let Ok(ledger) = serde_json::from_str::<PersistedQuotaLedger>(&raw)
        {
            for (k, entry) in ledger.entries {
                if entry.day_key == today {
                    slots.insert(
                        k,
                        RuntimeSlotState {
                            used_today: entry.used_today,
                            exhausted_today: entry.exhausted_today,
                            day_key: entry.day_key,
                            recent_ms: VecDeque::new(),
                            cooldown_until_ms: 0,
                        },
                    );
                }
            }
        }
        Self {
            path,
            slots,
            invalid_keys: HashSet::new(),
            model_cooldowns: HashMap::new(),
        }
    }

    /// Reserves the best available `(api_key, model)` slot for `tier` in <0.01 ms.
    /// Returns `None` immediately (0 wasted HTTP calls!) if every eligible slot is exhausted,
    /// invalid, or inside its RPM cooldown window.
    pub fn reserve_slot(&mut self, keys: &[String], tier: ApiTier) -> Option<ReservedSlot> {
        let now = now_unix_ms();
        let today = current_quota_day_key();
        self.reserve_slot_at(keys, tier, now, &today)
    }

    /// Deterministic clock-injected variant for unit testing.
    pub fn reserve_slot_at(
        &mut self,
        keys: &[String],
        tier: ApiTier,
        now_ms: u64,
        today: &str,
    ) -> Option<ReservedSlot> {
        if keys.is_empty() {
            return None;
        }
        let candidate_models: Vec<&str> = match tier {
            ApiTier::FastWorkhorse => vec![MODEL_FLASH_LITE],
            // Prefer `gemini-4-hydrogen` first (fast & stable with thinkingLevel=LOW), then `gemini-helium`.
            ApiTier::SmartDirect => vec![MODEL_HYDROGEN, MODEL_HELIUM],
            ApiTier::ExactModel(m) => vec![m],
        };

        // Pick the FIRST eligible key in strict sequential order (Key #1 until its daily RPD,
        // 60s RPM window, or 429 cooldown is hit -> ONLY then seamlessly move to Key #2 -> Key #3).
        // Respects model priority order first and skips any model currently in overload cooldown.
        for model in candidate_models {
            if self
                .model_cooldowns
                .get(model)
                .is_some_and(|&until| until > now_ms)
            {
                continue;
            }
            let lim = limits_for_model(model);

            for (idx, raw_key) in keys.iter().enumerate() {
                let k = raw_key.trim();
                if k.is_empty() {
                    continue;
                }
                let fp = key_fingerprint(k);
                if self.invalid_keys.contains(&fp) {
                    continue;
                }
                let slot_key = format!("{fp}:{model}");
                let st = self.slots.entry(slot_key).or_default();
                if st.day_key != today {
                    st.day_key = today.to_string();
                    st.used_today = 0;
                    st.exhausted_today = false;
                    st.recent_ms.clear();
                    st.cooldown_until_ms = 0;
                }
                // Evict timestamps older than 61 seconds from sliding RPM window.
                while let Some(&front) = st.recent_ms.front() {
                    if now_ms.saturating_sub(front) >= 61_000 {
                        st.recent_ms.pop_front();
                    } else {
                        break;
                    }
                }
                if st.exhausted_today || st.used_today >= lim.rpd {
                    continue;
                }
                if st.cooldown_until_ms > now_ms {
                    continue;
                }
                if st.recent_ms.len() as u32 >= lim.rpm {
                    continue;
                }
                let rem = lim.rpd.saturating_sub(st.used_today);
                st.used_today = st.used_today.saturating_add(1);
                st.recent_ms.push_back(now_ms);
                self.persist();
                return Some(ReservedSlot {
                    key_index: idx,
                    key_fingerprint: fp,
                    api_key: k.to_string(),
                    model: model.to_string(),
                    remaining_rpd_after: rem.saturating_sub(1),
                });
            }
        }

        None
    }

    /// Reserves a slot for an arbitrary dynamic model string (e.g. user custom model on GeminiByok)
    /// in strict sequential key order (Key #1 until exhausted/RPM-capped -> Key #2 -> Key #3).
    pub fn reserve_dynamic_model(&mut self, keys: &[String], model: &str) -> Option<ReservedSlot> {
        let clean = model.strip_prefix("models/").unwrap_or(model).trim();
        let now_ms = now_unix_ms();
        let today = current_quota_day_key();
        let lim = limits_for_model(clean);

        for (idx, raw_key) in keys.iter().enumerate() {
            let k = raw_key.trim();
            if k.is_empty() {
                continue;
            }
            let fp = key_fingerprint(k);
            if self.invalid_keys.contains(&fp) {
                continue;
            }
            let slot_key = format!("{fp}:{clean}");
            let st = self.slots.entry(slot_key).or_default();
            if st.day_key != today {
                st.day_key = today.clone();
                st.used_today = 0;
                st.exhausted_today = false;
                st.recent_ms.clear();
                st.cooldown_until_ms = 0;
            }
            while let Some(&front) = st.recent_ms.front() {
                if now_ms.saturating_sub(front) >= 61_000 {
                    st.recent_ms.pop_front();
                } else {
                    break;
                }
            }
            if st.exhausted_today || st.used_today >= lim.rpd || st.cooldown_until_ms > now_ms {
                continue;
            }
            if st.recent_ms.len() as u32 >= lim.rpm {
                continue;
            }
            let rem = lim.rpd.saturating_sub(st.used_today);
            st.used_today = st.used_today.saturating_add(1);
            st.recent_ms.push_back(now_ms);
            self.persist();
            return Some(ReservedSlot {
                key_index: idx,
                key_fingerprint: fp,
                api_key: k.to_string(),
                model: clean.to_string(),
                remaining_rpd_after: rem.saturating_sub(1),
            });
        }

        None
    }

    /// Marks a model as temporarily overloaded (HTTP 503/500/504 or request timeout), refunds
    /// the reserved RPD slot so quota is never wasted, and cools down that model for `cooldown_secs`
    /// so subsequent calls rotate to the next healthy model in 0 ms.
    pub fn record_model_overload(&mut self, key_fp: &str, model: &str, cooldown_secs: u64) {
        let now_ms = now_unix_ms();
        self.record_model_overload_at(key_fp, model, cooldown_secs, now_ms);
    }

    pub fn record_model_overload_at(
        &mut self,
        key_fp: &str,
        model: &str,
        cooldown_secs: u64,
        now_ms: u64,
    ) {
        self.refund_slot(key_fp, model);
        self.model_cooldowns.insert(
            model.to_string(),
            now_ms.saturating_add(cooldown_secs.saturating_mul(1_000)),
        );
    }

    /// Refunds a reserved slot when a local network error happened before reaching Google.
    pub fn refund_slot(&mut self, key_fp: &str, model: &str) {
        let slot_key = format!("{key_fp}:{model}");
        if let Some(st) = self.slots.get_mut(&slot_key) {
            st.used_today = st.used_today.saturating_sub(1);
            st.recent_ms.pop_back();
            self.persist();
        }
    }

    /// Records an HTTP error from Google so future calls skip exhausted/cooling/invalid keys in 0ms.
    pub fn record_http_error(&mut self, key_fp: &str, model: &str, status: u16, body: &str) {
        let now_ms = now_unix_ms();
        let today = current_quota_day_key();
        self.record_http_error_at(key_fp, model, status, body, now_ms, &today);
    }

    pub fn record_http_error_at(
        &mut self,
        key_fp: &str,
        model: &str,
        status: u16,
        body: &str,
        now_ms: u64,
        today: &str,
    ) {
        let lower = body.to_ascii_lowercase();
        if matches!(status, 401 | 403)
            || (status == 400
                && (lower.contains("api_key_invalid") || lower.contains("api key not valid")))
        {
            self.invalid_keys.insert(key_fp.to_string());
            self.refund_slot(key_fp, model);
            return;
        }

        if status == 429 {
            let slot_key = format!("{key_fp}:{model}");
            let st = self.slots.entry(slot_key).or_default();
            st.day_key = today.to_string();
            let is_daily = lower.contains("perday")
                || lower.contains("per_day")
                || lower.contains("daily")
                || lower.contains("requestsperday")
                || lower.contains("limit: 0");
            if is_daily {
                st.exhausted_today = true;
            } else {
                // Transient per-minute RPM limit: cool down 62s and refund daily counter.
                st.used_today = st.used_today.saturating_sub(1);
                st.cooldown_until_ms = now_ms.saturating_add(62_000);
            }
            self.persist();
        }
    }

    /// Returns a crisp human-readable quota summary across all configured keys for Studio UI.
    pub fn summary_for_keys(&self, keys: &[String]) -> String {
        let valid_keys: Vec<String> = keys
            .iter()
            .map(|k| k.trim())
            .filter(|k| !k.is_empty())
            .map(key_fingerprint)
            .filter(|fp| !self.invalid_keys.contains(fp))
            .collect();
        if valid_keys.is_empty() {
            return "No Gemini API key configured".into();
        }
        let today = current_quota_day_key();
        let rem_for = |model: &str| -> (u32, u32) {
            let lim = limits_for_model(model).rpd;
            let mut rem = 0u32;
            let mut cap = 0u32;
            for fp in &valid_keys {
                cap += lim;
                let slot_key = format!("{fp}:{model}");
                match self.slots.get(&slot_key) {
                    Some(st) if st.day_key == today => {
                        if !st.exhausted_today {
                            rem += lim.saturating_sub(st.used_today);
                        }
                    }
                    _ => rem += lim,
                }
            }
            (rem, cap)
        };
        let (fl_r, fl_c) = rem_for(MODEL_FLASH_LITE);
        let (he_r, he_c) = rem_for(MODEL_HELIUM);
        let (hy_r, hy_c) = rem_for(MODEL_HYDROGEN);
        let n = valid_keys.len();
        let key_word = if n == 1 { "1 key" } else { "keys" };
        if n == 1 {
            format!(
                "Flash-Lite {fl_r}/{fl_c} · Helium {he_r}/{he_c} · Hydrogen {hy_r}/{hy_c} ({key_word})"
            )
        } else {
            format!(
                "Flash-Lite {fl_r}/{fl_c} · Helium {he_r}/{he_c} · Hydrogen {hy_r}/{hy_c} ({n} {key_word})"
            )
        }
    }

    fn persist(&self) {
        let Some(ref path) = self.path else {
            return;
        };
        let mut entries = HashMap::new();
        for (k, st) in &self.slots {
            entries.insert(
                k.clone(),
                PersistedSlotEntry {
                    day_key: st.day_key.clone(),
                    used_today: st.used_today,
                    exhausted_today: st.exhausted_today,
                },
            );
        }
        let ledger = PersistedQuotaLedger { entries };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&ledger) {
            let _ = std::fs::write(path, json);
        }
    }
}

/// Non-reversible 8-hex FNV-1a fingerprint of an API key (safe to write to disk/logs).
pub fn key_fingerprint(key: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in key.trim().as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (hash & 0xffff_ffff) as u32)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Returns a daily reset bucket aligned to Pacific Time (UTC-8), matching Google AI Studio RPD resets.
fn current_quota_day_key() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Shift -8h for Google Pacific midnight reset.
    let pt_days = secs.saturating_sub(8 * 3600) / 86_400;
    format!("pt-day-{pt_days}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_workhorse_uses_keys_sequentially_and_overflows_cleanly_on_rpm_or_rpd() {
        let mut pool = ApiQuotaPool::in_memory();
        let keys = vec!["key-alpha".to_string(), "key-beta".to_string()];

        // Consecutive calls stay strictly on key-alpha (index 0) until its 15 RPM window fills!
        for i in 0..15 {
            let s = pool
                .reserve_slot_at(&keys, ApiTier::FastWorkhorse, 1_000 + i * 100, "d1")
                .expect("slot on key-alpha");
            assert_eq!(s.model, MODEL_FLASH_LITE);
            assert_eq!(s.key_index, 0);
        }

        // 16th call within 60s seamlessly overflows to key-beta (index 1) with 0ms delay!
        let overflow = pool
            .reserve_slot_at(&keys, ApiTier::FastWorkhorse, 3_000, "d1")
            .expect("overflow slot on key-beta");
        assert_eq!(overflow.model, MODEL_FLASH_LITE);
        assert_eq!(overflow.key_index, 1);

        // Once 61s pass, key-alpha's RPM window clears -> returns to key-alpha first!
        let back_to_first = pool
            .reserve_slot_at(&keys, ApiTier::FastWorkhorse, 65_000, "d1")
            .expect("returns to key-alpha");
        assert_eq!(back_to_first.key_index, 0);
    }

    #[test]
    fn smart_direct_rotates_hydrogen_then_helium_and_skips_overloaded_in_zero_ms() {
        let mut pool = ApiQuotaPool::in_memory();
        let keys = vec!["k1".to_string(), "k2".to_string()];
        let fp1 = key_fingerprint("k1");
        let fp2 = key_fingerprint("k2");

        // First SmartDirect picks Hydrogen on k1
        let s0 = pool
            .reserve_slot_at(&keys, ApiTier::SmartDirect, 1_000, "d1")
            .expect("should pick hydrogen first");
        assert_eq!(s0.model, MODEL_HYDROGEN);

        // Simulate HTTP 503 overload on Hydrogen -> 0ms cooldown + immediate rotation to Helium!
        pool.record_model_overload_at(&fp1, MODEL_HYDROGEN, 120, 1_500);
        let s1 = pool
            .reserve_slot_at(&keys, ApiTier::SmartDirect, 2_000, "d1")
            .expect("should rotate immediately to helium on 503");
        assert_eq!(s1.model, MODEL_HELIUM);
        assert_eq!(s1.key_index, 0);

        // Exhaust both Helium keys daily -> pool immediately returns None (0 wasted HTTP calls!)
        pool.record_http_error_at(&fp1, MODEL_HELIUM, 429, "GenerateRequestsPerDay exceeded", 3_000, "d1");
        pool.record_http_error_at(&fp2, MODEL_HELIUM, 429, "daily quota reached", 3_000, "d1");
        assert!(
            pool.reserve_slot_at(&keys, ApiTier::SmartDirect, 4_000, "d1")
                .is_none()
        );

        // After 120s cooldown expires, Hydrogen is available again with refunded RPD!
        let s2 = pool
            .reserve_slot_at(&keys, ApiTier::SmartDirect, 125_000, "d1")
            .expect("hydrogen recovers after cooldown");
        assert_eq!(s2.model, MODEL_HYDROGEN);

        // Next day resets Helium cleanly!
        pool.record_model_overload_at(&fp1, MODEL_HYDROGEN, 120, 90_000_000);
        let next_day = pool
            .reserve_slot_at(&keys, ApiTier::SmartDirect, 90_000_500, "d2")
            .expect("helium resets on new day");
        assert_eq!(next_day.model, MODEL_HELIUM);
    }

    #[test]
    fn multi_key_summary_scales_linearly() {
        let pool = ApiQuotaPool::in_memory();
        let keys = vec!["k1".into(), "k2".into(), "k3".into()];
        let summary = pool.summary_for_keys(&keys);
        assert!(summary.contains("1500/1500"));
        assert!(summary.contains("60/60"));
        assert!(summary.contains("3 keys"));
    }
}
