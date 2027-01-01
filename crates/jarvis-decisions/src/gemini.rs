use anyhow::{Result, anyhow};
use base64::Engine as _;
use reqwest::Client;
use serde_json::{Map, Value, json};
use std::time::Duration;

const DECISIONS_URL: &str = "https://generativelanguage.googleapis.com/v1beta/decisions";
const PRIMARY_MODEL_ID: &str = "gemini-decision-2";
const FALLBACK_MODEL_ID: &str = "gemini-decision-1";

#[derive(Debug, Clone)]
pub struct UtteranceRoute {
    pub for_assistant_prob: f64,
    pub quick_action: String,
    pub quick_action_prob: f64,
    pub is_destructive_prob: f64,
}

#[derive(Debug, Clone)]
pub struct Turn1Route {
    /// `"simple_fast"` (1-2 step OS/browser/app command) or `"complex_agent"`.
    pub route: String,
    pub route_prob: f64,
    /// Probability the utterance was addressed to the assistant (relevant for open-mic voice).
    pub for_assistant_prob: f64,
}

#[derive(Debug, Clone)]
pub struct ScreenCheckResult {
    pub goal_succeeded_prob: f64,
    pub blocking_popup_prob: f64,
    pub still_loading_prob: f64,
    pub sensitive_screen_prob: f64,
}

/// Client for Google's `gemini-decision-1` Decisions API (0 output tokens, free 10,000 RPD tier).
#[derive(Clone)]
pub struct GeminiDecisionClient {
    http: Client,
    api_key: String,
}

impl GeminiDecisionClient {
    pub fn new(api_key: impl Into<String>) -> Result<Self> {
        let key = api_key.into().trim().to_string();
        if key.is_empty() {
            return Err(anyhow!("Gemini API key is empty"));
        }
        let http = Client::builder()
            .https_only(true)
            .timeout(Duration::from_millis(2500))
            .build()?;
        Ok(Self { http, api_key: key })
    }

    async fn post_decision(&self, input: Value, questions: Value) -> Result<Value> {
        let mut last_err = None;
        for model in [PRIMARY_MODEL_ID, FALLBACK_MODEL_ID] {
            let body = json!({
                "model": model,
                "input": &input,
                "questions": &questions,
            });
            let resp = self
                .http
                .post(DECISIONS_URL)
                .header("x-goog-api-key", &self.api_key)
                .json(&body)
                .send()
                .await?;

            let status = resp.status();
            let val: Value = resp.json().await?;
            if status.is_success() {
                return Ok(val);
            }
            last_err = Some(anyhow!("{model} HTTP {}: {}", status, val));
            if status.as_u16() != 404 && status.as_u16() != 400 {
                break;
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("Gemini Decisions request failed")))
    }

    /// Evaluates spoken/typed input in one parallel zero-output-token pass across any language.
    pub async fn route_utterance(&self, text: &str) -> Result<UtteranceRoute> {
        let questions = json!({
            "for_assistant": {
                "type": "noul",
                "instructions": "Is the user speaking to their desktop assistant YourJarvis rather than another person in the room?",
                "criteria": {
                    "true_description": "A command, request, question, correction, or follow-up directed at the computer assistant.",
                    "false_description": "Side conversation with another person or background TV/media chatter."
                }
            },
            "quick_action": {
                "type": "choice",
                "instructions": "Does the entire request match one single instant desktop shortcut? Choose complex_plan if it requires finding elements, typing, or multiple steps.",
                "criteria": {
                    "close_tab": "Close the current browser tab.",
                    "complex_plan": "Requires opening a specific app/page, searching, clicking a target, typing, or multiple steps.",
                    "mute_audio": "Mute or unmute system or media audio.",
                    "next_tab": "Switch to the next browser tab on the right.",
                    "prev_tab": "Switch to the previous browser tab on the left.",
                    "scroll_down": "Scroll down on the current page.",
                    "scroll_up": "Scroll up on the current page."
                }
            },
            "is_destructive": {
                "type": "noul",
                "instructions": "Would fulfilling this request perform an irreversible or high-risk action?",
                "criteria": {
                    "true_description": "Deleting files, purchasing/paying, sending an email or message, posting publicly, or changing passwords.",
                    "false_description": "Reversible navigation, reading, searching, scrolling, or drafting without sending."
                }
            }
        });

        let val = self.post_decision(json!(text), questions).await?;
        let answers = &val["answers"];
        let for_assistant_prob = answers["for_assistant"]["noul"].as_f64().unwrap_or(0.5);
        let quick_action = answers["quick_action"]["choice"]
            .as_str()
            .unwrap_or("complex_plan")
            .to_string();
        let quick_action_prob = answers["quick_action"]["probabilities"][&quick_action]
            .as_f64()
            .unwrap_or(0.0);
        let is_destructive_prob = answers["is_destructive"]["noul"].as_f64().unwrap_or(0.0);

        Ok(UtteranceRoute {
            for_assistant_prob,
            quick_action,
            quick_action_prob,
            is_destructive_prob,
        })
    }

