use anyhow::{Context, Result};
use base64::Engine as _;
use jarvis_core::{
    ActionMode, AmbientWatchMode, IslandCommand, JarvisConfig, LiveEngine, ModelEffort,
    ProviderKind, SharedIslandState, VoiceBackend, VoiceLanguage, VoiceMode, discover_env_or_cfg,
    discover_gemini_credentials, discover_typesafe_key,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::run_return::EventLoopExtRunReturn;
#[cfg(target_os = "windows")]
use tao::platform::windows::EventLoopBuilderExtWindows;
use tao::window::{Icon, Theme, Window, WindowBuilder};
#[cfg(target_os = "windows")]
use wry::{MemoryUsageLevel, Theme as WebViewTheme, WebViewBuilderExtWindows, WebViewExtWindows};
use wry::{WebContext, WebView, WebViewBuilder};

const STUDIO_HTML: &str = include_str!("ui.html");
const NOVCEPT_LOGO_PNG: &[u8] = include_bytes!("../assets/novcept-logo.png");
const MASCOT_IDLE_PNG: &[u8] = include_bytes!("../assets/mascot_idle.png");
const MASCOT_LISTENING_PNG: &[u8] = include_bytes!("../assets/mascot_listening.png");
const MASCOT_THINKING_PNG: &[u8] = include_bytes!("../assets/mascot_thinking.png");
const MASCOT_WORKING_PNG: &[u8] = include_bytes!("../assets/mascot_working.png");
const MASCOT_CONFIRM_PNG: &[u8] = include_bytes!("../assets/mascot_confirm.png");
const MASCOT_MUTED_PNG: &[u8] = include_bytes!("../assets/mascot_muted.png");
const SYNC_INTERVAL: Duration = Duration::from_millis(220);
const BG_COLOR: (u8, u8, u8, u8) = (12, 14, 18, 255);

fn load_novcept_window_icon() -> Option<Icon> {
    let img = image::load_from_memory(NOVCEPT_LOGO_PNG).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).ok()
}

