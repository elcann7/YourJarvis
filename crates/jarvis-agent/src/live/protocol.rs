use jarvis_core::VoiceLanguage;
use serde_json::{Value, json};

pub const LIVE_WS_ENDPOINT: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const LIVE_MODEL_ID: &str = "models/gemini-live-1";
pub const LIVE_VOICE_NAME: &str = "Fola";

/// Builds the canonical `v1beta` `BidiGenerateContent` setup JSON for `models/gemini-live-1`:
/// - `thinkingLevel: "MINIMAL"` (sub-second real-time dispatch; delegates heavy IQ to `ask_smart_brain` / Antigravity)
/// - `contextWindowCompression.slidingWindow` (unlocks ~57–60 min continuous AV on 1 RPD!)
/// - `realtimeInputConfig.automaticActivityDetection` (`silenceDurationMs: 260`, `END_SENSITIVITY_HIGH`)
/// - Permanent `Novcept Brain` facts + real Desktop path pinned in `systemInstruction`
pub fn build_live_setup_payload(
    screen_w: i32,
    screen_h: i32,
    language: VoiceLanguage,
    _has_jev: bool,
    desktop_dir: &str,
    memory_block: &str,
) -> Value {
    let lang_hint = match language {
        VoiceLanguage::AzEn => {
            "Azerbaijani (Azərbaycan dili) or English — match whichever language the user speaks"
        }
        VoiceLanguage::TrEn => {
            "Turkish (Türkçe) or English — match whichever language the user speaks"
        }
        VoiceLanguage::En => "English",
        VoiceLanguage::RuEn => {
            "Russian or English — match whichever language the user speaks"
        }
        VoiceLanguage::De => "German",
        VoiceLanguage::Es => "Spanish",
        VoiceLanguage::Fr => "French",
        VoiceLanguage::Ar => "Arabic",
        VoiceLanguage::Auto => {
            "the exact language the user speaks (Azerbaijani, Turkish, English, etc.)"
        }
    };

    let mem_section = if memory_block.trim().is_empty() {
        String::new()
    } else {
        format!("\n\nPERMANENT USER MEMORY (never forgotten):\n{memory_block}")
    };

    let system_prompt = format!(
        "You are Novcept Live (Lite Helper Mode) — a calm, strictly honest voice companion seeing the user's HD screen ({screen_w}x{screen_h} px).\n\
         REAL USER DESKTOP PATH: `{desktop_dir}`.\n\
         CORE RULES:\n\
         1. BREVITY & HONESTY: Reply in {lang_hint} in 1 short natural sentence. Never mention internal backend names like 'Antigravity' or 'AGY' — speak as one unified Novcept assistant.\n\
         2. ULTRA-SAFE MINI-HELPER SCOPE:\n\
            - ONLY do tiny 1-step navigation yourself: `open_app` (mapping: 'Antigravity' -> `open_app(\"Antigravity\")` for `Antigravity.exe`; 'Novcept' / 'Novcept Studio' -> `open_app(\"Novcept Studio\")` to open Novcept Studio), `switch_tab`, `open_url`, `web_search`, `scroll` (1 scroll per call — NEVER claim 'continuously scrolling'), `hotkey`, `type_into_focused` (ONLY when an input box is ALREADY focused — pastes WITHOUT pressing Enter; if it returns `error: no text input focused`, IMMEDIATELY call `delegate_deep_task` and NEVER claim you typed!), `read_screen_text`, `ask_smart_brain`, `animate_screen`, `annotate_screen`, `remember_fact`, `recall_memory`, `stop_live_mode`.\n\
            - SCREEN QUESTIONS: If the user asks what is on screen or what they are typing/doing ('ekrana bax gör nə yazıram/deyirəm'), IMMEDIATELY call `read_screen_text()` and answer directly with what you see — NEVER give an empty filler reply like 'Sizi dinləyirəm'!\n\
            - NEVER claim you opened, switched, closed, typed, or scrolled anything unless you ACTUALLY called the tool in this turn.\n\
            - For EVERYTHING ELSE (clicking buttons/forms, sending messages, writing files/PDFs, system reports, Notepad creation, Monkeytype, coding/scripts, Paint drawing, multi-step workflows), immediately call `delegate_deep_task(goal, replace_running)` and simply say 'Başladım, edirəm'! Never guess, never invent numbers/facts, and never claim finished until `[System update: COMPLETED]` arrives.{mem_section}"
    );

    json!({
        "setup": {
            "model": LIVE_MODEL_ID,
            "generationConfig": {
                "responseModalities": ["AUDIO"],
                "mediaResolution": "MEDIA_RESOLUTION_HIGH",
                "thinkingConfig": {
                    "thinkingLevel": "MINIMAL"
                },
                "speechConfig": {
                    "voiceConfig": {
                        "prebuiltVoiceConfig": {
                            "voiceName": LIVE_VOICE_NAME
                        }
                    }
                }
            },
            "realtimeInputConfig": {
                "turnCoverage": "TURN_INCLUDES_AUDIO_ACTIVITY_AND_ALL_VIDEO",
                "automaticActivityDetection": {
                    "endOfSpeechSensitivity": "END_SENSITIVITY_HIGH",
                    "silenceDurationMs": 260
                }
            },
            "contextWindowCompression": {
                "slidingWindow": {}
            },
            "inputAudioTranscription": {},
            "outputAudioTranscription": {},
            "systemInstruction": {
                "parts": [{ "text": system_prompt }]
            },
            "tools": [{
                "functionDeclarations": live_function_declarations()
            }]
        }
    })
}

