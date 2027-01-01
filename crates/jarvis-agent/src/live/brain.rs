use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use jarvis_core::{JarvisConfig, discover_gemini_credentials};
use jarvis_vision::{
    capture_region_rgb, enumerate_sensitive_window_rects, primary_screen_rect,
    redact_rects_in_image,
};
use serde_json::{Value, json};
use std::time::Duration;

const FAST_BRAIN_MODEL: &str = "gemini-3.5-flash-lite";
const DEEP_BRAIN_MODEL: &str = "gemini-helium";
const DEEP_PRIMARY_TIMEOUT_SECS: u64 = 5;
const FAST_TIMEOUT_SECS: u64 = 12;

/// Selects the primary and fallback Gemini model IDs for `ask_smart_brain`.
pub fn select_brain_models(depth: &str) -> (&'static str, Option<&'static str>) {
    if depth.trim().eq_ignore_ascii_case("deep") {
        (DEEP_BRAIN_MODEL, Some(FAST_BRAIN_MODEL))
    } else {
        (FAST_BRAIN_MODEL, None)
    }
}

/// Builds a concise multimodal `generateContent` payload for Live Mode's pocket smart brain.
pub fn build_brain_request_payload(question: &str, jpeg_b64: Option<&str>) -> Value {
    let mut parts = Vec::with_capacity(2);
    if let Some(b64) = jpeg_b64 {
        parts.push(json!({
            "inline_data": {
                "mime_type": "image/jpeg",
                "data": b64
            }
        }));
    }
    let prompt = format!(
        "You are Novcept's precision visual reasoning brain assisting a real-time voice agent.\n\
         Answer the question accurately and concisely (1–3 short sentences, or exact option/number/fix).\n\
         If reading a multiple-choice question, quiz, math problem, code error, or table on screen, verify every digit/symbol carefully before answering. Never guess when clearly unreadable.\n\
         Question: {question}"
    );
    parts.push(json!({ "text": prompt }));

    json!({
        "contents": [{ "role": "user", "parts": parts }],
        "generationConfig": {
            "temperature": 0.15,
            "maxOutputTokens": 420
        }
    })
}

/// Extracts plain text from a Gemini `generateContent` response JSON.
pub fn extract_brain_answer(val: &Value) -> Result<String> {
    let parts = val["candidates"][0]["content"]["parts"]
        .as_array()
        .ok_or_else(|| {
            let err = val["error"]["message"]
                .as_str()
                .unwrap_or("empty candidates in smart brain response");
            anyhow!("{err}")
        })?;
    let mut out = String::new();
    for p in parts {
        if let Some(t) = p["text"].as_str() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(t.trim());
        }
    }
    let cleaned = out.trim().to_string();
    if cleaned.is_empty() {
        Err(anyhow!("smart brain returned empty text"))
    } else {
        Ok(cleaned)
    }
}

/// Calls `Gemini 3.5 Flash Lite` (`depth="fast"`, ~0.9s) or `Gemini Helium` (`depth="deep"`,
/// auto-falling back to `3.5 Flash Lite` on rate limit) with an optional crisp `1280x720` screen
/// capture so `Gemini Live 1` has instant high-IQ visual reasoning in its pocket.
pub async fn query_smart_brain(
    cfg: &JarvisConfig,
    question: &str,
    depth: &str,
    include_screen: bool,
) -> Result<(String, &'static str)> {
    let (keys, _) = discover_gemini_credentials(cfg);
    let api_key = keys
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("Gemini API key not configured for ask_smart_brain"))?;
    let shield = cfg.privacy_shield;

    let jpeg_b64 = if include_screen {
        let rect = primary_screen_rect();
        let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            let mut img = capture_region_rgb(rect, 1280, 720)?;
            if shield {
                let sens = enumerate_sensitive_window_rects();
                let _ = redact_rects_in_image(&mut img, &sens);
            }
            img.encode_jpeg(80)
        })
        .await
        .context("screen capture join failed")??;
        Some(base64::engine::general_purpose::STANDARD.encode(&bytes))
    } else {
        None
    };

    let payload = build_brain_request_payload(question, jpeg_b64.as_deref());
    let (primary, fallback) = select_brain_models(depth);
    let primary_timeout = if fallback.is_some() {
        // Never stall 18–20s waiting on a rate-limited/slow deep model: cap primary at 5s and
        // immediately fail over to ultra-fast `gemini-3.5-flash-lite` (~1.5–2s)!
        Duration::from_secs(DEEP_PRIMARY_TIMEOUT_SECS)
    } else {
        Duration::from_secs(FAST_TIMEOUT_SECS)
    };

    match call_gemini_model(&api_key, primary, &payload, primary_timeout).await {
        Ok(ans) => Ok((ans, primary)),
        Err(primary_err) => {
            if let Some(fb) = fallback {
                match call_gemini_model(&api_key, fb, &payload, Duration::from_secs(FAST_TIMEOUT_SECS)).await {
                    Ok(ans) => Ok((ans, fb)),
                    Err(_) => Err(primary_err),
                }
            } else {
                Err(primary_err)
            }
        }
    }
}

async fn call_gemini_model(
    api_key: &str,
    model: &str,
    payload: &Value,
    timeout: Duration,
) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .context("failed to build HTTP client")?;
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={api_key}"
    );
    let resp = client
        .post(&url)
        .json(payload)
        .send()
        .await
        .with_context(|| format!("request to {model} failed"))?;
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .with_context(|| format!("invalid JSON from {model} (HTTP {status})"))?;
    if !status.is_success() {
        let msg = body["error"]["message"]
            .as_str()
            .unwrap_or("API error");
        return Err(anyhow!("{model} HTTP {status}: {msg}"));
    }
    extract_brain_answer(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_fast_and_deep_models_with_fallback() {
        assert_eq!(select_brain_models("fast"), (FAST_BRAIN_MODEL, None));
        assert_eq!(
            select_brain_models("deep"),
            (DEEP_BRAIN_MODEL, Some(FAST_BRAIN_MODEL))
        );
    }

    #[test]
    fn builds_multimodal_payload_and_extracts_answer() {
        let req = build_brain_request_payload("What is 17 * 23?", Some("AAAA"));
        let parts = req["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["inline_data"]["mime_type"], "image/jpeg");
        assert!(parts[1]["text"].as_str().unwrap().contains("17 * 23"));

        let fake_resp = json!({
            "candidates": [{
                "content": { "parts": [{ "text": "391" }] }
            }]
        });
        assert_eq!(extract_brain_answer(&fake_resp).unwrap(), "391");
    }
}