fn png_data_uri(bytes: &[u8]) -> String {
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

fn build_studio_html() -> String {
    STUDIO_HTML
        .replace("__NOVCEPT_LOGO_URI__", &png_data_uri(NOVCEPT_LOGO_PNG))
        .replace("__MASCOT_IDLE_URI__", &png_data_uri(MASCOT_IDLE_PNG))
        .replace(
            "__MASCOT_LISTENING_URI__",
            &png_data_uri(MASCOT_LISTENING_PNG),
        )
        .replace(
            "__MASCOT_THINKING_URI__",
            &png_data_uri(MASCOT_THINKING_PNG),
        )
        .replace("__MASCOT_WORKING_URI__", &png_data_uri(MASCOT_WORKING_PNG))
        .replace("__MASCOT_CONFIRM_URI__", &png_data_uri(MASCOT_CONFIRM_PNG))
        .replace("__MASCOT_MUTED_URI__", &png_data_uri(MASCOT_MUTED_PNG))
}

/// Internal user events delivered to the Studio `tao` event loop.
#[derive(Debug)]
pub enum StudioSignal {
    Show,
    Hide,
    Quit,
    Ipc(String),
}

/// Thread-safe handle to control the Novcept Studio window from the Notch, tray, or app runtime.
#[derive(Clone, Debug)]
pub struct StudioHandle {
    proxy: EventLoopProxy<StudioSignal>,
}

impl StudioHandle {
    /// Brings the Studio window to the front (unhiding / unminimizing it if needed).
    pub fn show(&self) {
        let _ = self.proxy.send_event(StudioSignal::Show);
    }

    /// Hides the Studio window to the background without terminating the application.
    pub fn hide(&self) {
        let _ = self.proxy.send_event(StudioSignal::Hide);
    }

    /// Gracefully exits the Studio event loop.
    pub fn quit(&self) {
        let _ = self.proxy.send_event(StudioSignal::Quit);
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StudioIpcMessage {
    Ready,
    SubmitText {
        text: String,
        #[serde(default)]
        minimize: bool,
    },
    ToggleVoice,
    ToggleLiveMode,
    ToggleLiveMicMute,
    StopTask,
    NewSession,
    SetProvider {
        #[serde(deserialize_with = "deserialize_provider_kind")]
        provider: ProviderKind,
    },
    SetCustomModel {
        model: String,
    },
    RefreshProviders,
    SetActionMode {
        mode: ActionMode,
    },
    SetModelEffort {
        effort: ModelEffort,
    },
    SetVoiceLanguage {
        language: VoiceLanguage,
    },
    SetVoiceBackend {
        backend: VoiceBackend,
    },
    SetPrivacyShield {
        enabled: bool,
    },
    SetUserYield {
        enabled: bool,
    },
    SetFloatingNotch {
        floating: bool,
    },
    SetMaxTurns {
        max_turns: u32,
    },
    SetMaxReflexCalls {
        max_calls: u32,
    },
    SetAmbientWatch {
        enabled: bool,
    },
    SetAmbientMode {
        mode: AmbientWatchMode,
    },
    ClearAnnotations,
    RestartAsAdmin,
    SetContinuousVoice {
        enabled: bool,
    },
    SetVoiceMode {
        mode: VoiceMode,
    },
    SetLiveEngine {
        #[serde(deserialize_with = "deserialize_live_engine")]
        engine: LiveEngine,
    },
    SetFastVoiceSteering {
        enabled: bool,
    },
    SetVirtualCursor {
        enabled: bool,
    },
    ApprovePending,
    CancelPending,
    SetToggleHotkey {
        hotkey: String,
    },
    DeleteSavedSession {
        id: String,
    },
    ClearAllHistory,
    LoadSavedSession {
        id: String,
    },
    AddBrainFact {
        fact: String,
    },
    DeleteBrainFact {
        fact: String,
    },
    DeletePlaybookLesson {
        app: String,
        lesson: String,
    },
    DeleteDirective {
        rule: String,
    },
    ClearBrainEpisodes,
    SetKnowledgeVaultPath {
        path: String,
    },
    SaveGeminiKey {
        key: String,
    },
    SetGeminiApiKeys {
        keys: Vec<String>,
    },
    SetHybridFastApi {
        enabled: bool,
    },
    SaveTypesafeKey {
        key: String,
    },
    SaveOpenAiKey {
        key: String,
    },
    SaveAnthropicKey {
        key: String,
    },
    SaveOpenRouterKey {
        key: String,
    },
    SaveOllamaUrl {
        url: String,
    },
    SaveApiProviderAndUse {
        #[serde(deserialize_with = "deserialize_provider_kind")]
        provider: ProviderKind,
        value: String,
        #[serde(default)]
        activate: bool,
    },
    HideStudio,
}

/// Sanitized configuration view pushed to the Studio WebView (never exposes plaintext API keys).
#[derive(Debug, Serialize)]
struct StudioConfigPayload {
    provider: &'static str,
    custom_model: String,
    effective_model: String,
    action_mode: ActionMode,
    voice_backend: VoiceBackend,
    live_engine: LiveEngine,
    voice_language: VoiceLanguage,
    model_effort: ModelEffort,
    hybrid_fast_api: bool,
    privacy_shield: bool,
    user_yield: bool,
    floating_notch: bool,
    toggle_hotkey: String,
    max_turns: u32,
    max_reflex_calls: u32,
    ambient_watch: bool,
    ambient_mode: AmbientWatchMode,
    continuous_voice: bool,
    voice_mode: VoiceMode,
    fast_voice_steering: bool,
    virtual_cursor: bool,
    knowledge_vault_path: String,
    ollama_base_url: String,
    has_gemini_key: bool,
    gemini_key_saved: bool,
    gemini_key_source: &'static str,
    gemini_api_keys: Vec<String>,
    gemini_key_pool_count: usize,
    has_typesafe_key: bool,
    typesafe_key_saved: bool,
    typesafe_key_source: &'static str,
    has_openai_key: bool,
    openai_key_saved: bool,
    openai_key_source: &'static str,
    has_anthropic_key: bool,
    anthropic_key_saved: bool,
    anthropic_key_source: &'static str,
    has_openrouter_key: bool,
    openrouter_key_saved: bool,
    openrouter_key_source: &'static str,
}

impl StudioConfigPayload {
    fn from_config(cfg: &JarvisConfig) -> Self {
        let (gemini_keys, _) = discover_gemini_credentials(cfg);
        let gemini_key_saved =
            !cfg.gemini_api_key.trim().is_empty() || !cfg.gemini_api_keys.is_empty();
        let has_gemini_key = !gemini_keys.is_empty();
        let gemini_key_pool_count = gemini_keys.len();
        let gemini_env_present = ["GEMINI_API_KEY", "GOOGLE_API_KEY"]
            .iter()
            .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()));
        let gemini_key_source = if gemini_key_saved {
            "Saved in Novcept"
        } else if gemini_env_present {
            "Environment variable"
        } else if has_gemini_key {
            "Auto-detected (SesYaz)"
        } else {
            "Not configured"
        };

        let typesafe_key_saved = !cfg.typesafe_api_key.trim().is_empty();
        let has_typesafe_key = discover_typesafe_key(cfg).is_some();
        let typesafe_key_source = if typesafe_key_saved {
            "Saved in Novcept"
        } else if has_typesafe_key {
            "Environment variable"
        } else {
            "Optional"
        };

        let openai_key_saved = !cfg.openai_api_key.trim().is_empty();
        let has_openai_key =
            discover_env_or_cfg(&cfg.openai_api_key, &["OPENAI_API_KEY"]).is_some();
        let openai_key_source = if openai_key_saved {
            "Saved in Novcept"
        } else if has_openai_key {
            "Environment variable"
        } else {
            "Not configured"
        };

        let anthropic_key_saved = !cfg.anthropic_api_key.trim().is_empty();
        let has_anthropic_key =
            discover_env_or_cfg(&cfg.anthropic_api_key, &["ANTHROPIC_API_KEY"]).is_some();
        let anthropic_key_source = if anthropic_key_saved {
            "Saved in Novcept"
        } else if has_anthropic_key {
            "Environment variable"
        } else {
            "Not configured"
        };

        let openrouter_key_saved = !cfg.openrouter_api_key.trim().is_empty();
        let has_openrouter_key =
            discover_env_or_cfg(&cfg.openrouter_api_key, &["OPENROUTER_API_KEY"]).is_some();
        let openrouter_key_source = if openrouter_key_saved {
            "Saved in Novcept"
        } else if has_openrouter_key {
            "Environment variable"
        } else {
            "Not configured"
        };

        Self {
            provider: cfg.provider.id(),
            custom_model: cfg.custom_model.clone(),
            effective_model: cfg.effective_model(),
            action_mode: cfg.action_mode,
            voice_backend: cfg.voice_backend,
            live_engine: cfg.live_engine,
            voice_language: cfg.voice_language,
            model_effort: cfg.model_effort,
            hybrid_fast_api: cfg.hybrid_fast_api,
            privacy_shield: cfg.privacy_shield,
            user_yield: cfg.user_yield,
            floating_notch: cfg.floating_notch,
            toggle_hotkey: cfg.toggle_hotkey.clone(),
            max_turns: cfg.max_turns,
            max_reflex_calls: cfg.max_reflex_calls,
            ambient_watch: cfg.ambient_watch,
            ambient_mode: cfg.ambient_mode,
            continuous_voice: cfg.continuous_voice,
            voice_mode: cfg.voice_mode,
            fast_voice_steering: cfg.fast_voice_steering,
            virtual_cursor: cfg.virtual_cursor,
            knowledge_vault_path: cfg.knowledge_vault_path.clone(),
            ollama_base_url: cfg.ollama_base_url.clone(),
            has_gemini_key,
            gemini_key_saved,
            gemini_key_source,
            gemini_api_keys: cfg.gemini_api_keys.clone(),
            gemini_key_pool_count,
            has_typesafe_key,
            typesafe_key_saved,
            typesafe_key_source,
            has_openai_key,
            openai_key_saved,
            openai_key_source,
            has_anthropic_key,
            anthropic_key_saved,
            anthropic_key_source,
            has_openrouter_key,
            openrouter_key_saved,
            openrouter_key_source,
        }
    }
}

/// Runs the native `tao` + `wry` Novcept Studio Companion event loop.
///
/// Closing the window hides Studio to the background so the MacBook Notch remains active.
/// While hidden or minimized, zero periodic sync work is performed and focus is never stolen.
pub fn run_studio_event_loop(
    state: SharedIslandState,
    cfg: Arc<Mutex<JarvisConfig>>,
    cmd_tx: mpsc::Sender<IslandCommand>,
    on_ready: impl FnOnce(StudioHandle),
) -> Result<()> {
    let mut builder = EventLoopBuilder::<StudioSignal>::with_user_event();
    #[cfg(target_os = "windows")]
    builder.with_any_thread(true);
    let mut event_loop = builder.build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("Novcept Studio")
        .with_window_icon(load_novcept_window_icon())
        .with_inner_size(LogicalSize::new(1120.0, 740.0))
        .with_min_inner_size(LogicalSize::new(800.0, 540.0))
        .with_theme(Some(Theme::Dark))
        .with_visible(true)
        .build(&event_loop)
        .context("failed to build Novcept Studio window")?;

    let webview_folder = if state.read().is_admin {
        "webview2-admin"
    } else {
        "webview2"
    };
    let webview_data_dir = JarvisConfig::data_dir().join(webview_folder);
    let _ = std::fs::create_dir_all(&webview_data_dir);
    let mut web_context = WebContext::new(Some(webview_data_dir));

    let ipc_proxy = proxy.clone();
    let rendered_html = build_studio_html();
    let webview_builder = WebViewBuilder::with_web_context(&mut web_context)
        .with_html(rendered_html)
        .with_background_color(BG_COLOR)
        .with_clipboard(true)
        .with_hotkeys_zoom(false)
        .with_devtools(cfg!(debug_assertions))
        .with_navigation_handler(|url| url == "about:blank" || url.starts_with("data:"))
        .with_ipc_handler(move |req| {
            let body = req.body().clone();
            let _ = ipc_proxy.send_event(StudioSignal::Ipc(body));
        });
    #[cfg(target_os = "windows")]
    let webview_builder = webview_builder
        .with_theme(WebViewTheme::Dark)
        .with_browser_accelerator_keys(false);

    let webview = webview_builder
        .build(&window)
        .context("failed to initialize Novcept Studio WebView")?;

    on_ready(StudioHandle {
        proxy: proxy.clone(),
    });

    let mut is_visible = true;
    let mut webview_ready = false;
    let mut last_pushed_pair: Option<(String, String)> = None;

    event_loop.run_return(move |event, _, control_flow| {
        let should_poll = is_visible && !window.is_minimized();
        *control_flow = if should_poll {
            ControlFlow::WaitUntil(Instant::now() + SYNC_INTERVAL)
        } else {
            ControlFlow::Wait
        };

        match event {
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                if is_visible && webview_ready && !window.is_minimized() {
                    push_sync(&webview, &state, &cfg, &mut last_pushed_pair, false);
                }
            }
            Event::UserEvent(signal) => match signal {
                StudioSignal::Show => {
                    is_visible = true;
                    #[cfg(target_os = "windows")]
                    let _ = webview.set_memory_usage_level(MemoryUsageLevel::Normal);
                    let _ = webview.set_visible(true);
                    window.set_minimized(false);
                    window.set_visible(true);
                    window.set_focus();
                    if webview_ready {
                        push_sync(&webview, &state, &cfg, &mut last_pushed_pair, true);
                    }
                    *control_flow = ControlFlow::WaitUntil(Instant::now() + SYNC_INTERVAL);
                }
                StudioSignal::Hide => {
                    is_visible = false;
                    let _ = webview.set_visible(false);
                    #[cfg(target_os = "windows")]
                    let _ = webview.set_memory_usage_level(MemoryUsageLevel::Low);
                    window.set_visible(false);
                    *control_flow = ControlFlow::Wait;
                }
                StudioSignal::Quit => {
                    *control_flow = ControlFlow::Exit;
                }
                StudioSignal::Ipc(raw) => {
                    let did_mutate = handle_ipc(
                        &raw,
                        &window,
                        &webview,
                        &state,
                        &cfg,
                        &cmd_tx,
                        &mut is_visible,
                        &mut webview_ready,
                    );
                    if is_visible && webview_ready && did_mutate && !window.is_minimized() {
                        push_sync(&webview, &state, &cfg, &mut last_pushed_pair, true);
                    }
                    *control_flow = if is_visible && !window.is_minimized() {
                        ControlFlow::WaitUntil(Instant::now() + SYNC_INTERVAL)
                    } else {
                        ControlFlow::Wait
                    };
                }
            },
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // Hide instead of quitting so the MacBook Notch stays alive in the background.
                is_visible = false;
                let _ = webview.set_visible(false);
                #[cfg(target_os = "windows")]
                let _ = webview.set_memory_usage_level(MemoryUsageLevel::Low);
                window.set_visible(false);
                *control_flow = ControlFlow::Wait;
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } => {
                if is_visible && webview_ready && !window.is_minimized() {
                    push_sync(&webview, &state, &cfg, &mut last_pushed_pair, false);
                }
            }
            _ => {}
        }
    });

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_ipc(
    raw: &str,
    window: &Window,
    webview: &WebView,
    state: &SharedIslandState,
    cfg: &Arc<Mutex<JarvisConfig>>,
    cmd_tx: &mpsc::Sender<IslandCommand>,
    is_visible: &mut bool,
    webview_ready: &mut bool,
) -> bool {
    let msg: StudioIpcMessage = match serde_json::from_str(raw) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("Ignoring malformed Studio IPC message: {e}");
            return false;
        }
    };

    match msg {
        StudioIpcMessage::Ready => {
            *webview_ready = true;
            if state.read().providers.is_empty() {
                let _ = cmd_tx.send(IslandCommand::RefreshProviders);
            }
            true
        }
        StudioIpcMessage::SubmitText { text, minimize } => {
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                return false;
            }
            let target_hwnd = state.read().target_hwnd;
            if minimize {
                window.set_minimized(true);
            }
            let _ = cmd_tx.send(IslandCommand::SubmitText {
                text: trimmed,
                target_hwnd,
            });
            true
        }
        StudioIpcMessage::ToggleVoice => {
            let _ = cmd_tx.send(IslandCommand::ToggleVoice);
            true
        }
        StudioIpcMessage::ToggleLiveMode => {
            let _ = cmd_tx.send(IslandCommand::ToggleLiveMode);
            true
        }
        StudioIpcMessage::ToggleLiveMicMute => {
            let _ = cmd_tx.send(IslandCommand::ToggleLiveMicMute);
            true
        }
        StudioIpcMessage::StopTask => {
            let _ = cmd_tx.send(IslandCommand::StopTask);
            true
        }
        StudioIpcMessage::NewSession => {
            let _ = cmd_tx.send(IslandCommand::NewSession);
            true
        }
        StudioIpcMessage::SetProvider { provider } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                if c.provider != provider {
                    c.provider = provider;
                    c.custom_model.clear();
                }
            });
            true
        }
        StudioIpcMessage::SetCustomModel { model } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.custom_model = model.trim().to_string();
            });
            true
        }
        StudioIpcMessage::RefreshProviders => {
            let _ = cmd_tx.send(IslandCommand::RefreshProviders);
            true
        }
        StudioIpcMessage::SetActionMode { mode } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.action_mode = mode);
            true
        }
        StudioIpcMessage::SetModelEffort { effort } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.model_effort = effort);
            true
        }
        StudioIpcMessage::SetVoiceLanguage { language } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.voice_language = language);
            true
        }
        StudioIpcMessage::SetVoiceBackend { backend } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.voice_backend = backend);
            true
        }
        StudioIpcMessage::SetPrivacyShield { enabled } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.privacy_shield = enabled);
            true
        }
        StudioIpcMessage::SetUserYield { enabled } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.user_yield = enabled);
            true
        }
        StudioIpcMessage::SetFloatingNotch { floating } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.floating_notch = floating);
            true
        }
        StudioIpcMessage::SetMaxTurns { max_turns } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.max_turns = if max_turns == 0 {
                    0
                } else {
                    max_turns.clamp(4, 200)
                };
            });
            true
        }
        StudioIpcMessage::SetMaxReflexCalls { max_calls } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.max_reflex_calls = if max_calls == 0 {
                    0
                } else {
                    max_calls.clamp(10, 500)
                };
            });
            true
        }
        StudioIpcMessage::SetAmbientWatch { enabled } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.ambient_watch = enabled;
            });
            true
        }
        StudioIpcMessage::SetAmbientMode { mode } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.ambient_mode = mode;
            });
            true
        }
        StudioIpcMessage::ClearAnnotations => {
            let _ = cmd_tx.send(IslandCommand::ClearAnnotations);
            true
        }
        StudioIpcMessage::RestartAsAdmin => {
            let _ = cmd_tx.send(IslandCommand::RestartAsAdmin);
            true
        }
        StudioIpcMessage::SetContinuousVoice { enabled } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.continuous_voice = enabled;
                c.voice_mode = if enabled {
                    VoiceMode::Continuous
                } else {
                    VoiceMode::Toggle
                };
            });
            true
        }
        StudioIpcMessage::SetVoiceMode { mode } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.voice_mode = mode;
                c.continuous_voice = mode == VoiceMode::Continuous;
            });
            true
        }
        StudioIpcMessage::SetLiveEngine { engine } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.live_engine = engine;
            });
            true
        }
        StudioIpcMessage::SetFastVoiceSteering { enabled } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.fast_voice_steering = enabled);
            true
        }
        StudioIpcMessage::SetVirtualCursor { enabled } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.virtual_cursor = enabled);
            true
        }
        StudioIpcMessage::ApprovePending => {
            let _ = cmd_tx.send(IslandCommand::ApprovePending);
            true
        }
        StudioIpcMessage::CancelPending => {
            let _ = cmd_tx.send(IslandCommand::CancelPending);
            true
        }
        StudioIpcMessage::SetToggleHotkey { hotkey } => {
            let trimmed = hotkey.trim().to_string();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("alt+space") {
                return false;
            }
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| c.toggle_hotkey = trimmed);
            true
        }
        StudioIpcMessage::DeleteSavedSession { id } => {
            let _ = cmd_tx.send(IslandCommand::DeleteSavedSession(id));
            true
        }
        StudioIpcMessage::ClearAllHistory => {
            let _ = cmd_tx.send(IslandCommand::ClearAllHistory);
            true
        }
        StudioIpcMessage::LoadSavedSession { id } => {
            let _ = cmd_tx.send(IslandCommand::LoadSavedSession(id));
            true
        }
        StudioIpcMessage::AddBrainFact { fact } => {
            let t = fact.trim().to_string();
            if !t.is_empty() {
                let _ = cmd_tx.send(IslandCommand::AddBrainFact(t));
            }
            true
        }
        StudioIpcMessage::DeleteBrainFact { fact } => {
            let _ = cmd_tx.send(IslandCommand::DeleteBrainFact(fact));
            true
        }
        StudioIpcMessage::DeletePlaybookLesson { app, lesson } => {
            let _ = cmd_tx.send(IslandCommand::DeletePlaybookLesson { app, lesson });
            true
        }
        StudioIpcMessage::DeleteDirective { rule } => {
            let _ = cmd_tx.send(IslandCommand::DeleteDirective(rule));
            true
        }
        StudioIpcMessage::ClearBrainEpisodes => {
            let _ = cmd_tx.send(IslandCommand::ClearBrainEpisodes);
            true
        }
        StudioIpcMessage::SetKnowledgeVaultPath { path } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.knowledge_vault_path = path.trim().to_string();
            });
            true
        }
        StudioIpcMessage::SaveGeminiKey { key } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.gemini_api_key = key.trim().to_string();
            });
            let _ = cmd_tx.send(IslandCommand::RefreshProviders);
            true
        }
        StudioIpcMessage::SetGeminiApiKeys { keys } => {
            let normalized = normalize_gemini_api_keys(keys);
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.gemini_api_keys = normalized;
            });
            let _ = cmd_tx.send(IslandCommand::RefreshProviders);
            true
        }
        StudioIpcMessage::SetHybridFastApi { enabled } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.hybrid_fast_api = enabled;
            });
            true
        }
        StudioIpcMessage::SaveTypesafeKey { key } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.typesafe_api_key = key.trim().to_string();
            });
            true
        }
        StudioIpcMessage::SaveOpenAiKey { key } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.openai_api_key = key.trim().to_string();
            });
            let _ = cmd_tx.send(IslandCommand::RefreshProviders);
            true
        }
        StudioIpcMessage::SaveAnthropicKey { key } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.anthropic_api_key = key.trim().to_string();
            });
            let _ = cmd_tx.send(IslandCommand::RefreshProviders);
            true
        }
        StudioIpcMessage::SaveOpenRouterKey { key } => {
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.openrouter_api_key = key.trim().to_string();
            });
            let _ = cmd_tx.send(IslandCommand::RefreshProviders);
            true
        }
        StudioIpcMessage::SaveOllamaUrl { url } => {
            let normalized = normalize_ollama_url(&url);
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                c.ollama_base_url = normalized;
            });
            let _ = cmd_tx.send(IslandCommand::RefreshProviders);
            true
        }
        StudioIpcMessage::SaveApiProviderAndUse {
            provider,
            value,
            activate,
        } => {
            let trimmed = value.trim().to_string();
            mutate_and_dispatch_config(cfg, state, cmd_tx, |c| {
                match provider {
                    ProviderKind::GeminiByok if !trimmed.is_empty() => {
                        c.gemini_api_key = trimmed;
                    }
                    ProviderKind::OpenAiByok if !trimmed.is_empty() => {
                        c.openai_api_key = trimmed;
                    }
                    ProviderKind::AnthropicByok if !trimmed.is_empty() => {
                        c.anthropic_api_key = trimmed;
                    }
                    ProviderKind::OpenRouterByok if !trimmed.is_empty() => {
                        c.openrouter_api_key = trimmed;
                    }
                    ProviderKind::OllamaLocal => {
                        c.ollama_base_url = normalize_ollama_url(&trimmed);
                    }
                    _ => {}
                }
                if activate && c.provider != provider {
                    c.provider = provider;
                    c.custom_model.clear();
                } else if activate {
                    c.provider = provider;
                }
            });
            let _ = cmd_tx.send(IslandCommand::RefreshProviders);
            true
        }
        StudioIpcMessage::HideStudio => {
            *is_visible = false;
            let _ = webview.set_visible(false);
            #[cfg(target_os = "windows")]
            let _ = webview.set_memory_usage_level(MemoryUsageLevel::Low);
            window.set_visible(false);
            false
        }
    }
}