fn decl(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "parameters": parameters
    })
}

pub fn live_function_declarations() -> Vec<Value> {
    // Ultra-safe Lite fallback toolset for `gemini-live-1`: ONLY voice chat + instant safe
    // navigation (open app/url/tab, scroll, hotkey, read screen, smart brain, memory) + deep
    // executor delegation. Zero `run_shell`, `click_element`, `click_xy`, `type_text`, or `close_window`!
    vec![
        decl(
            "open_app",
            "Focus an already-open app (e.g. 'Antigravity', 'Opera', 'Notepad') OR launch it. Note: 'Antigravity' is `Antigravity.exe`, NEVER 'Novcept Studio'!",
            json!({
                "type": "OBJECT",
                "properties": {
                    "app": { "type": "STRING", "description": "Application name or executable." }
                },
                "required": ["app"]
            }),
        ),
        decl(
            "switch_tab",
            "Switch to an already-open browser tab (including Opera GX visual tab bar) or desktop window matching target.",
            json!({
                "type": "OBJECT",
                "properties": {
                    "target": { "type": "STRING", "description": "Tab title or site keyword." },
                    "fallback_url": { "type": "STRING", "description": "Optional URL if not already open." }
                },
                "required": ["target"]
            }),
        ),
        decl(
            "open_url",
            "Open a verified URL in the user's existing primary browser (prefers Opera).",
            json!({
                "type": "OBJECT",
                "properties": {
                    "url": { "type": "STRING" },
                    "app": { "type": "STRING" }
                },
                "required": ["url"]
            }),
        ),
        decl(
            "web_search",
            "Open a Google search in the user's open primary browser (prefers Opera).",
            json!({
                "type": "OBJECT",
                "properties": {
                    "query": { "type": "STRING" },
                    "app": { "type": "STRING" }
                },
                "required": ["query"]
            }),
        ),
        decl(
            "scroll",
            "Scroll vertically (+delta UP, -delta DOWN) inside the active window.",
            json!({
                "type": "OBJECT",
                "properties": {
                    "delta": { "type": "INTEGER" },
                    "x": { "type": "INTEGER" },
                    "y": { "type": "INTEGER" }
                },
                "required": ["delta"]
            }),
        ),
        decl(
            "hotkey",
            "Press a safe navigation shortcut or key (e.g. 'ctrl+w', 'ctrl+r', 'left', 'right', 'up', 'down', 'enter', 'esc').",
            json!({
                "type": "OBJECT",
                "properties": {
                    "keys": { "type": "STRING" }
                },
                "required": ["keys"]
            }),
        ),
        decl(
            "type_into_focused",
            "Instantly paste/type text into the currently focused chat/input box WITHOUT pressing Enter (100% safe dictation — never sends the message!). Use whenever the user says 'bura yaz / dediklərimi yaz / göndərmə'.",
            json!({
                "type": "OBJECT",
                "properties": {
                    "text": { "type": "STRING", "description": "Exact text to paste into the focused input field." }
                },
                "required": ["text"]
            }),
        ),
        decl(
            "read_screen_text",
            "Fast (~25ms) crisp 1280x720 offline OCR of visible text on screen.",
            json!({ "type": "OBJECT", "properties": {} }),
        ),
        decl(
            "ask_smart_brain",
            "Consult Novcept's precision multimodal visual brain (~1.5s, 1280x720) to accurately analyze screen questions, math, code, or tables.",
            json!({
                "type": "OBJECT",
                "properties": {
                    "question": { "type": "STRING" },
                    "depth": { "type": "STRING" },
                    "include_screen": { "type": "BOOLEAN" }
                },
                "required": ["question"]
            }),
        ),
        decl(
            "animate_screen",
            "Generate and play a live 60 FPS chalkboard InkMotion animation on screen while continuing to talk.",
            json!({
                "type": "OBJECT",
                "properties": {
                    "prompt": { "type": "STRING" },
                    "duration_ms": { "type": "INTEGER" }
                },
                "required": ["prompt"]
            }),
        ),
        decl(
            "annotate_screen",
            "Draw a click-through circle/box/arrow/text highlight on screen, or clear all annotations with kind='clear' ONLY when the user asks.",
            json!({
                "type": "OBJECT",
                "properties": {
                    "kind": { "type": "STRING" },
                    "target": { "type": "STRING" },
                    "text": { "type": "STRING" },
                    "x": { "type": "INTEGER" },
                    "y": { "type": "INTEGER" }
                },
                "required": ["kind"]
            }),
        ),
        decl(
            "remember_fact",
            "Permanently save an important user fact or preference to Novcept Brain.",
            json!({
                "type": "OBJECT",
                "properties": {
                    "fact": { "type": "STRING" }
                },
                "required": ["fact"]
            }),
        ),
        decl(
            "recall_memory",
            "Search Novcept Brain long-term memory.",
            json!({
                "type": "OBJECT",
                "properties": {
                    "query": { "type": "STRING" }
                },
                "required": ["query"]
            }),
        ),
        decl(
            "delegate_deep_task",
            "Delegate ANY clicking, typing, form filling, file/PDF creation, system report, coding, Monkeytype, or multi-step desktop workflow to Novcept's active configured AI provider in the background!",
            json!({
                "type": "OBJECT",
                "properties": {
                    "goal": { "type": "STRING" },
                    "replace_running": { "type": "BOOLEAN" }
                },
                "required": ["goal"]
            }),
        ),
        decl(
            "steer_deep_task",
            "Send a live mid-task addition to the running background task without restarting it.",
            json!({
                "type": "OBJECT",
                "properties": {
                    "instruction": { "type": "STRING" }
                },
                "required": ["instruction"]
            }),
        ),
        decl(
            "stop_deep_task",
            "Immediately cancel any running background task.",
            json!({ "type": "OBJECT", "properties": {} }),
        ),
        decl(
            "stop_live_mode",
            "Cleanly disconnect Novcept Live Mode ONLY when the user explicitly asks to turn off Live Mode.",
            json!({ "type": "OBJECT", "properties": {} }),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_v3_setup_payload_enforces_minimal_speed_and_60min_window() {
        let payload = build_live_setup_payload(
            1920,
            1080,
            VoiceLanguage::AzEn,
            true,
            r"C:\Users\elcan\OneDrive\Desktop",
            "USER FACTS:\n- User Name: Elcan",
        );
        let setup = &payload["setup"];
        assert_eq!(setup["model"], "models/gemini-live-1");
        assert_eq!(setup["generationConfig"]["responseModalities"][0], "AUDIO");
        assert_eq!(
            setup["generationConfig"]["mediaResolution"],
            "MEDIA_RESOLUTION_HIGH"
        );
        assert_eq!(
            setup["realtimeInputConfig"]["turnCoverage"],
            "TURN_INCLUDES_AUDIO_ACTIVITY_AND_ALL_VIDEO"
        );
        // UPPERCASE MINIMAL thinkingLevel = sub-second tool dispatch (zero 17-40s LOW thinking stalls)!
        assert_eq!(
            setup["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "MINIMAL"
        );
        assert!(
            setup["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_none()
        );
        assert_eq!(
            setup["realtimeInputConfig"]["automaticActivityDetection"]["silenceDurationMs"],
            260
        );
        assert_eq!(
            setup["realtimeInputConfig"]["automaticActivityDetection"]["endOfSpeechSensitivity"],
            "END_SENSITIVITY_HIGH"
        );
        assert!(setup["contextWindowCompression"].get("slidingWindow").is_some());
        assert!(setup.get("proactiveAudio").is_none());

        let decls = setup["tools"][0]["functionDeclarations"]
            .as_array()
            .expect("functionDeclarations array");
        assert_eq!(decls.len(), 17);

        let names: Vec<&str> = decls.iter().filter_map(|d| d["name"].as_str()).collect();
        for req in [
            "open_app",
            "switch_tab",
            "open_url",
            "scroll",
            "hotkey",
            "type_into_focused",
            "read_screen_text",
            "ask_smart_brain",
            "animate_screen",
            "annotate_screen",
            "remember_fact",
            "recall_memory",
            "delegate_deep_task",
            "steer_deep_task",
            "stop_deep_task",
            "stop_live_mode",
        ] {
            assert!(names.contains(&req), "missing required tool `{req}`");
        }
        // Ultra-safe Lite fallback MUST exclude hallucination-prone tools!
        assert!(!names.contains(&"run_shell"));
        assert!(!names.contains(&"click_xy"));
        assert!(!names.contains(&"click_element"));
    }
}
