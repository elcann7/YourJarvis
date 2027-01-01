pub mod acp;
pub mod api_pool;
pub mod confirm;
pub mod live;
pub mod orchestrator;
pub mod preexec;
pub mod prompts;
pub mod providers;
pub mod routing;
pub mod steps;
pub mod tools;

pub use acp::{AcpClient, AntigravityAcp, resolve_agy_executable};
pub use api_pool::{ApiQuotaPool, ApiTier};
pub use live::LiveModeController;
pub use orchestrator::{JarvisOrchestrator, LiveDeepTaskResult, set_annotation_hook};
pub use preexec::MidSpeechPreExecSession;
pub use providers::{
    MultiProviderEngine, discover_all_providers, format_provider_status, provider_tier_badge,
    resolve_cli_executable, resolve_provider_cli,
};
pub use tools::{
    AgentPlan, AgentStep, InstalledApp, InstalledAppLaunch, OpenWindowInfo, StreamingStepScanner,
    clipboard_write_text, current_non_self_foreground_hwnd, discover_installed_apps,
    enumerate_open_windows, execute_input_step, find_installed_app, focus_open_window,
    is_current_process_elevated, is_window_elevated, open_app, open_url, parse_agent_plan,
    parse_hotkey, relaunch_as_admin, resolve_click_id, resolve_click_name, restore_focus,
    run_click_visual_targets, run_watch_region, search_installed_apps, switch_to_tab_or_window,
    try_safe_mid_speech_preexec,
};

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VK_BACK, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_F4, VK_LEFT, VK_LWIN, VK_MENU, VK_RETURN,
        VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
    };

    #[test]
    fn parses_raw_actions_plan_with_switch_tab_focused_type_and_browser_url() {
        let raw = r#"{
            "steps": [
                {"action": "switch_tab", "target": "youtube", "fallback_url": "https://www.youtube.com"},
                {"action": "focus_window", "title": "Opera GX"},
                {"action": "open_url", "url": "https://youtube.com", "app": "Opera GX"},
                {"action": "wait", "ms": 300},
                {"action": "click", "name": "Search"},
                {"action": "type_text", "id": "e4", "text": "lo-fi beats", "clear": true, "press_enter": true},
                {"action": "done", "summary": "Opened YouTube in Opera GX."}
            ]
        }"#;

        let plan = parse_agent_plan(raw).expect("valid raw JSON plan");
        assert_eq!(
            plan,
            AgentPlan::Actions {
                thought: String::new(),
                steps: vec![
                    AgentStep::SwitchTab {
                        target: "youtube".into(),
                        fallback_url: Some("https://www.youtube.com".into()),
                    },
                    AgentStep::FocusWindow {
                        title: "Opera GX".into()
                    },
                    AgentStep::OpenUrl {
                        url: "https://youtube.com".into(),
                        app: Some("Opera GX".into()),
                    },
                    AgentStep::Wait { ms: 300 },
                    AgentStep::ClickName {
                        name: "Search".into(),
                        double: false,
                    },
                    AgentStep::TypeText {
                        text: "lo-fi beats".into(),
                        id: Some("e4".into()),
                        name: None,
                        clear: true,
                        press_enter: true
                    },
                    AgentStep::Done {
                        summary: "Opened YouTube in Opera GX.".into()
                    },
                ],
            }
        );
    }

    #[test]
    fn parses_adaptive_screenshot_region_and_locate_click() {
        let raw = r#"{
            "steps": [
                {"action": "screenshot", "resolution": "240p", "region": [100, 200, 600, 400]},
                {"action": "locate_click", "target": "Skip Ad button", "double": false},
                {"action": "list_apps", "query": "paint"},
                {"action": "clipboard_write", "text": "hello world", "paste": true}
            ]
        }"#;

        let plan = parse_agent_plan(raw).expect("valid plan");
        assert_eq!(
            plan,
            AgentPlan::Actions {
                thought: String::new(),
                steps: vec![
                    AgentStep::Screenshot {
                        resolution: Some("240p".into()),
                        region: Some([100, 200, 600, 400]),
                        grid: false,
                    },
                    AgentStep::LocateClick {
                        target: "Skip Ad button".into(),
                        double: false,
                        button: None,
                    },
                    AgentStep::ListApps {
                        query: Some("paint".into())
                    },
                    AgentStep::ClipboardWrite {
                        text: "hello world".into(),
                        paste: true,
                    },
                ],
            }
        );
    }

    #[test]
    fn streaming_step_scanner_emits_steps_incrementally_as_chunks_arrive() {
        let mut scanner = StreamingStepScanner::new();

        assert!(scanner.push_chunk(r#"{"steps":[{"action":"focus_"#).is_empty());
        let first = scanner.push_chunk(r#"window","title":"Opera"},{"action":"open_ur"#);
        assert_eq!(
            first,
            vec![AgentStep::FocusWindow {
                title: "Opera".into()
            }]
        );

        let second = scanner.push_chunk(
            r#"l","url":"https://humanbenchmark.com/tests/aim","app":"Opera"},{"action":"done","summary":"Opened."}]}"#,
        );
        assert_eq!(
            second,
            vec![
                AgentStep::OpenUrl {
                    url: "https://humanbenchmark.com/tests/aim".into(),
                    app: Some("Opera".into()),
                },
                AgentStep::Done {
                    summary: "Opened.".into()
                },
            ]
        );
    }

    #[test]
    fn parses_done_variants() {
        let direct = parse_agent_plan(r#"{"done": "YouTube is open and playing."}"#).unwrap();
        assert_eq!(
            direct,
            AgentPlan::Done {
                summary: "YouTube is open and playing.".into()
            }
        );

        let wrapped = parse_agent_plan(
            r#"```json
            {"thought": "Verified", "steps": [{"action": "done", "summary": "All set!"}]}
            ```"#,
        )
        .unwrap();
        assert_eq!(
            wrapped,
            AgentPlan::Done {
                summary: "All set!".into()
            }
        );

        let bool_done =
            parse_agent_plan(r#"{"done": true, "summary": "Completed task."}"#).unwrap();
        assert_eq!(
            bool_done,
            AgentPlan::Done {
                summary: "Completed task.".into()
            }
        );
    }

    #[test]
    fn rejects_invalid_or_missing_plan_json() {
        assert!(parse_agent_plan("plain text with no json").is_err());
        assert!(parse_agent_plan(r#"{"thought": "no steps"}"#).is_err());
        assert!(parse_agent_plan(r#"{"steps": [{"action": "unknown_op"}]}"#).is_err());
    }

    #[test]
    fn parses_all_standard_hotkeys() {
        assert_eq!(parse_hotkey("ctrl+l").unwrap(), vec![VK_CONTROL.0, b'L' as u16]);
        assert_eq!(parse_hotkey("ctrl+t").unwrap(), vec![VK_CONTROL.0, b'T' as u16]);
        assert_eq!(parse_hotkey("ctrl+w").unwrap(), vec![VK_CONTROL.0, b'W' as u16]);
        assert_eq!(parse_hotkey("ctrl+tab").unwrap(), vec![VK_CONTROL.0, VK_TAB.0]);
        assert_eq!(
            parse_hotkey("ctrl+shift+tab").unwrap(),
            vec![VK_CONTROL.0, VK_SHIFT.0, VK_TAB.0]
        );
        assert_eq!(parse_hotkey("ctrl+c").unwrap(), vec![VK_CONTROL.0, b'C' as u16]);
        assert_eq!(parse_hotkey("ctrl+v").unwrap(), vec![VK_CONTROL.0, b'V' as u16]);
        assert_eq!(parse_hotkey("ctrl+a").unwrap(), vec![VK_CONTROL.0, b'A' as u16]);
        assert_eq!(parse_hotkey("alt+f4").unwrap(), vec![VK_MENU.0, VK_F4.0]);
        assert_eq!(parse_hotkey("alt+tab").unwrap(), vec![VK_MENU.0, VK_TAB.0]);
        assert_eq!(parse_hotkey("enter").unwrap(), vec![VK_RETURN.0]);
        assert_eq!(parse_hotkey("esc").unwrap(), vec![VK_ESCAPE.0]);
        assert_eq!(parse_hotkey("tab").unwrap(), vec![VK_TAB.0]);
        assert_eq!(parse_hotkey("backspace").unwrap(), vec![VK_BACK.0]);
        assert_eq!(parse_hotkey("win").unwrap(), vec![VK_LWIN.0]);
        assert_eq!(parse_hotkey("space").unwrap(), vec![VK_SPACE.0]);
        assert_eq!(parse_hotkey("up").unwrap(), vec![VK_UP.0]);
        assert_eq!(parse_hotkey("down").unwrap(), vec![VK_DOWN.0]);
        assert_eq!(parse_hotkey("left").unwrap(), vec![VK_LEFT.0]);
        assert_eq!(parse_hotkey("right").unwrap(), vec![VK_RIGHT.0]);
    }

    #[test]
    fn rejects_invalid_hotkeys() {
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("   ").is_err());
        assert!(parse_hotkey("ctrl+nonexistentkey").is_err());
    }

    #[test]
    fn resolves_click_by_id_and_by_name_cleanly() {
        use jarvis_uia::{UiElement, UiRect, UiSnapshot};

        let snap = UiSnapshot {
            hwnd: 42,
            window_title: "YouTube - Opera".into(),
            process_name: "opera.exe".into(),
            elements: vec![UiElement {
                id: "e7".into(),
                name: "Search".into(),
                role: "Edit".into(),
                automation_id: "searchBox".into(),
                rect: UiRect {
                    left: 100,
                    top: 50,
                    right: 300,
                    bottom: 90,
                },
                is_enabled: true,
                is_password: false,
                has_focus: false,
            }],
            tabs: vec![],
            password_rects: vec![],
            capture_ms: 8,
        };

        assert_eq!(
            resolve_click_id(Some(&snap), "e7").unwrap(),
            (200, 70, "Edit \"Search\"".into())
        );
        assert_eq!(
            resolve_click_name(Some(&snap), "search").unwrap(),
            (200, 70, "Edit \"Search\"".into())
        );
        assert!(resolve_click_id(Some(&snap), "e99").is_err());
    }

    #[test]
    fn discover_all_providers_returns_all_12_providers_with_models() {
        use jarvis_core::{JarvisConfig, ProviderKind};

        let cfg = JarvisConfig {
            gemini_api_key: "test-gemini-key".into(),
            openai_api_key: "test-openai-key".into(),
            anthropic_api_key: "test-anthropic-key".into(),
            openrouter_api_key: "test-openrouter-key".into(),
            ollama_base_url: "http://127.0.0.1:11434".into(),
            ..Default::default()
        };

        let discovered = discover_all_providers(&cfg);
        assert_eq!(discovered.len(), 12);

        for info in &discovered {
            assert_eq!(info.id, info.kind.id());
            assert!(!info.models.is_empty(), "expected models for {}", info.id);
        }

        let agy = discovered
            .iter()
            .find(|p| p.kind == ProviderKind::Antigravity)
            .unwrap();
        assert_eq!(agy.default_model, "gemini-helium");
    }

    #[test]
    fn acp_support_and_provider_badges_cover_all_backends() {
        use jarvis_core::ProviderKind;

        assert!(AcpClient::supports_acp(ProviderKind::Antigravity));
        assert!(AcpClient::supports_acp(ProviderKind::OpenCode));
        assert!(AcpClient::supports_acp(ProviderKind::Cursor));
        assert!(!AcpClient::supports_acp(ProviderKind::Codex));
        assert!(!AcpClient::supports_acp(ProviderKind::Claude));

        for kind in ProviderKind::ALL {
            let badge = provider_tier_badge(kind);
            assert!(!badge.is_empty() && badge.len() <= 4);
        }
    }

    #[test]
    fn api_response_extractors_and_ollama_urls_work_cleanly() {
        use crate::providers::{
            extract_anthropic_text, extract_gemini_text, extract_openai_chat_text,
            ollama_chat_completions_url,
        };
        use jarvis_core::ProviderKind;
        use serde_json::json;

        assert_eq!(
            ollama_chat_completions_url("http://127.0.0.1:11434"),
            "http://127.0.0.1:11434/v1/chat/completions"
        );

        let gemini_resp = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "text": "internal chain of thought" },
                        { "text": "{\"done\":\"ok\"}" }
                    ]
                }
            }]
        });
        assert_eq!(extract_gemini_text(&gemini_resp).unwrap(), r#"{"done":"ok"}"#);

        let openai_resp = json!({
            "choices": [{
                "message": { "content": "{\"done\":\"openai\"}" }
            }]
        });
        assert_eq!(
            extract_openai_chat_text(&openai_resp, ProviderKind::OpenAiByok).unwrap(),
            r#"{"done":"openai"}"#
        );

        let anthropic_resp = json!({
            "content": [
                { "type": "thinking", "thinking": "..." },
                { "type": "text", "text": "{\"done\":\"claude\"}" }
            ]
        });
        assert_eq!(
            extract_anthropic_text(&anthropic_resp).unwrap(),
            r#"{"done":"claude"}"#
        );
    }

    #[test]
    fn cli_finder_detects_exe_and_cmd_shims() {
        use crate::providers::find_cli_in_dirs;

        let dir = std::env::temp_dir().join(format!(
            "yourjarvis-cli-probe-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let fake_cmd = dir.join("codex.cmd");
        std::fs::write(&fake_cmd, "@echo off\r\n").unwrap();
        let fake_exe = dir.join("claude.exe");
        std::fs::write(&fake_exe, b"MZ").unwrap();

        assert_eq!(find_cli_in_dirs(&[dir.clone()], &["codex"]), Some(fake_cmd));
        assert_eq!(find_cli_in_dirs(&[dir.clone()], &["claude"]), Some(fake_exe));
        assert_eq!(find_cli_in_dirs(&[dir.clone()], &["nonexistent-tool"]), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn orchestrator_refresh_providers_and_reload_config_update_state() {
        use jarvis_core::{
            IslandSnapshot, JarvisConfig, ProviderKind, ReflexMatcher, SharedIslandState,
        };
        use jarvis_decisions::SystemOneEngine;
        use parking_lot::Mutex;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let init_cfg = JarvisConfig::default();
        let state = SharedIslandState::new(IslandSnapshot::default());
        let orch = JarvisOrchestrator::new(
            state.clone(),
            SystemOneEngine::from_config(&init_cfg),
            ReflexMatcher::from_embedded(),
            Arc::new(Mutex::new(init_cfg)),
            None,
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicBool::new(false)),
        );

        orch.refresh_providers().await;
        let snap1 = state.read();
        assert_eq!(snap1.providers.len(), 12);
        assert_eq!(snap1.provider, ProviderKind::Antigravity);

        let new_cfg = JarvisConfig {
            provider: ProviderKind::OpenAiByok,
            openai_api_key: "sk-test-123".into(),
            ..Default::default()
        };
        orch.reload_config(&new_cfg).await;
        let snap2 = state.read();
        assert_eq!(snap2.provider, ProviderKind::OpenAiByok);
        assert_eq!(snap2.provider_status, "OpenAI API · Ready");
    }

    #[test]
    fn universal_windows_app_discovery_finds_store_apps_like_paint_without_hardcoding() {
        let apps = discover_installed_apps();
        assert!(!apps.is_empty(), "expected installed Windows apps");
        // Verify Paint or Calculator is dynamically discovered via shell:AppsFolder!
        let found_paint = find_installed_app("Paint");
        let found_calc = find_installed_app("Calculator");
        assert!(
            found_paint.is_some() || found_calc.is_some(),
            "expected dynamic Get-StartApps catalog to find Paint or Calculator"
        );
        // Verify unknown apps fail cleanly instead of triggering Windows modal error dialogs.
        assert!(open_app("definitely_nonexistent_app_xyz_99999").is_err());

        let wins = enumerate_open_windows();
        assert!(wins.iter().all(|w| !w.title.is_empty()));
    }
}