fn deserialize_provider_kind<'de, D>(
    deserializer: D,
) -> std::result::Result<ProviderKind, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    parse_provider_kind(&raw)
        .ok_or_else(|| serde::de::Error::custom(format!("unknown provider: {raw}")))
}

fn parse_provider_kind(raw: &str) -> Option<ProviderKind> {
    let trimmed = raw.trim();
    if let Some(found) = ProviderKind::ALL.into_iter().find(|k| k.id() == trimmed) {
        return Some(found);
    }
    serde_json::from_value(serde_json::Value::String(trimmed.to_string())).ok()
}

fn deserialize_live_engine<'de, D>(deserializer: D) -> std::result::Result<LiveEngine, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    parse_live_engine(&raw)
        .ok_or_else(|| serde::de::Error::custom(format!("unknown live engine: {raw}")))
}

fn parse_live_engine(raw: &str) -> Option<LiveEngine> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "live-1-lite" | "live1-lite" | "live_1_lite" | "live1" => Some(LiveEngine::Live1Lite),
        "duplex-1" | "duplex1" | "duplex_1" | "duplex" => Some(LiveEngine::Duplex1),
        _ => None,
    }
}

fn normalize_ollama_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "http://127.0.0.1:11434".to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_gemini_api_keys(raw_keys: Vec<String>) -> Vec<String> {
    let mut normalized = Vec::new();
    for entry in raw_keys {
        for part in entry.split([',', '\n', '\r']) {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !normalized.iter().any(|existing| existing == trimmed) {
                normalized.push(trimmed.to_string());
            }
        }
    }
    normalized
}

