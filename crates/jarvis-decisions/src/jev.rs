use anyhow::{Result, anyhow};
use base64::Engine as _;
use reqwest::Client;
use serde_json::{Value, json};
use std::time::Duration;

const JEV_ENDPOINT: &str = "https://api.typesafe.ai/v1/systemone";
const JEV_MODEL: &str = "jev-1.16.0";
const JEV_IMAGES_HEADER: &str = "TypeSafe-Danger-Zone-Images";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JevBoxResult {
    /// Probability from companion `Noul` that the requested target is actually present (`0.0..=1.0`).
    pub present_prob: f64,
    /// Model confidence returned on the `Box` answer (`0.0..=1.0`).
    pub box_confidence: f64,
    /// Normalized bounding box `[x_min, y_min, x_max, y_max]` (`left, top, right, bottom`) in `0.0..=1.0`.
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
}

impl JevBoxResult {
    pub fn center_norm(&self) -> (f64, f64) {
        (
            ((self.x_min + self.x_max) * 0.5).clamp(0.0, 1.0),
            ((self.y_min + self.y_max) * 0.5).clamp(0.0, 1.0),
        )
    }
}

/// Client for TypeSafe's `Jev` System One model ($0.042/1M input, $0 output) supporting `Box` grounding.
/// Requires the user's own `TYPESAFE_API_KEY` (entered in Studio or env; never hardcoded).
#[derive(Clone)]
pub struct JevClient {
    http: Client,
    api_key: String,
}

impl JevClient {
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        let key = api_key.into().trim().to_string();
        if key.is_empty() {
            return Err(anyhow!("TypeSafe API key is empty"));
        }
        let http = Client::builder()
            .https_only(true)
            .timeout(Duration::from_millis(4500))
            .build()?;
        Ok(Self { http, api_key: key })
    }

    /// Pairs a `Box` localization question with a companion `Noul` presence check in one pass,
    /// using TypeSafe's top-level `assets` image map and `TypeSafe-Danger-Zone-Images: true` header.
    pub async fn locate_target_box(
        &self,
        target_description: &str,
        jpeg_bytes: &[u8],
    ) -> Result<Option<JevBoxResult>> {
        let body = build_locate_box_request(target_description, jpeg_bytes);

        let resp = self
            .http
            .post(JEV_ENDPOINT)
            .bearer_auth(&self.api_key)
            .header(JEV_IMAGES_HEADER, "true")
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let val: Value = resp.json().await?;
        if !status.is_success() {
            return Err(anyhow!("TypeSafe Jev HTTP {}: {}", status, val));
        }

        Ok(parse_locate_box_response(&val))
    }
}

fn build_locate_box_request(target_description: &str, jpeg_bytes: &[u8]) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes);
    json!({
        "model": JEV_MODEL,
        "state": {
            "screen": "screen_img"
        },
        "assets": {
            "screen_img": {
                "type": "image",
                "format": "jpg",
                "data_base64": b64
            }
        },
        "questions": {
            "target_present": {
                "type": "noul",
                "instructions": format!("Is '{target_description}' visibly present in `screen`?")
            },
            "target_box": {
                "type": "box",
                "instructions": format!("the {target_description} in `screen`")
            }
        }
    })
}

fn parse_locate_box_response(val: &Value) -> Option<JevBoxResult> {
    let answers = &val["answers"];
    let present_prob = answers["target_present"]["noul"]
        .as_f64()
        .or_else(|| answers["target_present"]["probability"].as_f64())
        .unwrap_or(0.0);
    if present_prob < 0.60 {
        return None;
    }

    let box_ans = &answers["target_box"];
    let b = &box_ans["box"];
    let x1 = b["left"]
        .as_f64()
        .or_else(|| b["x_min"].as_f64())
        .or_else(|| b["x1"].as_f64())?;
    let y1 = b["top"]
        .as_f64()
        .or_else(|| b["y_min"].as_f64())
        .or_else(|| b["y1"].as_f64())?;
    let x2 = b["right"]
        .as_f64()
        .or_else(|| b["x_max"].as_f64())
        .or_else(|| b["x2"].as_f64())?;
    let y2 = b["bottom"]
        .as_f64()
        .or_else(|| b["y_max"].as_f64())
        .or_else(|| b["y2"].as_f64())?;

    if x2 <= x1 || y2 <= y1 {
        return None;
    }

    let box_confidence = box_ans["confidence"].as_f64().unwrap_or(present_prob);

    Some(JevBoxResult {
        present_prob,
        box_confidence,
        x_min: x1.clamp(0.0, 1.0),
        y_min: y1.clamp(0.0, 1.0),
        x_max: x2.clamp(0.0, 1.0),
        y_max: y2.clamp(0.0, 1.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_official_assets_box_request() {
        let req = build_locate_box_request("Submit button", b"fakejpeg");
        assert_eq!(req["model"], JEV_MODEL);
        assert_eq!(req["state"]["screen"], "screen_img");
        assert_eq!(req["assets"]["screen_img"]["type"], "image");
        assert_eq!(req["assets"]["screen_img"]["format"], "jpg");
        assert_eq!(req["questions"]["target_present"]["type"], "noul");
        assert_eq!(req["questions"]["target_box"]["type"], "box");
    }

    #[test]
    fn parses_official_left_top_right_bottom_box_response() {
        let resp = json!({
            "model": "jev-1.16.0",
            "answers": {
                "target_present": { "type": "noul", "noul": 0.94 },
                "target_box": {
                    "type": "box",
                    "box": { "left": 0.40, "top": 0.20, "right": 0.60, "bottom": 0.40 },
                    "confidence": 0.91
                }
            }
        });
        let hit = parse_locate_box_response(&resp).expect("should parse box");
        assert!((hit.present_prob - 0.94).abs() < 1e-6);
        assert!((hit.box_confidence - 0.91).abs() < 1e-6);
        assert_eq!(hit.center_norm(), (0.5, 0.30000000000000004));
    }

    #[test]
    fn rejects_absent_target_when_noul_low() {
        let resp = json!({
            "answers": {
                "target_present": { "type": "noul", "noul": 0.12 },
                "target_box": {
                    "type": "box",
                    "box": { "left": 0.1, "top": 0.1, "right": 0.2, "bottom": 0.2 },
                    "confidence": 0.40
                }
            }
        });
        assert!(parse_locate_box_response(&resp).is_none());
    }
}