    /// Fast ~150ms Turn-1 Smart Router (`gemini-decision-2`, 0 output tokens, 10,000 RPD free):
    /// decides whether a command is a straightforward 1–3 step OS/browser/UI action suited for
    /// visual `gemini-3.5-flash-lite` (`simple_fast`, 500 RPD/key) or requires deep reasoning,
    /// coding, drawing, gaming, or complex synthesis (`complex_agent`).
    pub async fn classify_turn1_route(
        &self,
        goal: &str,
        active_app: &str,
    ) -> Result<Turn1Route> {
        let questions = json!({
            "route": {
                "type": "choice",
                "instructions": "Classify whether this desktop user request is a straightforward 1–3 step OS/browser/UI navigation action (which a fast visual model seeing the screen can handle directly), OR requires deep reasoning, coding, drawing, gaming, reading/summarizing, outbound messaging, or complex multi-step problem solving.",
                "criteria": {
                    "simple_fast": "A straightforward 1–3 step OS, browser, or on-screen UI action: open/close/focus/arrange an app or tab, open a website/URL, search on Google/YouTube/X/a visible search box, click a visible button/icon/menu/link/video, type text into a search bar or input box, scroll, dismiss a popup/dialog, or press a hotkey.",
                    "complex_agent": "Requires deep reasoning or heavy multi-step work: drawing in Paint or on-screen animations, playing games (Monkeytype/Dino/Aim/2048), reading/analyzing/summarizing screen content or articles, writing Python/PowerShell diagnostic scripts or files, sending messages in WhatsApp/Discord/Telegram, answering general knowledge/comparison questions, or complex troubleshooting."
                }
            },
            "for_assistant": {
                "type": "noul",
                "instructions": "Is the user directly addressing their desktop assistant with a real request rather than casual side-talk to another person?",
                "criteria": {
                    "true_description": "A real command, question, greeting, or follow-up directed at the assistant.",
                    "false_description": "Unrelated casual side conversation with someone else in the room."
                }
            }
        });

        let input = json!(format!("Active app: {active_app}\nUser request: {goal}"));
        let val = self.post_decision(input, questions).await?;
        let answers = &val["answers"];
        let route = answers["route"]["choice"]
            .as_str()
            .unwrap_or("complex_agent")
            .to_string();
        let route_prob = answers["route"]["probabilities"][&route]
            .as_f64()
            .unwrap_or(0.0);
        let for_assistant_prob = answers["for_assistant"]["noul"].as_f64().unwrap_or(1.0);

        Ok(Turn1Route {
            route,
            route_prob,
            for_assistant_prob,
        })
    }