fn mutate_and_dispatch_config(
    cfg: &Arc<Mutex<JarvisConfig>>,
    state: &SharedIslandState,
    cmd_tx: &mpsc::Sender<IslandCommand>,
    mutate: impl FnOnce(&mut JarvisConfig),
) {
    let updated = {
        let mut guard = cfg.lock();
        mutate(&mut guard);
        guard.clone()
    };
    if let Err(e) = updated.save() {
        tracing::warn!("Failed to persist JarvisConfig from Studio: {e:#}");
    }
    state.update(|s| {
        s.provider = updated.provider;
        s.action_mode = updated.action_mode;
        s.voice_language = updated.voice_language;
        s.privacy_shield = updated.privacy_shield;
        s.user_yield = updated.user_yield;
        s.floating_notch = updated.floating_notch;
    });
    let _ = cmd_tx.send(IslandCommand::UpdateConfig(updated));
}

fn push_sync(
    webview: &WebView,
    state: &SharedIslandState,
    cfg: &Arc<Mutex<JarvisConfig>>,
    last_pushed_pair: &mut Option<(String, String)>,
    force: bool,
) {
    let snap = state.read();
    let cfg_payload = {
        let guard = cfg.lock();
        StudioConfigPayload::from_config(&guard)
    };

    let Ok(state_json) = serde_json::to_string(&snap) else {
        return;
    };
    let Ok(cfg_json) = serde_json::to_string(&cfg_payload) else {
        return;
    };

    if !force
        && let Some((prev_state, prev_cfg)) = last_pushed_pair.as_ref()
        && *prev_state == state_json
        && *prev_cfg == cfg_json
    {
        return;
    }

    let state_lit = js_string_literal(&state_json);
    let cfg_lit = js_string_literal(&cfg_json);
    let script = format!("window.__jarvisSync && window.__jarvisSync({state_lit}, {cfg_lit});");
    if let Err(e) = webview.evaluate_script(&script) {
        tracing::debug!("Studio evaluate_script skipped: {e}");
        return;
    }
    *last_pushed_pair = Some((state_json, cfg_json));
}