    /// Selects the single best UIA element from a shortlisted set (e.g. Top-16) paired with a null-check noul.
    pub async fn select_ui_candidate(
        &self,
        goal: &str,
        candidates: &[(String, String)],
    ) -> Result<Option<(String, f64)>> {
        if candidates.is_empty() {
            return Ok(None);
        }
        let mut criteria = Map::new();
        for (id, desc) in candidates {
            criteria.insert(id.clone(), json!(desc));
        }
        criteria.insert(
            "z_no_match".to_string(),
            json!("None of the listed controls clearly matches the requested target."),
        );

        let questions = json!({
            "has_match": {
                "type": "noul",
                "instructions": format!("Does any listed control directly fulfill the user's immediate click/type target for goal: '{goal}'?"),
                "criteria": {
                    "true_description": "One of the listed UI controls is clearly the exact target.",
                    "false_description": "The target is missing, ambiguous, or requires visual inspection."
                }
            },
            "best_control": {
                "type": "choice",
                "instructions": format!("Which single UI control should be activated next to accomplish: '{goal}'?"),
                "criteria": Value::Object(criteria),
            }
        });

        let state = json!(format!("User goal: {goal}"));
        let val = self.post_decision(state, questions).await?;
        let answers = &val["answers"];
        let has_match = answers["has_match"]["noul"].as_f64().unwrap_or(0.0);
        if has_match < 0.72 {
            return Ok(None);
        }
        let Some(choice) = answers["best_control"]["choice"].as_str() else {
            return Ok(None);
        };
        if choice == "z_no_match" {
            return Ok(None);
        }
        let prob = answers["best_control"]["probabilities"][choice]
            .as_f64()
            .unwrap_or(0.0);
        if prob < 0.65 {
            return Ok(None);
        }
        Ok(Some((choice.to_string(), prob)))
    }

    /// Multimodal post-action verification: checks completion, popups, loading, and privacy in 1 free pass.
    pub async fn verify_screen_state(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
    ) -> Result<ScreenCheckResult> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes);
        let input = json!([
            { "type": "text", "text": format!("Target user goal: {goal}") },
            { "type": "image", "data": b64, "mime_type": "image/jpeg" }
        ]);
        let questions = json!({
            "goal_succeeded": {
                "type": "noul",
                "instructions": format!("Based on the current screen, is the user's goal '{goal}' visibly completed?"),
                "criteria": {
                    "true_description": "The intended page, app, action result, or typed text is clearly visible as requested.",
                    "false_description": "The goal is still incomplete, on the wrong screen, or failed."
                }
            },
            "blocking_popup": {
                "type": "noul",
                "instructions": "Is a modal dialog, cookie banner, login wall, or CAPTCHA blocking interaction?",
                "criteria": {
                    "true_description": "A popup, modal, consent box, or verification gate covers the target area.",
                    "false_description": "The main interface is unobstructed."
                }
            },
            "still_loading": {
                "type": "noul",
                "instructions": "Is the application or webpage currently mid-load (spinner, skeleton screen, blank white load)?",
                "criteria": {
                    "true_description": "Visible loading spinner, progress bar, or empty loading skeleton.",
                    "false_description": "Content has finished rendering."
                }
            },
            "sensitive_screen": {
                "type": "noul",
                "instructions": "Does the screenshot display exposed passwords, credit card numbers, seed phrases, or banking credentials?",
                "criteria": {
                    "true_description": "Visible private credentials, payment card digits, or password vault entries.",
                    "false_description": "Ordinary desktop or web content without exposed secrets."
                }
            }
        });

        let val = self.post_decision(input, questions).await?;
        let a = &val["answers"];
        Ok(ScreenCheckResult {
            goal_succeeded_prob: a["goal_succeeded"]["noul"].as_f64().unwrap_or(0.0),
            blocking_popup_prob: a["blocking_popup"]["noul"].as_f64().unwrap_or(0.0),
            still_loading_prob: a["still_loading"]["noul"].as_f64().unwrap_or(0.0),
            sensitive_screen_prob: a["sensitive_screen"]["noul"].as_f64().unwrap_or(0.0),
        })
    }

    /// Single-question multimodal `noul` sensor (0 output tokens) for general live semantic reflex loops.
    pub async fn ask_screen_yes_no(&self, question: &str, jpeg_bytes: &[u8]) -> Result<f64> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg_bytes);
        let input = json!([
            { "type": "image", "data": b64, "mime_type": "image/jpeg" }
        ]);
        let questions = json!({
            "cond": {
                "type": "noul",
                "instructions": question,
                "criteria": {
                    "true_description": "The described visual condition is clearly true right now on screen.",
                    "false_description": "The described visual condition is not present or not yet true."
                }
            }
        });
        let val = self.post_decision(input, questions).await?;
        Ok(val["answers"]["cond"]["noul"].as_f64().unwrap_or(0.0))
    }
}