fn js_string_literal(raw: &str) -> String {
    let encoded = serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".to_string());
    encoded
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .replace('<', "\\u003c")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_literal_escapes_line_separators_and_tags() {
        let lit = js_string_literal("{\"a\":\"x</script>\u{2028}\u{2029}\"}");
        assert!(!lit.contains('\u{2028}'));
        assert!(!lit.contains('\u{2029}'));
        assert!(!lit.contains("</script>"));
    }

    #[test]
    fn ipc_messages_deserialize_cleanly() {
        let m: StudioIpcMessage =
            serde_json::from_str(r#"{"type":"submit_text","text":"open notepad","minimize":true}"#)
                .unwrap();
        assert!(matches!(
            m,
            StudioIpcMessage::SubmitText { ref text, minimize: true } if text == "open notepad"
        ));

        let m2: StudioIpcMessage =
            serde_json::from_str(r#"{"type":"set_voice_language","language":"az-en"}"#).unwrap();
        assert!(matches!(
            m2,
            StudioIpcMessage::SetVoiceLanguage {
                language: VoiceLanguage::AzEn
            }
        ));

        let m3: StudioIpcMessage =
            serde_json::from_str(r#"{"type":"set_model_effort","effort":"high"}"#).unwrap();
        assert!(matches!(
            m3,
            StudioIpcMessage::SetModelEffort {
                effort: ModelEffort::High
            }
        ));

        let m4: StudioIpcMessage =
            serde_json::from_str(r#"{"type":"set_provider","provider":"claude"}"#).unwrap();
        assert!(matches!(
            m4,
            StudioIpcMessage::SetProvider {
                provider: ProviderKind::Claude
            }
        ));

        let m5: StudioIpcMessage =
            serde_json::from_str(r#"{"type":"set_custom_model","model":"gpt-5.4"}"#).unwrap();
        assert!(matches!(
            m5,
            StudioIpcMessage::SetCustomModel { ref model } if model == "gpt-5.4"
        ));

        let m6: StudioIpcMessage =
            serde_json::from_str(r#"{"type":"refresh_providers"}"#).unwrap();
        assert!(matches!(m6, StudioIpcMessage::RefreshProviders));

        let m7: StudioIpcMessage = serde_json::from_str(
            r#"{"type":"save_api_provider_and_use","provider":"openai-byok","value":"sk-test","activate":true}"#,
        )
        .unwrap();
        assert!(matches!(
            m7,
            StudioIpcMessage::SaveApiProviderAndUse {
                provider: ProviderKind::OpenAiByok,
                ref value,
                activate: true
            } if value == "sk-test"
        ));

        let m8: StudioIpcMessage = serde_json::from_str(
            r#"{"type":"set_gemini_api_keys","keys":["AIzaKey1","AIzaKey2"]}"#,
        )
        .unwrap();
        assert!(matches!(
            m8,
            StudioIpcMessage::SetGeminiApiKeys { ref keys } if keys == &vec!["AIzaKey1".to_string(), "AIzaKey2".to_string()]
        ));

        let m9: StudioIpcMessage =
            serde_json::from_str(r#"{"type":"set_hybrid_fast_api","enabled":true}"#).unwrap();
        assert!(matches!(
            m9,
            StudioIpcMessage::SetHybridFastApi { enabled: true }
        ));

        // Verify SetLiveEngine accepts both canonical and serde kebab-case variants.
        for (raw, expected) in [
            ("live-1-lite", LiveEngine::Live1Lite),
            ("live1-lite", LiveEngine::Live1Lite),
            ("duplex-1", LiveEngine::Duplex1),
            ("duplex1", LiveEngine::Duplex1),
        ] {
            let msg: StudioIpcMessage = serde_json::from_str(&format!(
                r#"{{"type":"set_live_engine","engine":"{raw}"}}"#
            ))
            .unwrap();
            assert!(matches!(msg, StudioIpcMessage::SetLiveEngine { engine } if engine == expected));
        }

        // Verify all 12 providers deserialize cleanly via both canonical id() and serde kebab-case.
        for kind in ProviderKind::ALL {
            let by_id: StudioIpcMessage = serde_json::from_str(&format!(
                r#"{{"type":"set_provider","provider":"{}"}}"#,
                kind.id()
            ))
            .unwrap();
            assert!(matches!(by_id, StudioIpcMessage::SetProvider { provider } if provider == kind));

            let serde_name = serde_json::to_string(&kind).unwrap();
            let by_serde: StudioIpcMessage = serde_json::from_str(&format!(
                r#"{{"type":"set_provider","provider":{serde_name}}}"#
            ))
            .unwrap();
            assert!(matches!(by_serde, StudioIpcMessage::SetProvider { provider } if provider == kind));
        }
    }

    #[test]
    fn embedded_ui_has_required_hooks_and_craft_markers() {
        assert!(STUDIO_HTML.contains("window.__jarvisSync"));
        assert!(STUDIO_HTML.contains("window.ipc.postMessage"));
        assert!(STUDIO_HTML.contains("Novcept Studio"));
        assert!(STUDIO_HTML.contains("__NOVCEPT_LOGO_URI__"));
        assert!(STUDIO_HTML.contains("__MASCOT_IDLE_URI__"));
        assert!(STUDIO_HTML.contains("__MASCOT_LISTENING_URI__"));
        assert!(STUDIO_HTML.contains("__MASCOT_THINKING_URI__"));
        assert!(STUDIO_HTML.contains("__MASCOT_WORKING_URI__"));
        assert!(STUDIO_HTML.contains("__MASCOT_CONFIRM_URI__"));
        assert!(STUDIO_HTML.contains("__MASCOT_MUTED_URI__"));
        assert!(STUDIO_HTML.contains("#0C0E12"));
        assert!(STUDIO_HTML.contains("#101318"));
        assert!(STUDIO_HTML.contains("#151921"));
        assert!(STUDIO_HTML.contains("#F1F5F9"));
        assert!(STUDIO_HTML.contains("#38BDF8"));
        assert!(STUDIO_HTML.contains("#F59E0B"));
        assert!(STUDIO_HTML.contains("#34D399"));
        assert!(STUDIO_HTML.contains("prefers-reduced-motion"));
        assert!(STUDIO_HTML.contains("stepEnter"));
        assert!(STUDIO_HTML.contains("workingShimmer"));
        assert!(STUDIO_HTML.contains("Rescan CLIs"));
        assert!(STUDIO_HTML.contains("modelPopover"));
        assert!(STUDIO_HTML.contains("providerModelGrid"));
        assert!(STUDIO_HTML.contains("historyStack"));
        assert!(STUDIO_HTML.contains("gemini-helium"));
        assert!(!STUDIO_HTML.contains("Reflex Lab"));
        assert!(!STUDIO_HTML.contains("Open Calculator"));
        assert!(STUDIO_HTML.contains("MacBook Pro Flush"));
        assert!(STUDIO_HTML.contains("Floating Pill"));
        assert!(STUDIO_HTML.contains("geminiApiKeysInput"));
        assert!(STUDIO_HTML.contains("apiQuotaSummary"));
        assert!(STUDIO_HTML.contains("set_gemini_api_keys"));
        assert!(STUDIO_HTML.contains("set_hybrid_fast_api"));
        assert!(STUDIO_HTML.contains("toggleHybridFastApi"));
        for kind in ProviderKind::ALL {
            assert!(
                STUDIO_HTML.contains(kind.id()),
                "UI catalog missing provider id {}",
                kind.id()
            );
        }
    }

    #[test]
    fn rendered_studio_html_replaces_all_asset_tokens_and_removes_legacy_brand() {
        let rendered = build_studio_html();
        for token in [
            "__NOVCEPT_LOGO_URI__",
            "__MASCOT_IDLE_URI__",
            "__MASCOT_LISTENING_URI__",
            "__MASCOT_THINKING_URI__",
            "__MASCOT_WORKING_URI__",
            "__MASCOT_CONFIRM_URI__",
            "__MASCOT_MUTED_URI__",
        ] {
            assert!(
                !rendered.contains(token),
                "unreplaced asset placeholder token remained in rendered HTML: {token}"
            );
        }
        assert!(
            rendered.matches("data:image/png;base64,").count() >= 7,
            "expected all 7 base64 PNG data URIs embedded in rendered HTML"
        );
        assert!(
            !rendered.to_ascii_lowercase().contains("yourjarvis"),
            "rendered HTML must not contain any lingering YourJarvis brand strings"
        );
        // Verify Live 1 (Lite) appears before Duplex 1 (Low) in the Voice Live Mode Engine card.
        let live1_pos = rendered
            .find("data-live-engine=\"live-1-lite\"")
            .expect("Live 1 (Lite) option missing");
        let duplex_pos = rendered
            .find("data-live-engine=\"duplex-1\"")
            .expect("Duplex 1 (Low) option missing");
        assert!(
            live1_pos < duplex_pos,
            "Live 1 (Lite) must be listed FIRST before Duplex 1 (Low)"
        );
    }

    #[test]
    fn config_payload_never_exposes_plaintext_keys() {
        let cfg = JarvisConfig {
            provider: ProviderKind::OpenRouterByok,
            custom_model: "anthropic/claude-sonnet-4-6".into(),
            gemini_api_key: "super-secret-gemini-key".into(),
            typesafe_api_key: "super-secret-jev-key".into(),
            openai_api_key: "super-secret-openai-key".into(),
            anthropic_api_key: "super-secret-anthropic-key".into(),
            openrouter_api_key: "super-secret-openrouter-key".into(),
            ollama_base_url: "http://127.0.0.1:11434".into(),
            ..Default::default()
        };
        let payload = StudioConfigPayload::from_config(&cfg);
        let json = serde_json::to_string(&payload).unwrap();
        assert!(!json.contains("super-secret-gemini-key"));
        assert!(!json.contains("super-secret-jev-key"));
        assert!(!json.contains("super-secret-openai-key"));
        assert!(!json.contains("super-secret-anthropic-key"));
        assert!(!json.contains("super-secret-openrouter-key"));
        assert!(payload.gemini_key_saved);
        assert!(payload.typesafe_key_saved);
        assert!(payload.openai_key_saved);
        assert!(payload.anthropic_key_saved);
        assert!(payload.openrouter_key_saved);
        assert_eq!(payload.effective_model, "anthropic/claude-sonnet-4-6");
        assert_eq!(payload.ollama_base_url, "http://127.0.0.1:11434");
    }

    #[test]
    fn normalize_ollama_url_trims_and_defaults() {
        assert_eq!(normalize_ollama_url("  "), "http://127.0.0.1:11434");
        assert_eq!(
            normalize_ollama_url(" http://localhost:11434/ "),
            "http://localhost:11434"
        );
    }

    #[test]
    fn normalize_gemini_api_keys_splits_trims_and_deduplicates() {
        let out = normalize_gemini_api_keys(vec![
            " AIzaOne , AIzaTwo ".into(),
            "AIzaTwo\nAIzaThree\r\n  ".into(),
            "   ".into(),
        ]);
        assert_eq!(
            out,
            vec![
                "AIzaOne".to_string(),
                "AIzaTwo".to_string(),
                "AIzaThree".to_string()
            ]
        );
    }
}
